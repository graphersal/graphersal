//! The paged start of a reading plan (issue #37).
//!
//! The executor runs a level step by step, each step over the whole stream, so a count over a
//! filtered or expanded scan (`g.e().has_label("KNOWS").has("w", P.gt(90)).count()`, GQL
//! `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > b.age RETURN count(*)`) held every
//! scanned element and every match at once. When the top level of a plan that never writes
//! starts with a source step followed only by steps that treat each traverser on its own and
//! ends that run in a `count()` or in a reducing barrier that takes its input in pieces
//! (`gql:aggregate`, [`GraphStepFlatBarrier::feed`]), the run goes page by page instead: the
//! storage hands the scan out in pages ([`page_size`] elements)
//! ([`GraphStorage::vertex_scan_page`]), each page runs through the steps up to that terminal,
//! and only the count (or the barrier's groups) is kept between the pages. A storage that does
//! not page, or a source that is not a plain scan (ids, an index access, several labels), runs
//! at once as before and its output goes on in pieces of a page, so what the
//! steps after it build is still bounded by a page.
//!
//! Which steps qualify ([`terminal`]): filters, maps, `as()`, modulators and the flat maps that
//! take one traverser at a time (not `is_batch()`, not a start step), none with an effect (a
//! write or a side effect, its own or in a child traversal: a later step could read what an
//! earlier page wrote). Their result for a traverser does not depend on the other traversers,
//! so the pages give what the whole stream gives, in the same order.
//!
//! The profile shows the same steps; a paged step's `Call` column counts its pages, its `In` and
//! `Out` columns add up over them. A scan that fits one page runs as before (the profile is
//! unchanged).

use super::*;
use crate::traversal::step::PropertyFilter;

/// The fewest elements of a page.
const PAGE_MIN: usize = 256;
/// The most elements of a page.
const PAGE_MAX: usize = 16_384;
/// The share of `traversal.max_materialized_bytes` one page of source traversers takes: the
/// steps after the source multiply it by their fan-out.
const PAGE_SHARE: u64 = 256;

/// The elements of one page under the per-query limit `limit` (bytes): the most a paged start
/// holds of the scan, and the traversers handed on at once from a source that ran at once. A
/// 256th of the limit in traversers, between [`PAGE_MIN`] and [`PAGE_MAX`] (16 384 under the
/// default 1 GiB, 256 under 1 MB): a larger page has fewer page boundaries to pay for (one
/// buffer per step and page), a smaller limit gets smaller pages.
fn page_size<S: GraphStorage>(limit: u64) -> usize {
    let traverser = std::mem::size_of::<Traverser<S>>() as u64;
    let fits = limit / PAGE_SHARE / traverser.max(1);
    usize::try_from(fits)
        .unwrap_or(PAGE_MAX)
        .clamp(PAGE_MIN, PAGE_MAX)
}

