//! The per-thread cache of prepared GQL queries (issue #43): what `gql()` / `gql_with()` would
//! otherwise parse, bind and plan again on every call.
//!
//! The key is the query text; an entry holds the [`BoundQuery`], which is a pure function of
//! the text (parameter values, the catalog, the schema, indexes and statistics are never read
//! by the parser or the binder; the supplied parameter names only feed the binder's
//! missing-parameter check, which a hit repeats against [`BoundQuery::parameters`], falling back
//! to the uncached path when one is missing so that its error stays the same), and the last
//! [`LogicalPlan`]s (two, [`PLANS_KEPT`]) with the facts each was planned from. The planner
//! reads the graph only through [`PlannerFacts`] and never reads parameter values;
//! [`Recording`] keeps every question it asked with its answer, and a hit asks them again of
//! the current graph: a plan is reused
//! only when every answer is the same, so it is always the plan a fresh call would make (the
//! planner asks for label counts only when they decide, `Planner::cmp_rank`, so a plan whose
//! start the levels decide survives writes). Any graph and storage type may ask: the check is
//! against the facts of the graph at hand.
//!
//! Each plan keeps its lowering too (perf wave 3 E3): up to [`TEMPLATES_KEPT`] templates
//! (`lower/template.rs`), lowered with every `$name` a slot and the tests of the values the
//! lowering read itself ([`super::template`]); a call whose values pass a template's tests only
//! instantiates it, with its values in the slots. A template is part of its plan, so whatever
//! replans (a fact that changed) lowers again; nothing else the lowering reads can change (it
//! reads the bound query, the plan and the values, never the graph, the options or the
//! clock). A plan whose lowering cannot be kept (it read a value too large to keep) is lowered
//! on every call. The template also keeps the query-statistics key of its runs
//! (`traversal::workload_key`). The optimizer and everything at run time (options, limits, the
//! schema, clocks, permissions) run on every call.
//!
//! Not cached: a query that calls a saved query (`CALL folder.name(..)`, resolved against the
//! catalog with the parameter values), a query that fails to parse or bind, and a text longer
//! than [`MAX_CACHED_TEXT`]. The analysis paths that lower with placeholder values
//! (`planned_writes`, `saved_query_plan`, the merge texts) never use it.
//!
//! One cache per thread, like the compiled bodies of saved queries (`script/saved_query.rs`):
//! no lock, no `Send` requirement, and each worker thread warms its own entries. It holds at
//! most [`crate::exec::query_cache_capacity`] entries (256 unless the host sets it, at run time)
//! and evicts the least recently used one when full (`query_cache.rs`).
//!
//! Debug builds check every hit: the text is parsed and bound again and must give the cached
//! binding, and a reused plan must equal the one planned afresh. With the environment variable `GRAPHERSAL_GQL_CACHE_CHECK` set (debug builds only),
//! every `gql()` call prepares its query twice, cold then warm, and runs the warm form, so a
//! test suite exercises the warm path for every query it runs.

use std::cell::RefCell;
use std::rc::Rc;

use super::bind::BoundQuery;
use super::lower::template::Template;
use super::plan::LogicalPlan;
use super::planner::PlannerFacts;
use crate::query_cache::Lru;
use crate::{CompactString, ElementProperty};

/// How many prepared queries one thread keeps by default;
/// [`crate::exec::set_query_cache_capacity`] changes it at run time.
#[cfg(test)]
pub(crate) const CACHE_CAPACITY: usize = crate::query_cache::DEFAULT_CAPACITY;

/// The longest query text (in bytes) the cache keeps; a longer one is prepared on every call.
pub(crate) const MAX_CACHED_TEXT: usize = 16 * 1024;

/// How many plans one prepared query keeps (each with the facts it was planned from), the most
/// recently used first. Two, so that a text planned alternately for two graphs keeps both plans:
/// a writing query's call classifies its plan on an empty scratch graph
/// (`ScriptGraphTraversalSource::plan_writes`) before it runs on the real one, and with one
/// slot each would replan the other's plan away on every call.
const PLANS_KEPT: usize = 2;

/// One prepared query: everything about it that depends only on its text, and its last plans.
#[derive(Debug)]
pub(crate) struct Prepared {
    /// The bound query.
    pub(crate) bound: BoundQuery,
    /// The last plans with the facts they were planned from, the most recently used first.
    planned: RefCell<Vec<Rc<Planned>>>,
}

/// A plan and the facts it was planned from.
pub(crate) struct Planned {
    /// The plan.
    pub(crate) plan: LogicalPlan,
    /// Every question the planner asked, with its answer.
    facts: Vec<Fact>,
    /// The lowerings of the plan kept as templates (perf wave 3 E3, [`Template`]), the most
    /// recently used first, at most [`TEMPLATES_KEPT`]: each holds for the calls whose values
    /// pass its conditions.
    templates: RefCell<Vec<Rc<Template>>>,
    /// A lowering of the plan could not be kept (it read a value too large to keep, or holds
    /// what a template cannot instantiate): every call lowers the plan afresh.
    refused: std::cell::Cell<bool>,
}

