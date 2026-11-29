//! The per-thread cache of prepared GQL queries (issue #43): what `gql()` / `gql_with()` would
//! otherwise parse and bind again on every call.
//!
//! The key is the query text; an entry holds the [`BoundQuery`], which is a pure function of
//! the text (parameter values, the catalog, the schema, indexes and statistics are never read
//! by the parser or the binder; the supplied parameter names only feed the binder's
//! missing-parameter check, which a hit repeats against [`BoundQuery::parameters`], falling back
//! to the uncached path when one is missing so that its error stays the same). The lowering,
//! which inlines the parameter values, runs on every call.
//!
//! Not cached: a query that calls a saved query (`CALL folder.name(..)`, resolved against the
//! catalog with the parameter values), a query that fails to parse or bind, and a text longer
//! than [`MAX_CACHED_TEXT`]. The analysis paths that lower with placeholder values
//! (`planned_writes`, `saved_query_plan`, the merge texts) never use it.
//!
//! One cache per thread, like the compiled bodies of saved queries (`script/saved_query.rs`):
//! no lock, no `Send` requirement, and each worker thread warms its own entries. It holds at
//! most [`CACHE_CAPACITY`] entries and starts over when full.
//!
//! Debug builds check every hit: the text is parsed and bound again and must give the cached
//! entry. With the environment variable `GRAPHERSAL_GQL_CACHE_CHECK` set (debug builds only),
//! every `gql()` call prepares its query twice, cold then warm, and runs the warm form, so a
//! test suite exercises the warm path for every query it runs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::bind::BoundQuery;

/// How many prepared queries one thread keeps before it starts over.
pub(crate) const CACHE_CAPACITY: usize = 256;

/// The longest query text (in bytes) the cache keeps; a longer one is prepared on every call.
pub(crate) const MAX_CACHED_TEXT: usize = 16 * 1024;

/// One prepared query: everything about it that depends only on its text.
#[derive(Debug)]
pub(crate) struct Prepared {
    /// The bound query.
    pub(crate) bound: BoundQuery,
}

impl Prepared {
    /// Whether every parameter the query reads is among `supplied` (else the uncached path
    /// raises the binder's error).
    pub(crate) fn supplied_by(&self, mut supplied: impl FnMut(&str) -> bool) -> bool {
        self.bound.parameters.iter().all(|p| supplied(&p.name))
    }
}

thread_local! {
    /// The prepared queries of this thread, by text.
    static PREPARED: RefCell<HashMap<Box<str>, Rc<Prepared>>> = RefCell::new(HashMap::new());
}

/// The prepared query of `text`, when this thread has one.
pub(crate) fn get(text: &str) -> Option<Rc<Prepared>> {
    let hit = PREPARED.with(|cache| cache.borrow().get(text).cloned());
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
        let mut cache = cache.borrow_mut();
        if cache.len() >= CACHE_CAPACITY {
            cache.clear();
        }
        cache.insert(text.into(), prepared);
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
    }

    thread_local! {
        static COUNTS: Cell<[u64; 2]> = const { Cell::new([0; 2]) };
    }

    pub(crate) fn count(event: Event) {
        COUNTS.with(|c| {
            let mut counts = c.get();
            counts[event as usize] += 1;
            c.set(counts);
        });
    }

    /// The events of this thread so far: `[hits, misses]`.
    pub(crate) fn get() -> [u64; 2] {
        COUNTS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests;
