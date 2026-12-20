//! The paged start of a reading plan (issue #37).
//!
//! The executor runs a level step by step, each step over the whole stream, so a count over a
//! filtered or expanded scan (`g.e().has_label("KNOWS").has("w", P.gt(90)).count()`, GQL
//! `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > b.age RETURN count(*)`) held every
//! scanned element and every match at once. When the top level of a plan that never writes
//! starts with a source step followed only by steps that treat each traverser on its own and
//! ends that run in a `count()` or in a barrier that takes its input in pieces
//! (`gql:aggregate`, a sort, `dedup()`, `gql:distinct`: [`GraphStepFlatBarrier::feed`]), the run
//! goes page by page instead: the storage hands the scan out in pages ([`page_size`] elements)
//! ([`GraphStorage::vertex_scan_page`]), each page runs through the steps up to that terminal,
//! and only the count (or the barrier's groups) is kept between the pages. A storage that does
//! not page, or a source that is not a plain scan (ids, an index access, several labels), runs
//! at once as before and its output goes on in pieces of a page, so what the
//! steps after it build is still bounded by a page.
//!
//! Which steps qualify ([`stops`]): filters, maps, `as()`, modulators and the flat maps that
//! take one traverser at a time (not `is_batch()`, not a start step), none with an effect (a
//! write or a side effect, its own or in a child traversal: a later step could read what an
//! earlier page wrote). Their result for a traverser does not depend on the other traversers,
//! so the pages give what the whole stream gives, in the same order.
//!
//! Segments (S6). A barrier's output is one `Vec`; the per-traverser steps after it, up to the
//! next `count()` or feeding barrier, are a segment again whose source is that `Vec` handed on in
//! pages ([`Pages::Chunks`]), so a plan with several barriers (`gql:aggregate`, then
//! `gql:distinct`, then `gql:order`; Gremlin `dedup().order()`) pages through every one of them.
//! [`stops`] lists them once per execution: [`StopKind::Count`], [`StopKind::Feed`], and
//! [`StopKind::Collect`] for a run that fans out (a flat map) before a step that takes no pages
//! (or the end of the plan): its pages' outputs are appended to one `Vec` (the final output,
//! charged per page), so what the steps build in between stays bounded by a page. A step that
//! takes no pages (a slicing barrier, `lazy_barrier()`, a batch flat map such as
//! `OPTIONAL MATCH`/`CALL` bodies and `shortest_path`, an effect, `repeat()`) runs at once
//! between the segments. The first segment must end in a terminal and start at the source: a
//! `v()`/`e()` scan (storage pages), or a source that runs once (ids, an index, several labels,
//! an `inject` of a list, GQL's unit row) whose output is paged. A segment whose input is at most
//! one page runs at once (the profile unchanged), and its output decides the next segment. A
//! one-row source that fans out (`UNWIND range(1, n)` is `inject(0)` then `gql:for`) is one page:
//! the flat map's expansion is not cut, the barriers after it are paged. While a chunked source
//! is consumed, its rows are given back from the run's charge page by page (the block itself is
//! freed when the segment ends).
//!
//! Adaptive page size (S7). The size above is the CEILING of a page; at every page boundary (the
//! one place for it: [`Segment::current_page`]) it is lowered by the process's memory pressure,
//! when a tracking allocator gives the exact live heap and a process ceiling is set
//! ([`pressured_page`]: halved at 50 %, 70 % and 85 % of the ceiling, down to 256). Without a
//! ceiling or in estimated mode nothing is read (the static size). Cursors and chunk takes are
//! free of the size, so pages of different sizes cut the same stream: rows, order, errors and
//! bulk are the same as with a fixed size, only the profile's `Call` counts change.
//!
//! What does not page: a plan with an effect (`has_effects`), `repeat()` and nested traversals,
//! `is_batch()` steps, the slicing barriers, `lazy_barrier()`, and a plan whose first run has no
//! terminal (a plain `MATCH .. RETURN`). What a feeding barrier holds (the rows of an unbounded
//! sort, the keys of `DISTINCT`, the groups) stays inherent: paging removes the source's page
//! copies and lets the ceiling be checked exactly at each page boundary and BEFORE a held buffer
//! grows (`capacity::grow_held`, `capacity::reserve_growth`), it does not shrink that state.
//!
//! The profile shows the same steps; a paged step's `Call` column counts its pages, its `In` and
//! `Out` columns add up over them. A scan that fits one page runs as before (the profile is
//! unchanged).
//!
//! The storage reads a scan once, whichever way it runs (stage E1b: reading the first page and
//! then the whole scan again doubled the cost of a small filtered count):
//! - a plain scan followed directly by its `count()` (the source's folded `has()`s checked while
//!   scanning) is counted while it scans, with no page and no traverser
//!   (`count_passing`): constant memory, the cheapest form of issue #37's repro; the profile
//!   records the source once with the matches as its output, as the scan that hands its
//!   traversers to the `count()` records it;
//! - a scan the storage knows to fit one page (its element count, a label's count in its
//!   statistics) is not paged: the start runs as before;
//! - otherwise the first page is read, and when it ends the scan it runs as the only page.

use super::*;
use crate::BarrierFeed;
use crate::traversal::context::{PagedStop, StopKind};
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

/// The process ceiling's use (percent) from which a page is halved, and the next two steps
/// (quartered, an eighth): the page size under pressure, see [`pressured_page`].
const PRESSURE_STEPS: [u64; 3] = [50, 70, 85];