impl std::fmt::Debug for Planned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Planned")
            .field("plan", &self.plan)
            .field("facts", &self.facts)
            .field("templates", &self.templates.borrow().len())
            .finish()
    }
}

/// How many templates one plan keeps: the lowerings for values that differ in what the
/// lowering reads of them (a value that fits a pushed comparison and one that does not, a
/// pattern compiled once, ..).
const TEMPLATES_KEPT: usize = 4;

impl Planned {
    /// The kept template whose conditions the call's `params` pass (now the most recently
    /// used one).
    pub(crate) fn template(
        &self,
        params: &[(CompactString, ElementProperty)],
    ) -> Option<Rc<Template>> {
        let mut kept = self.templates.borrow_mut();
        let at = kept.iter().position(|template| template.holds(params))?;
        let template = kept.remove(at);
        kept.insert(0, Rc::clone(&template));
        #[cfg(test)]
        stats::count(stats::Event::TemplateHit);
        Some(template)
    }

    /// Keeps `template` (in place of the least recently used one).
    pub(crate) fn keep(&self, template: Template) -> Rc<Template> {
        let template = Rc::new(template);
        let mut kept = self.templates.borrow_mut();
        kept.truncate(TEMPLATES_KEPT - 1);
        kept.insert(0, Rc::clone(&template));
        template
    }

    /// Whether every call lowers the plan afresh ([`Self::refuse`]).
    pub(crate) fn refused(&self) -> bool {
        self.refused.get()
    }

    /// No lowering of the plan is kept from now on.
    pub(crate) fn refuse(&self) {
        self.refused.set(true);
        self.templates.borrow_mut().clear();
    }

    /// The conditions of the most recently used template, as text (tests).
    #[cfg(test)]
    pub(crate) fn template_conditions(&self) -> Option<Vec<String>> {
        self.templates.borrow().first().map(|t| t.conditions())
    }
}

/// One question the planner asked about the graph, with its answer.
#[derive(Debug, Clone, PartialEq)]
enum Fact {
    VertexLabelCount(String, Option<u64>),
    VertexCount(Option<u64>),
    VertexIndex(String, String, bool),
    AnyLabelVertexIndex(String, bool),
}

impl Fact {
    /// Whether `facts` answer the question the same way.
    fn holds(&self, facts: &dyn PlannerFacts) -> bool {
        match self {
            Fact::VertexLabelCount(label, count) => facts.vertex_label_count(label) == *count,
            Fact::VertexCount(count) => facts.vertex_count() == *count,
            Fact::VertexIndex(label, key, served) => facts.has_vertex_index(label, key) == *served,
            Fact::AnyLabelVertexIndex(key, served) => {
                facts.has_any_label_vertex_index(key) == *served
            }
        }
    }
}

/// [`PlannerFacts`] that keep every question asked and its answer (each once).
pub(crate) struct Recording<'f> {
    facts: &'f dyn PlannerFacts,
    asked: RefCell<Vec<Fact>>,
}

impl<'f> Recording<'f> {
    /// Records the questions asked of `facts`.
    pub(crate) fn new(facts: &'f dyn PlannerFacts) -> Self {
        Recording {
            facts,
            asked: RefCell::new(Vec::new()),
        }
    }

    fn note(&self, fact: Fact) {
        let mut asked = self.asked.borrow_mut();
        if !asked.contains(&fact) {
            asked.push(fact);
        }
    }
}

impl PlannerFacts for Recording<'_> {
    fn vertex_label_count(&self, label: &str) -> Option<u64> {
        let count = self.facts.vertex_label_count(label);
        self.note(Fact::VertexLabelCount(label.to_string(), count));
        count
    }
    fn vertex_count(&self) -> Option<u64> {
        let count = self.facts.vertex_count();
        self.note(Fact::VertexCount(count));
        count
    }
    fn has_vertex_index(&self, label: &str, key: &str) -> bool {
        let served = self.facts.has_vertex_index(label, key);
        self.note(Fact::VertexIndex(
            label.to_string(),
            key.to_string(),
            served,
        ));
        served
    }
    fn has_any_label_vertex_index(&self, key: &str) -> bool {
        let served = self.facts.has_any_label_vertex_index(key);
        self.note(Fact::AnyLabelVertexIndex(key.to_string(), served));
        served
    }
}

impl Prepared {
    /// A prepared query of `bound`, not planned yet.
    pub(crate) fn new(bound: BoundQuery) -> Self {
        Prepared {
            bound,
            planned: RefCell::new(Vec::with_capacity(PLANS_KEPT)),
        }
    }