/// The position of the step that ends a paged start of `steps` (the top level of a reading
/// plan), `None` when the plan does not qualify (see the module docs).
pub(super) fn terminal<'g, S: GraphStorage + 'g>(steps: &mut [GraphStep<'g, S>]) -> Option<usize> {
    // A source bounded by the `limit()`/`range()` after it (`SourceWindow`, issue #39) stops at
    // its bound by itself; the slice step after it is a barrier anyway, so the start never pages.
    match steps.first() {
        Some(GraphStep::Init(_, init))
            if !init.is_count_only()
                && !init.is_group_count_by_label()
                && init.window().is_none() => {}
        _ => return None,
    }
    for (position, step) in steps.iter_mut().enumerate().skip(1) {
        if step.has_effects() {
            return None;
        }
        match step {
            GraphStep::Count(_, _) => return Some(position),
            GraphStep::FlatBarrier(_, barrier) => {
                return barrier.feed().is_some().then_some(position);
            }
            GraphStep::Filter(_, _)
            | GraphStep::Map(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Modulator(_, _) => {}
            GraphStep::FlatMap(_, step) if !step.is_batch() && !step.is_start() => {}
            _ => return None,
        }
    }
    None
}

/// The logical position (modulators not counted) of the step at physical position `physical`.
fn logical_of<'g, S: GraphStorage + 'g>(steps: &[GraphStep<'g, S>], physical: usize) -> usize {
    steps
        .iter()
        .take(physical)
        .filter(|step| !matches!(step, GraphStep::Modulator(_, _)))
        .count()
}

/// One page of a scan: its traversers and the cursor of the next page (`None`: done).
type ScanPage<S> = (Vec<Traverser<S>>, Option<usize>);

/// Where the pages come from.
enum Pages<S: GraphStorage> {
    /// The storage pages the scan: the element kind, the label (`None`: every element), the
    /// cursor of the next page (`None`: the scan is done), and the first page, already read.
    Storage {
        kind: GraphNodeType,
        label: Option<String>,
        next: Option<usize>,
        first: Option<Vec<Traverser<S>>>,
    },
    /// The source step ran at once: its output, handed on a page of traversers at a time.
    Chunks(std::vec::IntoIter<Traverser<S>>),
}

impl<'g, S: GraphStorage + 'g> crate::GraphTraversalSource<'g, S> {
    /// Runs the paged start of the top level up to `terminal` (see the module docs) and answers
    /// the stream and the place the step loop goes on from: at the `count()` (with the count
    /// as its input) or after the barrier (with its output). `None`: the start runs as usual
    /// (a scan that fits one page).
    pub(super) fn execute_paged(
        steps: &[GraphStep<'g, S>],
        context: &mut TraverserContext<'_, S>,
        level: Option<&LevelPlan<'g, S>>,
        path_modes: &[PathMode],
        terminal: usize,
    ) -> TraverserResult<Option<(Vec<Traverser<S>>, SpanStart)>> {
        let at = LevelAt::TOP;
        let Some(GraphStep::Init(_, init)) = steps.first() else {
            return Ok(None);
        };
        let page_size = page_size::<S>(context.memory.limit());
        let source_mode = path_mode_at(path_modes, 0);
        let after_source = SpanStart {
            physical: 1,
            logical: 1,
            untracked: source_mode.is_none(),
            ..SpanStart::default()
        };
        let init_at = at.step(0);
        let mut pages = match Self::scan_of(&**init, context) {
            Some((kind, label)) => {
                match Self::scan_page(
                    steps,
                    level,
                    context,
                    kind,
                    label.as_deref(),
                    (0, page_size),
                    source_mode,
                )? {
                    // A scan that fits one page runs as before.
                    Some((_, None)) => return Ok(None),
                    Some((first, next)) => Pages::Storage {
                        kind,
                        label,
                        next,
                        first: Some(first),
                    },
                    None => Pages::Chunks(Vec::new().into_iter()),
                }
            }
            None => Pages::Chunks(Vec::new().into_iter()),
        };
        // The source runs at once: through the step loop, then its output in pieces.
        let mut held = SpanStart::default();
        if matches!(&pages, Pages::Chunks(_)) {
            let ran = Self::execute_span(
                steps,
                Vec::new(),
                context,
                at,
                level,
                path_modes,
                SpanStart::default(),
                1,
            )?;
            let resumed = SpanStart {
                counted_in: ran.counted_in,
                buffer_charge: ran.buffer_charge,
                values_charge: ran.values_charge,
                ..after_source
            };
            if ran.source.len() <= page_size {
                return Ok(Some((ran.source, resumed)));
            }
            held = resumed;
            pages = Pages::Chunks(ran.source.into_iter());
        }

        let is_profile = context.strategy.contains(TraversalStrategy::ProfileEnabled);
        let profile_memory = is_profile && context.profile_type.contains(ProfileType::Memory);
        let terminal_at = at.step(logical_of(steps, terminal));
        let terminal_step = steps.get(terminal);
        let mut feed = match terminal_step {
            Some(GraphStep::FlatBarrier(_, barrier)) => barrier.feed(),
            _ => None,
        };
        let located = |result: TraverserResult<()>| {
            result.with_step_frame(
                || terminal_step.map(GraphStep::get_name).unwrap_or_default(),
                terminal_at,
                || plan_frame(steps, level, terminal_at.index),
            )
        };
        let mut counted: u64 = 0;
        let mut output: Option<Vec<Traverser<S>>> = None;
        loop {
            // What the page charges (its scan, then its steps) is given back when it is done,
            // and so are the paths it recorded once only a count is kept.
            let mark = context.memory.mark();
            let paths = context.paths.node_count();
            // The next page, and whether it is the last.
            let (page, last) = match &mut pages {
                Pages::Storage {
                    kind,
                    label,
                    next,
                    first,
                } => {
                    let started = Instant::now();
                    if is_profile {
                        context
                            .profile
                            .enter_step(init_at.child, init_at.index, || {
                                profile_step(&steps[0], source_mode)
                            });
                    }
                    let alloc_before = AllocSnapshot::capture(profile_memory);
                    let page = match first.take() {
                        Some(page) => page,
                        None => match *next {
                            Some(cursor) => {
                                match Self::scan_page(
                                    steps,
                                    level,
                                    context,
                                    *kind,
                                    label.as_deref(),
                                    (cursor, page_size),
                                    source_mode,
                                )? {
                                    Some((page, after)) => {
                                        *next = after;
                                        page
                                    }
                                    // The storage stopped paging halfway: nothing to resume.
                                    None => {
                                        let operation = match kind {
                                            GraphNodeType::Vertex => "vertex_scan_page",
                                            GraphNodeType::Edge => "edge_scan_page",
                                        };
                                        return Err(Box::new(TraverserError::from(
                                            crate::error::GraphError::unsupported(operation),
                                        )))
                                        .with_step_frame(
                                            || steps[0].get_name(),
                                            init_at,
                                            || plan_frame(steps, level, 0),
                                        );
                                    }
                                }
                            }
                            None => Vec::new(),
                        },
                    };
                    if is_profile {
                        let memory = Self::step_memory_metrics(
                            &steps[0],
                            &page,
                            alloc_before,
                            profile_memory,
                        );
                        context
                            .profile
                            .exit_step(started.elapsed(), 0, page.len(), 0, memory);
                    }
                    // The page is what the source holds: charged (until the page is done) and
                    // checked like a step's output at its boundary.
                    context.memory.charge(
                        (page.capacity() as u64)
                            .saturating_mul(std::mem::size_of::<Traverser<S>>() as u64),
                    );
                    context
                        .check_traverser_limit(page.len())
                        .and_then(|()| context.check_memory_boundary())
                        .with_step_frame(
                            || steps[0].get_name(),
                            init_at,
                            || plan_frame(steps, level, 0),
                        )?;
                    (page, next.is_none())
                }
                Pages::Chunks(rest) => {
                    let page: Vec<Traverser<S>> = rest.by_ref().take(page_size).collect();
                    let last = rest.len() == 0;
                    (page, last)
                }
            };
            // The page through the steps up to the terminal.
            let ran = Self::execute_span(
                steps,
                page,
                context,
                at,
                level,
                path_modes,
                after_source,
                terminal,
            );
            context.memory.restore(mark);
            let ran = ran?;
            match feed.as_mut() {
                None => {
                    let page_count = match ran.counted_in {
                        Some(count) => count as u64,
                        None => bulk::total_bulk(context, &ran.source, "count")?,
                    };
                    counted = counted.checked_add(page_count).ok_or_else(|| {
                        Box::new(TraverserError::BulkOverflow {
                            step: "count".to_string(),
                        })
                    })?;
                    // Nothing refers to the page's paths now: the count is a number.
                    drop(ran);
                    context.paths.truncate(paths);
                    context.memory.set_arena(context.paths.value_bytes());
                }
                Some(sink) => {
                    let started = Instant::now();
                    if is_profile && let Some(step) = terminal_step {
                        context
                            .profile
                            .enter_step(terminal_at.child, terminal_at.index, || {
                                profile_step(step, path_mode_at(path_modes, terminal))
                            });
                    }
                    let alloc_before = AllocSnapshot::capture(profile_memory);
                    let rows = ran.source.len();
                    context.path_mode = path_mode_at(path_modes, terminal).clone();
                    let added = located(sink.add(context, ran.source));
                    // The last page also finishes the barrier, in the same call.
                    let fed = match added {
                        Ok(()) if last => match feed.take() {
                            Some(sink) => located(sink.finish(context).map(|result| {
                                output = Some(result.unwrap_or_default());
                            })),
                            None => Ok(()),
                        },
                        other => other,
                    };
                    if is_profile {
                        let produced = output.as_deref().unwrap_or(&[]);
                        let memory = terminal_step.and_then(|step| {
                            Self::step_memory_metrics(step, produced, alloc_before, profile_memory)
                        });
                        context.profile.exit_step(
                            started.elapsed(),
                            rows,
                            produced.len(),
                            0,
                            memory,
                        );
                    }
                    fed?;
                }
            }
            if last {
                break;
            }
        }

        if !matches!(terminal_step, Some(GraphStep::FlatBarrier(_, _))) {
            // Resume at the `count()`, which reads the pages' count.
            let before = steps
                .iter()
                .take(terminal)
                .rposition(|step| !matches!(step, GraphStep::Modulator(_, _)))
                .unwrap_or(0);
            let mode = path_mode_at(path_modes, before);
            let count = Traverser::start(
                context,
                TraverserValue::Computed(bulk::count_property(counted, "count")?, None),
            )
            .start_path(&mut context.paths, mode)?;
            return Ok(Some((
                vec![count],
                SpanStart {
                    physical: terminal,
                    logical: logical_of(steps, terminal),
                    untracked: mode.is_none(),
                    counted_in: Some(usize::try_from(counted).unwrap_or(usize::MAX)),
                    buffer_charge: held.buffer_charge,
                    values_charge: held.values_charge,
                },
            )));
        }
        // Resume after the barrier, with its output as the stream.
        let result = output.take().unwrap_or_default();
        context
            .memory
            .release(held.buffer_charge.saturating_add(held.values_charge));
        let buffer =
            (result.capacity() as u64).saturating_mul(std::mem::size_of::<Traverser<S>>() as u64);
        context.memory.charge(buffer);
        located(
            context
                .check_traverser_limit(result.len())
                .and_then(|()| context.check_memory_boundary()),
        )?;
        let mut physical = terminal + 1;
        while matches!(steps.get(physical), Some(GraphStep::Modulator(_, _))) {
            physical += 1;
        }
        Ok(Some((
            result,
            SpanStart {
                physical,
                logical: logical_of(steps, terminal) + 1,
                untracked: path_mode_at(path_modes, terminal).is_none(),
                counted_in: None,
                buffer_charge: buffer,
                values_charge: 0,
            },
        )))
    }

    /// The plain scan the source step `init` reads (its element kind and its one label, `None`
    /// for every element), or `None` when it reads ids, an index or several labels.
    fn scan_of(
        init: &(dyn crate::traversal::step::GraphStepInit<'g, S> + 'g),
        context: &mut TraverserContext<'_, S>,
    ) -> Option<(GraphNodeType, Option<String>)> {
        if init.ids().is_some() || init.index_access().is_some() || init.window().is_some() {
            return None;
        }
        let label = match init.labels() {
            None => None,
            Some(labels) => Some(single_label(labels)?.to_string()),
        };
        Some((init.process(context).0, label))
    }

    /// One page of at most `size` elements of the source's scan from `cursor` (`at`): the
    /// traversers of the elements that pass the source's folded `has()` conditions, and the
    /// cursor of the next page (`None`: done). `None` when the storage does not page.
    #[allow(clippy::too_many_arguments)]
    fn scan_page(
        steps: &[GraphStep<'g, S>],
        level: Option<&LevelPlan<'g, S>>,
        context: &mut TraverserContext<'_, S>,
        kind: GraphNodeType,
        label: Option<&str>,
        (cursor, size): (usize, usize),
        mode: &PathMode,
    ) -> TraverserResult<Option<ScanPage<S>>> {
        let Some(GraphStep::Init(_, init)) = steps.first() else {
            return Ok(None);
        };
        let init_at = LevelAt::TOP.step(0);
        let located = |error: crate::error::GraphError| {
            Err::<(), _>(error).with_step_frame(
                || init.get_name(),
                init_at,
                || plan_frame(steps, level, 0),
            )
        };
        let filters = init.property_filters();
        let mut page = Vec::new();
        let next = match kind {
            GraphNodeType::Vertex => {
                let mut ids = Vec::with_capacity(size);
                let next = match context
                    .storage
                    .vertex_scan_page(label, cursor, size, &mut ids)
                {
                    Ok(next) => next,
                    Err(crate::error::GraphError::Unsupported { .. }) => return Ok(None),
                    Err(error) => return located(error).map(|()| None),
                };
                page.reserve(ids.len());
                for id in ids {
                    if let Err(error) = tick_deadline(&mut context.deadline) {
                        return Err(error).with_step_frame(
                            || init.get_name(),
                            init_at,
                            || plan_frame(steps, level, 0),
                        );
                    }
                    let keep = filters.is_empty()
                        || match PropertyFilter::all_vertex(filters, &*context.storage, id) {
                            Ok(keep) => keep,
                            Err(error) => return located(error).map(|()| None),
                        };
                    if keep {
                        page.push(
                            Traverser::start(context, TraverserValue::Vertex(id))
                                .start_path(&mut context.paths, mode)?,
                        );
                    }
                }
                next
            }
            GraphNodeType::Edge => {
                let mut ids = Vec::with_capacity(size);
                let next = match context
                    .storage
                    .edge_scan_page(label, cursor, size, &mut ids)
                {
                    Ok(next) => next,
                    Err(crate::error::GraphError::Unsupported { .. }) => return Ok(None),
                    Err(error) => return located(error).map(|()| None),
                };
                page.reserve(ids.len());
                for id in ids {
                    if let Err(error) = tick_deadline(&mut context.deadline) {
                        return Err(error).with_step_frame(
                            || init.get_name(),
                            init_at,
                            || plan_frame(steps, level, 0),
                        );
                    }
                    let keep = filters.is_empty()
                        || match PropertyFilter::all_edge(filters, &*context.storage, id) {
                            Ok(keep) => keep,
                            Err(error) => return located(error).map(|()| None),
                        };
                    if keep {
                        page.push(
                            Traverser::start(context, TraverserValue::Edge(id))
                                .start_path(&mut context.paths, mode)?,
                        );
                    }
                }
                next
            }
        };
        Ok(Some((page, next)))
    }
}