/// The elements of the next page when the process uses `used` percent of its ceiling (`None`:
/// no ceiling or no exact measure): `base` below [`PRESSURE_STEPS`]`[0]`, then halved at each
/// step (16 384 -> 8 192 at 50 %, 4 096 at 70 %, 2 048 at 85 %), never below [`PAGE_MIN`]. The
/// paged start asks at every page boundary, so a run that starts calm and meets a heap that
/// grows (its own barrier state, other queries) shrinks its pages as it goes and widens them
/// again when the pressure falls; the rows, their order and the errors do not depend on it.
fn pressured_page(base: usize, used: Option<u64>) -> usize {
    let Some(used) = used else {
        return base;
    };
    let halvings = PRESSURE_STEPS.iter().filter(|&&step| used >= step).count();
    (base >> halvings).max(PAGE_MIN.min(base))
}

/// The paged segments of `steps` (the top level of a reading plan), empty when the plan does not
/// qualify (see the module docs).
///
/// The first segment starts at the source (step 0: a `v()`/`e()` that is not `count_only`, a
/// `group_count_by_label` or bounded by a `SourceWindow`, or the `inject` of a list or of GQL's
/// unit row) and must end in a `count()` or a feeding barrier. After a barrier every following
/// run of per-traverser steps is a segment again: it ends at the next `count()` or feeding
/// barrier ([`StopKind::Count`], [`StopKind::Feed`]), or, when it fans out (a flat map) and a
/// step that takes no pages (or the end of the plan) follows, it is collected
/// ([`StopKind::Collect`]). A step that takes no pages (a slicing barrier, a batch flat map, an
/// effect, `repeat()`) is run at once between the segments.
pub(super) fn stops<'g, S: GraphStorage + 'g>(steps: &mut [GraphStep<'g, S>]) -> Vec<PagedStop> {
    // A source bounded by the `limit()`/`range()` after it (`SourceWindow`, issue #39) stops at
    // its bound by itself; the slice step after it is a barrier anyway, so the start never pages.
    match steps.first_mut() {
        Some(GraphStep::Init(_, init))
            if !init.is_count_only()
                && !init.is_group_count_by_label()
                && init.window().is_none() => {}
        Some(step @ GraphStep::Append(_, _)) => {
            if step.has_effects() {
                return Vec::new();
            }
        }
        _ => return Vec::new(),
    }
    let mut stops: Vec<PagedStop> = Vec::new();
    // The first step of the run being collected, and whether the run fans out.
    let mut first = 1;
    let mut fans_out = false;
    let mut position = 1;
    while position < steps.len() {
        // Whether a `count()` follows (modulators between): a seeded reducer before it is
        // never run, the fused count reads 1.
        let counted_next = steps[position + 1..]
            .iter()
            .find(|step| !matches!(step, GraphStep::Modulator(_, _)))
            .is_some_and(|step| matches!(step, GraphStep::Count(_, _)));
        let step = &mut steps[position];
        let kind = if step.has_effects() {
            None
        } else {
            match step {
                GraphStep::Count(_, _) => Some(StopKind::Count),
                GraphStep::FlatBarrier(_, barrier) => {
                    barrier.feed().is_some().then_some(StopKind::Feed)
                }
                GraphStep::Barrier(_, barrier) => (barrier.feed().is_some()
                    && !(counted_next && barrier.always_emits()))
                .then_some(StopKind::Feed),
                GraphStep::Filter(_, _)
                | GraphStep::Map(_, _)
                | GraphStep::As(_, _)
                | GraphStep::Modulator(_, _) => {
                    position += 1;
                    continue;
                }
                GraphStep::FlatMap(_, step) if !step.is_batch() && !step.is_start() => {
                    fans_out = true;
                    position += 1;
                    continue;
                }
                _ => None,
            }
        };
        // The step ends the run: a terminal, or a step that takes no pages.
        match kind {
            Some(kind) => stops.push(PagedStop {
                first,
                position,
                kind,
            }),
            None => {
                // The first segment must end in a terminal.
                if stops.is_empty() {
                    return Vec::new();
                }
                if fans_out && position > first {
                    stops.push(PagedStop {
                        first,
                        position,
                        kind: StopKind::Collect,
                    });
                }
            }
        }
        // The next run starts after the step and its modulators.
        position += 1;
        while matches!(steps.get(position), Some(GraphStep::Modulator(_, _))) {
            position += 1;
        }
        first = position;
        fans_out = false;
    }
    // The run at the end of the plan.
    if !stops.is_empty() && fans_out && steps.len() > first {
        stops.push(PagedStop {
            first,
            position: steps.len(),
            kind: StopKind::Collect,
        });
    }
    stops
}

/// The logical position (modulators not counted) of the step at physical position `physical`.
fn logical_of<'g, S: GraphStorage + 'g>(steps: &[GraphStep<'g, S>], physical: usize) -> usize {
    steps
        .iter()
        .take(physical)
        .filter(|step| !matches!(step, GraphStep::Modulator(_, _)))
        .count()
}

/// A storage failure as a traverser error.
fn boxed(error: crate::error::GraphError) -> Box<TraverserError> {
    Box::new(TraverserError::from(error))
}

/// The elements of `scan` that `keep` accepts, counted; the deadline ticked per element.
fn count_passing<T>(
    scan: impl Iterator<Item = T>,
    deadline: &mut Option<crate::Deadline>,
    mut keep: impl FnMut(T) -> Result<bool, crate::error::GraphError>,
) -> TraverserResult<u64> {
    let mut counted: u64 = 0;
    for element in scan {
        tick_deadline(deadline)?;
        if keep(element).map_err(boxed)? {
            counted += 1;
        }
    }
    Ok(counted)
}

/// The traversers of the scanned `ids` that `keep` accepts (every one with `all`), without
/// paths. The page's work is counted against the deadline at once (`tick_n`, which checks it at
/// each 1 024-unit boundary, as the per-element ticks of the scan do), so the loop that builds
/// the traversers is the plain push of the unpaged scan.
fn fill_page<S: GraphStorage, Id: Copy>(
    context: &mut TraverserContext<'_, S>,
    ids: &[Id],
    value: impl Fn(Id) -> TraverserValue<S>,
    mut keep: impl FnMut(&S, Id) -> Result<bool, crate::error::GraphError>,
    all: bool,
) -> TraverserResult<Vec<Traverser<S>>> {
    context.tick_n(ids.len())?;
    if all {
        return Ok(ids
            .iter()
            .map(|&id| Traverser::start(context, value(id)))
            .collect());
    }
    let mut page = Vec::new();
    for &id in ids {
        if keep(&*context.storage, id).map_err(boxed)? {
            page.push(Traverser::start(context, value(id)));
        }
    }
    Ok(page)
}

/// One page of a scan: its traversers and the cursor of the next page (`None`: done).
type ScanPage<S> = (Vec<Traverser<S>>, Option<usize>);

/// The id buffers the storage fills page by page, kept across the pages of one scan.
struct PageIds<S: GraphStorage> {
    vertices: Vec<S::VertexId>,
    edges: Vec<S::EdgeId>,
}

impl<S: GraphStorage> PageIds<S> {
    fn new() -> Self {
        Self {
            vertices: Vec::new(),
            edges: Vec::new(),
        }
    }
}

/// Where the pages come from.
enum Pages<S: GraphStorage> {
    /// The storage pages the scan: the element kind, the label (`None`: every element), the
    /// cursor of the next page (`None`: the scan is done), and the first page, already read.
    Storage {
        kind: GraphNodeType,
        label: Option<String>,
        next: Option<usize>,
        first: Option<Vec<Traverser<S>>>,
        ids: PageIds<S>,
    },
    /// The source step ran at once: its output, handed on a page of traversers at a time.
    Chunks(std::vec::IntoIter<Traverser<S>>),
}

/// What stays the same for every page of one paged segment: the plan, the place of the
/// terminal that ends the segment, and the profile switches. A segment is the run from a
/// source (the scan, or an output that ran at once) through per-traverser steps up to one
/// terminal; [`Pages`] produces its pages, [`Segment::run_page`] runs one page through the
/// steps, and a [`Consumer`] takes the page output into the terminal.
struct Segment<'a, 'g, S: GraphStorage + 'g> {
    steps: &'a [GraphStep<'g, S>],
    level: Option<&'a LevelPlan<'g, S>>,
    path_modes: &'a [PathMode],
    /// The physical position of the terminal step.
    terminal: usize,
    page_size: usize,
    is_profile: bool,
    profile_memory: bool,
    /// The path mode of the source step.
    source_mode: &'a PathMode,
    /// Where the step loop goes on after the source step.
    after_source: SpanStart,
}