    /// The plan for a graph with `facts`: a kept one when every fact it was planned from still
    /// holds, else planned again (and kept, in place of the least recently used one).
    pub(crate) fn plan(&self, facts: &dyn PlannerFacts) -> Rc<Planned> {
        let reused = {
            let mut kept = self.planned.borrow_mut();
            let at = kept
                .iter()
                .position(|planned| planned.facts.iter().all(|fact| fact.holds(facts)));
            at.map(|at| {
                let planned = kept.remove(at);
                kept.insert(0, Rc::clone(&planned));
                planned
            })
        };
        if let Some(planned) = reused {
            debug_assert!(
                super::planner::plan(&self.bound, facts, None) == planned.plan,
                "a reused GQL plan differs from a fresh one"
            );
            return planned;
        }
        #[cfg(test)]
        stats::count(stats::Event::Plan);
        let recording = Recording::new(facts);
        let plan = super::planner::plan(&self.bound, &recording, None);
        let planned = Rc::new(Planned {
            plan,
            facts: recording.asked.into_inner(),
            templates: RefCell::new(Vec::new()),
            refused: std::cell::Cell::new(false),
        });
        let mut kept = self.planned.borrow_mut();
        kept.truncate(PLANS_KEPT - 1);
        kept.insert(0, Rc::clone(&planned));
        planned
    }

    /// The facts the most recently used plan was planned from, as text (tests).
    #[cfg(test)]
    pub(crate) fn planned_facts(&self) -> Vec<String> {
        self.planned
            .borrow()
            .first()
            .map(|p| p.facts.iter().map(|f| format!("{f:?}")).collect())
            .unwrap_or_default()
    }

    /// Whether every parameter the query reads is among `supplied` (else the uncached path
    /// raises the binder's error).
    pub(crate) fn supplied_by(&self, mut supplied: impl FnMut(&str) -> bool) -> bool {
        self.bound.parameters.iter().all(|p| supplied(&p.name))
    }
}

thread_local! {
    /// The prepared queries of this thread, by text.
    static PREPARED: RefCell<Lru<Rc<Prepared>>> = RefCell::new(Lru::default());
}

/// The prepared query of `text`, when this thread has one.
pub(crate) fn get(text: &str) -> Option<Rc<Prepared>> {
    let hit = PREPARED.with(|cache| cache.borrow_mut().get(text).cloned());
    #[cfg(test)]
    stats::count(if hit.is_some() {
        stats::Event::Hit
    } else {
        stats::Event::Miss
    });
    hit
}

/// Keeps `prepared` for `text` (ignored for a text longer than [`MAX_CACHED_TEXT`]).
pub(crate) fn insert(text: &str, prepared: Rc<Prepared>) {
    if text.len() > MAX_CACHED_TEXT {
        return;
    }
    PREPARED.with(|cache| {
        cache
            .borrow_mut()
            .insert(text, prepared, crate::query_cache::capacity());
    });
}

/// Whether `GRAPHERSAL_GQL_CACHE_CHECK` asks every call to prepare cold, then warm (debug
/// builds only; read once).
#[cfg(debug_assertions)]
pub(crate) fn check_mode() -> bool {
    static MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        std::env::var_os("GRAPHERSAL_GQL_CACHE_CHECK").is_some_and(|v| !v.is_empty())
    })
}

/// The number of entries this thread holds (tests).
#[cfg(test)]
pub(crate) fn len() -> usize {
    PREPARED.with(|cache| cache.borrow().len())
}

/// Empties this thread's cache (tests).
#[cfg(test)]
pub(crate) fn clear() {
    PREPARED.with(|cache| cache.borrow_mut().clear());
}

/// Per-thread counters of cache events (tests).
#[cfg(test)]
pub(crate) mod stats {
    use std::cell::Cell;

    /// A cache event.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Event {
        /// A text found.
        Hit,
        /// A text not found.
        Miss,
        /// A query planned (no plan yet, or a fact it was planned from changed).
        Plan,
        /// A plan lowered (no template of it held for the call's values).
        Lower,
        /// A kept template held for the call's values (no lowering).
        TemplateHit,
    }

    thread_local! {
        static COUNTS: Cell<[u64; 5]> = const { Cell::new([0; 5]) };
    }

    pub(crate) fn count(event: Event) {
        COUNTS.with(|c| {
            let mut counts = c.get();
            counts[event as usize] += 1;
            c.set(counts);
        });
    }

    /// The events of this thread so far: `[hits, misses, plans]`.
    pub(crate) fn get() -> [u64; 3] {
        let [hits, misses, plans, ..] = COUNTS.with(Cell::get);
        [hits, misses, plans]
    }

    /// The lowering events of this thread so far: `[lowerings, template hits]`.
    pub(crate) fn lowering() -> [u64; 2] {
        let [.., lowerings, template_hits] = COUNTS.with(Cell::get);
        [lowerings, template_hits]
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod template_tests;