/// One page run through the steps up to the terminal.
struct PageRun<S: GraphStorage> {
    /// The page's output.
    ran: SpanEnd<S>,
    /// Whether this was the segment's last page.
    last: bool,
    /// The source elements the page was cut from (a storage page: the elements scanned, before
    /// the folded `has()`s).
    page_len: u64,
    /// The path arena's node count before the page, to drop what the page recorded.
    paths: usize,
}

impl<'a, 'g, S: GraphStorage + 'g> Segment<'a, 'g, S> {
    fn init_at(&self) -> StepAt {
        LevelAt::TOP.step(0)
    }

    fn terminal_at(&self) -> StepAt {
        LevelAt::TOP.step(logical_of(self.steps, self.terminal))
    }

    /// An error of the terminal step, located.
    fn located(&self, result: TraverserResult<()>) -> TraverserResult<()> {
        let terminal_at = self.terminal_at();
        result.with_step_frame(
            || {
                self.steps
                    .get(self.terminal)
                    .map(GraphStep::get_name)
                    .unwrap_or_default()
            },
            terminal_at,
            || plan_frame(self.steps, self.level, terminal_at.index),
        )
    }

    /// The size of the page to cut now: the segment's size under the process pressure.
    #[inline]
    fn current_page(&self, context: &TraverserContext<'_, S>) -> usize {
        pressured_page(self.page_size, context.memory.process_pressure())
    }

    /// The next page of `pages`, whether it is the last, and the source elements it was cut from.
    fn next_page(
        &self,
        context: &mut TraverserContext<'_, S>,
        pages: &mut Pages<S>,
    ) -> TraverserResult<(Vec<Traverser<S>>, bool, u64)> {
        let steps = self.steps;
        let level = self.level;
        let init_at = self.init_at();
        match pages {
            Pages::Storage {
                kind,
                label,
                next,
                first,
                ids,
            } => {
                let started = Instant::now();
                if self.is_profile {
                    context
                        .profile
                        .enter_step(init_at.child, init_at.index, || {
                            profile_step(&steps[0], self.source_mode)
                        });
                }
                let alloc_before = AllocSnapshot::capture(self.profile_memory);
                let page = match first.take() {
                    Some(page) => page,
                    None => match *next {
                        Some(cursor) => {
                            match crate::GraphTraversalSource::scan_page(
                                steps,
                                level,
                                context,
                                *kind,
                                label.as_deref(),
                                (cursor, self.current_page(context)),
                                self.source_mode,
                                ids,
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
                if self.is_profile {
                    let memory = crate::GraphTraversalSource::step_memory_metrics(
                        &steps[0],
                        &page,
                        alloc_before,
                        self.profile_memory,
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
                let scanned = match kind {
                    GraphNodeType::Vertex => ids.vertices.len(),
                    GraphNodeType::Edge => ids.edges.len(),
                };
                Ok((page, next.is_none(), scanned as u64))
            }
            Pages::Chunks(rest) => {
                let page: Vec<Traverser<S>> =
                    rest.by_ref().take(self.current_page(context)).collect();
                let last = rest.len() == 0;
                let len = page.len() as u64;
                Ok((page, last, len))
            }
        }
    }

    /// Produces the next page of `pages` and runs it through the steps up to the terminal. What
    /// the page charges (its scan, then its steps) is given back when the steps are done.
    fn run_page(
        &self,
        context: &mut TraverserContext<'_, S>,
        pages: &mut Pages<S>,
    ) -> TraverserResult<PageRun<S>> {
        let mark = context.memory.mark();
        let paths = context.paths.node_count();
        let (page, last, page_len) = self.next_page(context, pages)?;
        let ran = crate::GraphTraversalSource::execute_span(
            self.steps,
            page,
            context,
            LevelAt::TOP,
            self.level,
            self.path_modes,
            self.after_source,
            self.terminal,
        );
        context.memory.restore(mark);
        Ok(PageRun {
            ran: ran?,
            last,
            page_len,
            paths,
        })
    }
}

/// What takes the pages' output at the segment's terminal: a `count()` adds up, a barrier is fed
/// ([`BarrierFeed::add`]) and finished with the last page.
struct Consumer<'a, 'g, S: GraphStorage + 'g> {
    /// The barrier's feed (`None` for a `count()`, and after the barrier is finished).
    feed: Option<Box<dyn BarrierFeed<'g, S> + 'a>>,
    /// The total of the pages' counts.
    counted: u64,
    /// The barrier's output, once finished.
    output: Option<Vec<Traverser<S>>>,
    /// The source elements in all, when known: with the first page's rows per element, an
    /// estimate of the rows a feeding barrier will take (`BarrierFeed::expect`, E7).
    source_total: Option<usize>,
    /// The pages' outputs so far, when the segment is collected (`StopKind::Collect`).
    collected: Option<Vec<Traverser<S>>>,
    /// What the collected rows have charged to the run's memory.
    collected_charge: u64,
}

impl<'a, 'g, S: GraphStorage + 'g> Consumer<'a, 'g, S> {
    /// Takes one page's output into the terminal.
    fn take(
        &mut self,
        segment: &Segment<'_, 'g, S>,
        context: &mut TraverserContext<'_, S>,
        run: PageRun<S>,
    ) -> TraverserResult<()> {
        let PageRun {
            ran,
            last,
            page_len,
            paths,
        } = run;
        let terminal = segment.terminal;
        let terminal_step = segment.steps.get(terminal);
        let terminal_at = segment.terminal_at();
        if let Some(collected) = self.collected.as_mut() {
            // The page's rows join the output (room first, then the charge and the checks of the
            // output's size, so the ceiling is met at the page boundary).
            let steps = segment.steps;
            let last = steps
                .iter()
                .take(terminal)
                .rposition(|step| !matches!(step, GraphStep::Modulator(_, _)))
                .unwrap_or(0);
            let last_at = LevelAt::TOP.step(logical_of(steps, last));
            let mut rows = ran.source;
            let grown = crate::traversal::capacity::grow_held(context, collected, rows.len())
                .and_then(|()| {
                    collected.append(&mut rows);
                    crate::traversal::step::charge_held_rows(
                        context,
                        &mut self.collected_charge,
                        collected.len(),
                        std::mem::size_of::<Traverser<S>>(),
                    )
                })
                .and_then(|()| context.check_traverser_limit(collected.len()));
            return grown.with_step_frame(
                || steps[last].get_name(),
                last_at,
                || plan_frame(steps, segment.level, last_at.index),
            );
        }
        match self.feed.as_mut() {
            None => {
                let page_count = match ran.counted_in {
                    Some(count) => count as u64,
                    None => bulk::total_bulk(context, &ran.source, "count")?,
                };
                self.counted = self.counted.checked_add(page_count).ok_or_else(|| {
                    Box::new(TraverserError::BulkOverflow {
                        step: "count".to_string(),
                    })
                })?;
                // Nothing refers to the page's paths now: the count is a number.
                drop(ran);
                context.paths.truncate(paths);
                context.memory.set_arena(context.paths.value_bytes());
                Ok(())
            }
            Some(sink) => {
                let started = Instant::now();
                if segment.is_profile
                    && let Some(step) = terminal_step
                {
                    context
                        .profile
                        .enter_step(terminal_at.child, terminal_at.index, || {
                            profile_step(step, path_mode_at(segment.path_modes, terminal))
                        });
                }
                let alloc_before = AllocSnapshot::capture(segment.profile_memory);
                let rows = ran.source.len();
                // Before the first page: the rows of every page, as this one's per element.
                if let Some(total) = self.source_total.take()
                    && page_len > 0
                    && !last
                {
                    let estimate = total as u128 * rows as u128 / u128::from(page_len);
                    sink.expect(u64::try_from(estimate).unwrap_or(u64::MAX));
                }
                context.path_mode = path_mode_at(segment.path_modes, terminal).clone();
                let drops_paths = sink.drops_paths();
                let added = segment.located(sink.add(context, ran.source));
                // The last page also finishes the barrier, in the same call.
                let fed = match added {
                    Ok(()) if last => match self.feed.take() {
                        Some(sink) => segment.located(sink.finish(context).map(|result| {
                            self.output = Some(result.unwrap_or_default());
                        })),
                        None => Ok(()),
                    },
                    other => other,
                };
                if drops_paths && fed.is_ok() {
                    context.paths.truncate(paths);
                    context.memory.set_arena(context.paths.value_bytes());
                }
                if segment.is_profile {
                    let produced = self.output.as_deref().unwrap_or(&[]);
                    let memory = terminal_step.and_then(|step| {
                        crate::GraphTraversalSource::step_memory_metrics(
                            step,
                            produced,
                            alloc_before,
                            segment.profile_memory,
                        )
                    });
                    context
                        .profile
                        .exit_step(started.elapsed(), rows, produced.len(), 0, memory);
                }
                fed
            }
        }
    }
}

impl<'g, S: GraphStorage + 'g> crate::GraphTraversalSource<'g, S> {
    /// Runs the paged segments `stops` of the top level (see the module docs) and answers the
    /// stream and the place the step loop goes on from. `None`: the plan runs as usual (a scan
    /// that fits one page).
    pub(super) fn execute_paged(
        steps: &[GraphStep<'g, S>],
        context: &mut TraverserContext<'_, S>,
        level: Option<&LevelPlan<'g, S>>,
        path_modes: &[PathMode],
        stops: &[PagedStop],
    ) -> TraverserResult<Option<(Vec<Traverser<S>>, SpanStart)>> {
        let Some(&first) = stops.first() else {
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
        // The stream, the place the loop goes on from, and the first segment still to run.
        let mut state: Option<(Vec<Traverser<S>>, SpanStart, usize)> = None;
        if let Some(GraphStep::Init(_, init)) = steps.first()
            && let Some((kind, label)) = Self::scan_of(&**init, context)
        {
            // A plain scan with the `count()` right after it (its folded `has()`s, if any,
            // checked while scanning) is counted while it scans: no page, no traverser.
            if first.position == 1 && matches!(steps.get(1), Some(GraphStep::Count(_, _))) {
                let counted =
                    Self::stream_count(steps, level, context, kind, label.as_deref(), source_mode)?;
                let (stream, start) = Self::resume_at_count(
                    steps,
                    context,
                    path_modes,
                    first.position,
                    counted,
                    SpanStart::default(),
                )?;
                state = Some((stream, start, 1));
            } else {
                // A scan the storage knows to fit one page runs as before, unread here.
                let source_total = Self::scan_size(steps, level, context, kind, label.as_deref())?;
                if source_total.is_some_and(|count| count <= page_size) {
                    return Ok(None);
                }
                let mut ids = PageIds::new();
                if let Some((page, next)) = Self::scan_page(
                    steps,
                    level,
                    context,
                    kind,
                    label.as_deref(),
                    (
                        0,
                        pressured_page(page_size, context.memory.process_pressure()),
                    ),
                    source_mode,
                    &mut ids,
                )? {
                    // A first page that ends the scan is not read again: it runs as the one
                    // page of the first segment.
                    let pages = Pages::Storage {
                        kind,
                        label,
                        next,
                        first: Some(page),
                        ids,
                    };
                    let (stream, start) = Self::run_segment(
                        steps,
                        context,
                        level,
                        path_modes,
                        first,
                        pages,
                        (SpanStart::default(), after_source, source_total),
                        (page_size, source_mode),
                    )?;
                    state = Some((stream, start, 1));
                }
            }
        }
        let (mut stream, mut start, from) = match state {
            Some(state) => state,
            None => {
                // The source runs at once (ids, an index, several labels, a storage that does
                // not page, an `inject`): its output goes on through the segments.
                let ran = Self::execute_span(
                    steps,
                    Vec::new(),
                    context,
                    LevelAt::TOP,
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
                (ran.source, resumed, 0)
            }
        };
        for stop in &stops[from..] {
            (stream, start) = Self::run_stop(
                steps,
                context,
                level,
                path_modes,
                *stop,
                (stream, start),
                page_size,
            )?;
        }
        Ok(Some((stream, start)))
    }

    /// The place the step loop goes on from at position `physical`, after the steps before it
    /// ran at once and left `ran`.
    fn resumed_at(
        steps: &[GraphStep<'g, S>],
        path_modes: &[PathMode],
        physical: usize,
        ran: &SpanEnd<S>,
    ) -> SpanStart {
        let before = steps
            .iter()
            .take(physical)
            .rposition(|step| !matches!(step, GraphStep::Modulator(_, _)))
            .unwrap_or(0);
        SpanStart {
            physical,
            logical: logical_of(steps, physical),
            untracked: path_mode_at(path_modes, before).is_none(),
            counted_in: ran.counted_in,
            buffer_charge: ran.buffer_charge,
            values_charge: ran.values_charge,
        }
    }

    /// Runs one segment `stop` after the first on the stream `stream` (`start`: where the loop
    /// is): the steps between the segments that take no pages run at once; the segment pages
    /// its input when it is larger than a page, else it runs at once too (as an unpaged plan
    /// does). Answers the stream and the place the loop goes on from.
    fn run_stop(
        steps: &[GraphStep<'g, S>],
        context: &mut TraverserContext<'_, S>,
        level: Option<&LevelPlan<'g, S>>,
        path_modes: &[PathMode],
        stop: PagedStop,
        (mut stream, mut start): (Vec<Traverser<S>>, SpanStart),
        page_size: usize,
    ) -> TraverserResult<(Vec<Traverser<S>>, SpanStart)> {
        let at = LevelAt::TOP;
        if start.physical < stop.first {
            let ran = Self::execute_span(
                steps, stream, context, at, level, path_modes, start, stop.first,
            )?;
            start = Self::resumed_at(steps, path_modes, stop.first, &ran);
            stream = ran.source;
        }
        // The first step after the segment's own steps (a terminal belongs to the segment).
        let mut end = stop.position;
        if stop.kind != StopKind::Collect {
            end += 1;
            while matches!(steps.get(end), Some(GraphStep::Modulator(_, _))) {
                end += 1;
            }
        }
        if stream.len() <= page_size {
            if end > start.physical {
                let stop_at = if stop.kind == StopKind::Collect {
                    stop.position
                } else {
                    stop.position + 1
                };
                let ran = Self::execute_span(
                    steps, stream, context, at, level, path_modes, start, stop_at,
                )?;
                start = Self::resumed_at(steps, path_modes, end, &ran);
                stream = ran.source;
            }
            return Ok((stream, start));
        }
        let after_source = SpanStart {
            physical: start.physical,
            logical: start.logical,
            untracked: start.untracked,
            ..SpanStart::default()
        };
        let total = stream.len();
        Self::run_segment(
            steps,
            context,
            level,
            path_modes,
            stop,
            Pages::Chunks(stream.into_iter()),
            (start, after_source, Some(total)),
            (page_size, path_mode_at(path_modes, 0)),
        )
    }

    /// Runs the segment `stop` over `pages` and answers its output and the place the step loop
    /// goes on from: at the `count()` (with the count as its input), after the barrier (with
    /// its output), or at the step after a collected run. `held` is what the segment's source
    /// charged to the run's memory (released with the output built).
    #[allow(clippy::too_many_arguments)]
    fn run_segment(
        steps: &[GraphStep<'g, S>],
        context: &mut TraverserContext<'_, S>,
        level: Option<&LevelPlan<'g, S>>,
        path_modes: &[PathMode],
        stop: PagedStop,
        mut pages: Pages<S>,
        (held, after_source, source_total): (SpanStart, SpanStart, Option<usize>),
        (page_size, source_mode): (usize, &PathMode),
    ) -> TraverserResult<(Vec<Traverser<S>>, SpanStart)> {
        let terminal = stop.position;
        let is_profile = context.strategy.contains(TraversalStrategy::ProfileEnabled);
        let segment = Segment {
            steps,
            level,
            path_modes,
            terminal,
            page_size,
            is_profile,
            profile_memory: is_profile && context.profile_type.contains(ProfileType::Memory),
            source_mode,
            after_source,
        };
        let terminal_step = steps.get(terminal);
        let mut consumer = Consumer {
            feed: match terminal_step {
                Some(GraphStep::FlatBarrier(_, barrier)) if stop.kind == StopKind::Feed => {
                    barrier.feed()
                }
                Some(GraphStep::Barrier(_, barrier)) if stop.kind == StopKind::Feed => {
                    barrier.feed()
                }
                _ => None,
            },
            counted: 0,
            output: None,
            source_total,
            collected: (stop.kind == StopKind::Collect).then(Vec::new),
            collected_charge: 0,
        };
        // What the source's buffer still has charged: a page's rows are given back as the page
        // is taken (the block itself is freed when the segment ends: the source stays one
        // `Vec`, its memory is not returned page by page).
        let mut held_buffer = held.buffer_charge;
        let row = std::mem::size_of::<Traverser<S>>() as u64;
        loop {
            let run = segment.run_page(context, &mut pages)?;
            let (last, page_len) = (run.last, run.page_len);
            consumer.take(&segment, context, run)?;
            if matches!(pages, Pages::Chunks(_)) {
                let given = held_buffer.min(page_len.saturating_mul(row));
                context.memory.release(given);
                held_buffer -= given;
            }
            if last {
                break;
            }
        }
        // The source's buffer goes with the last page it handed out.
        drop(pages);
        let held = SpanStart {
            buffer_charge: held_buffer,
            ..held
        };
        let Consumer {
            counted,
            mut output,
            collected,
            collected_charge,
            ..
        } = consumer;

        if stop.kind == StopKind::Count {
            // Resume at the `count()`, which reads the pages' count.
            return Self::resume_at_count(steps, context, path_modes, terminal, counted, held);
        }
        if let Some(rows) = collected {
            // Resume at the step after the run, with the collected rows as the stream.
            let before = steps
                .iter()
                .take(terminal)
                .rposition(|step| !matches!(step, GraphStep::Modulator(_, _)))
                .unwrap_or(0);
            let mode = path_mode_at(path_modes, before);
            context.memory.release(
                held.buffer_charge
                    .saturating_add(held.values_charge)
                    .saturating_add(collected_charge),
            );
            let buffer =
                (rows.capacity() as u64).saturating_mul(std::mem::size_of::<Traverser<S>>() as u64);
            context.memory.charge(buffer);
            let last_at = LevelAt::TOP.step(logical_of(steps, before));
            context
                .check_traverser_limit(rows.len())
                .and_then(|()| context.check_memory_boundary())
                .with_step_frame(
                    || steps[before].get_name(),
                    last_at,
                    || plan_frame(steps, level, last_at.index),
                )?;
            return Ok((
                rows,
                SpanStart {
                    physical: terminal,
                    logical: logical_of(steps, terminal),
                    untracked: mode.is_none(),
                    counted_in: None,
                    buffer_charge: buffer,
                    values_charge: 0,
                },
            ));
        }
        // Resume after the barrier, with its output as the stream.
        let mut result = output.take().unwrap_or_default();
        let mut physical = terminal + 1;
        while matches!(steps.get(physical), Some(GraphStep::Modulator(_, _))) {
            physical += 1;
        }
        let mode = path_mode_at(path_modes, terminal);
        // A `count()` right after the barrier reads one row that the barrier's step made (the
        // fused count of the step loop): the rows' total, or for a reducer 1 (0 without a row).
        let count_next = Self::is_count_step(steps.get(physical));
        let mut counted_in = None;
        if count_next {
            if matches!(terminal_step, Some(GraphStep::Barrier(_, _))) {
                let rows = if result.is_empty() { 0 } else { 1 };
                result = vec![Traverser::start(
                    context,
                    TraverserValue::Computed(ElementProperty::Number(rows.into()), None),
                )];
            } else {
                let total = bulk::total_bulk(context, &result, "count")?;
                counted_in = Some(usize::try_from(total).unwrap_or(usize::MAX));
                result = vec![
                    Traverser::start(
                        context,
                        TraverserValue::Computed(bulk::count_property(total, "count")?, None),
                    )
                    .start_path(&mut context.paths, mode)?,
                ];
            }
        } else if matches!(terminal_step, Some(GraphStep::Barrier(_, _))) {
            // A reducing barrier's row starts its path here, as the step loop does.
            let mut started = Vec::with_capacity(result.len());
            for traverser in result {
                started.push(traverser.start_path(&mut context.paths, mode)?);
            }
            result = started;
        }
        context
            .memory
            .release(held.buffer_charge.saturating_add(held.values_charge));
        let buffer =
            (result.capacity() as u64).saturating_mul(std::mem::size_of::<Traverser<S>>() as u64);
        context.memory.charge(buffer);
        segment.located(
            context
                .check_traverser_limit(result.len())
                .and_then(|()| context.check_memory_boundary()),
        )?;
        Ok((
            result,
            SpanStart {
                physical,
                logical: logical_of(steps, terminal) + 1,
                untracked: mode.is_none(),
                counted_in,
                buffer_charge: buffer,
                values_charge: 0,
            },
        ))
    }

    /// The stream and the place the step loop goes on from at the `count()` at `terminal`,
    /// which reads `counted` as its input (`held`: what the source that ran at once charged).
    fn resume_at_count(
        steps: &[GraphStep<'g, S>],
        context: &mut TraverserContext<'_, S>,
        path_modes: &[PathMode],
        terminal: usize,
        counted: u64,
        held: SpanStart,
    ) -> TraverserResult<(Vec<Traverser<S>>, SpanStart)> {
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
        Ok((
            vec![count],
            SpanStart {
                physical: terminal,
                logical: logical_of(steps, terminal),
                untracked: mode.is_none(),
                counted_in: Some(usize::try_from(counted).unwrap_or(usize::MAX)),
                buffer_charge: held.buffer_charge,
                values_charge: held.values_charge,
            },
        ))
    }

    /// The elements of the source's scan (`kind`, `label`) as the storage knows them: its
    /// element count, or with a label the statistics' count of the label; `None` when it does
    /// not know (no statistics). A scan of at most one page is not paged.
    fn scan_size(
        steps: &[GraphStep<'g, S>],
        level: Option<&LevelPlan<'g, S>>,
        context: &TraverserContext<'_, S>,
        kind: GraphNodeType,
        label: Option<&str>,
    ) -> TraverserResult<Option<usize>> {
        let storage = &*context.storage;
        let known = match (kind, label) {
            (GraphNodeType::Vertex, None) => storage.vertex_count().map(Some),
            (GraphNodeType::Edge, None) => storage.edge_count().map(Some),
            (GraphNodeType::Vertex, Some(label)) => storage
                .statistics()
                .map(|stats| stats.map(|stats| stats.vertex_label_count(label))),
            (GraphNodeType::Edge, Some(label)) => storage
                .statistics()
                .map(|stats| stats.map(|stats| stats.edge_label_count(label))),
        };
        let init_at = LevelAt::TOP.step(0);
        known.with_step_frame(
            || steps[0].get_name(),
            init_at,
            || plan_frame(steps, level, 0),
        )
    }

    /// Counts the elements of the source's scan (`kind`, `label`) that pass its folded `has()`
    /// conditions, without a traverser: the source step of a plain scan followed directly by
    /// `count()`. The profile records the source as one call whose output is the count, as the
    /// scan that hands its traversers to the `count()` records it.
    fn stream_count(
        steps: &[GraphStep<'g, S>],
        level: Option<&LevelPlan<'g, S>>,
        context: &mut TraverserContext<'_, S>,
        kind: GraphNodeType,
        label: Option<&str>,
        mode: &PathMode,
    ) -> TraverserResult<u64> {
        let Some(GraphStep::Init(_, init)) = steps.first() else {
            return Ok(0);
        };
        let init_at = LevelAt::TOP.step(0);
        let is_profile = context.strategy.contains(TraversalStrategy::ProfileEnabled);
        let profile_memory = is_profile && context.profile_type.contains(ProfileType::Memory);
        context.check_deadline().with_step_frame(
            || init.get_name(),
            init_at,
            || plan_frame(steps, level, 0),
        )?;
        let started = Instant::now();
        if is_profile {
            context
                .profile
                .enter_step(init_at.child, init_at.index, || {
                    profile_step(&steps[0], mode)
                });
        }
        let alloc_before = AllocSnapshot::capture(profile_memory);
        let filters = init.property_filters();
        let storage = &*context.storage;
        let deadline = &mut context.deadline;
        let counted = match (kind, label) {
            (GraphNodeType::Vertex, None) => storage.vertices().map_err(boxed).and_then(|scan| {
                count_passing(scan, deadline, |node| {
                    PropertyFilter::all_vertex(filters, storage, node)
                })
            }),
            (GraphNodeType::Vertex, Some(label)) => storage
                .vertices_by_label(label)
                .map_err(boxed)
                .and_then(|scan| {
                    count_passing(scan, deadline, |node| {
                        PropertyFilter::all_vertex(filters, storage, node)
                    })
                }),
            (GraphNodeType::Edge, None) => storage.edges().map_err(boxed).and_then(|scan| {
                count_passing(scan, deadline, |edge| {
                    PropertyFilter::all_edge(filters, storage, edge)
                })
            }),
            (GraphNodeType::Edge, Some(label)) => storage
                .edges_by_label(label)
                .map_err(boxed)
                .and_then(|scan| {
                    count_passing(scan, deadline, |edge| {
                        PropertyFilter::all_edge(filters, storage, edge)
                    })
                }),
        }
        .with_step_frame(|| init.get_name(), init_at, || plan_frame(steps, level, 0))?;
        if is_profile {
            let memory = Self::step_memory_metrics(&steps[0], &[], alloc_before, profile_memory);
            let out = usize::try_from(counted).unwrap_or(usize::MAX);
            context
                .profile
                .exit_step(started.elapsed(), 0, out, 0, memory);
        }
        Ok(counted)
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
        buffers: &mut PageIds<S>,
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
        let (page, next) = match kind {
            GraphNodeType::Vertex => {
                let ids = &mut buffers.vertices;
                ids.clear();
                let next = match context.storage.vertex_scan_page(label, cursor, size, ids) {
                    Ok(next) => next,
                    Err(crate::error::GraphError::Unsupported { .. }) => return Ok(None),
                    Err(error) => return located(error).map(|()| None),
                };
                let page = fill_page(
                    context,
                    ids,
                    TraverserValue::Vertex,
                    |storage, id| PropertyFilter::all_vertex(filters, storage, id),
                    filters.is_empty(),
                );
                (page, next)
            }
            GraphNodeType::Edge => {
                let ids = &mut buffers.edges;
                ids.clear();
                let next = match context.storage.edge_scan_page(label, cursor, size, ids) {
                    Ok(next) => next,
                    Err(crate::error::GraphError::Unsupported { .. }) => return Ok(None),
                    Err(error) => return located(error).map(|()| None),
                };
                let page = fill_page(
                    context,
                    ids,
                    TraverserValue::Edge,
                    |storage, id| PropertyFilter::all_edge(filters, storage, id),
                    filters.is_empty(),
                );
                (page, next)
            }
        };
        let mut page =
            page.with_step_frame(|| init.get_name(), init_at, || plan_frame(steps, level, 0))?;
        // A path recorded from the source on: one node per traverser, after the page is built.
        if matches!(mode, PathMode::Full) {
            for traverser in page.iter_mut() {
                traverser.path =
                    context
                        .paths
                        .push(PathRef::NONE, traverser.value.clone(), None)?;
            }
        }
        Ok(Some((page, next)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_is_halved_at_each_pressure_step_down_to_the_floor() {
        let base = PAGE_MAX;
        assert_eq!(pressured_page(base, None), base);
        assert_eq!(pressured_page(base, Some(0)), base);
        assert_eq!(pressured_page(base, Some(49)), base);
        assert_eq!(pressured_page(base, Some(50)), base / 2);
        assert_eq!(pressured_page(base, Some(69)), base / 2);
        assert_eq!(pressured_page(base, Some(70)), base / 4);
        assert_eq!(pressured_page(base, Some(84)), base / 4);
        assert_eq!(pressured_page(base, Some(85)), base / 8);
        assert_eq!(pressured_page(base, Some(u64::MAX)), base / 8);
        // Never below the floor, and a base at the floor stays there.
        assert_eq!(pressured_page(512, Some(99)), PAGE_MIN);
        assert_eq!(pressured_page(PAGE_MIN, Some(99)), PAGE_MIN);
        assert_eq!(pressured_page(100, Some(99)), 100);
    }

    #[test]
    fn the_pressure_never_widens_a_page() {
        for used in [0, 50, 70, 85, 120] {
            assert!(pressured_page(PAGE_MAX, Some(used)) <= PAGE_MAX);
        }
    }
}
