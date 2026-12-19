//! The process memory ceiling as a PROCESS setting: `graphersal::exec::set_memory_limit`,
//! `set_memory_headroom` and `memory_limit`. A separate target (an exception to the one
//! integration-test binary, listed in `tests/all/main.rs`): the tests here change process-global
//! state, which would affect the tests of `tests/all` running in parallel. The tests of this
//! target serialize on [`LOCK`] and restore the default (`auto`) when they end.
//!
//! Built with the feature `alloc-tracking`, this target installs the tracking allocator, so the
//! same tests check the TRACKED mode (the process's live heap is compared); without it they check
//! the ESTIMATED mode (the graph's footprint plus what a query holds and adds):
//! `cargo test -p graphersal --features script,alloc-tracking --test memory_ceiling`.

use std::sync::{Mutex, MutexGuard};

use graphersal::exec::{self, MemoryLimit, MemoryLimitSource};
use graphersal::prelude::*;

#[cfg(feature = "alloc-tracking")]
#[global_allocator]
static ALLOCATOR: graphersal::alloc_tracking::TrackingAllocator<peak::Peak> =
    graphersal::alloc_tracking::TrackingAllocator::wrapping(peak::Peak);

/// The exact live heap and its peak, counted under the tracking allocator (a pass-through: it
/// changes nothing for the other tests of this target). Used by the overshoot tests.
#[cfg(feature = "alloc-tracking")]
mod peak {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    pub struct Peak;
    pub static LIVE: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK: AtomicUsize = AtomicUsize::new(0);

    fn grow(n: usize) {
        let now = LIVE.fetch_add(n, Relaxed) + n;
        PEAK.fetch_max(now, Relaxed);
    }

    // SAFETY: every call is forwarded to `System` with the arguments it was given.
    unsafe impl GlobalAlloc for Peak {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            grow(l.size());
            unsafe { System.alloc(l) }
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            grow(l.size());
            unsafe { System.alloc_zeroed(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            LIVE.fetch_sub(l.size(), Relaxed);
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            if new > l.size() {
                grow(new - l.size());
            } else {
                LIVE.fetch_sub(l.size() - new, Relaxed);
            }
            unsafe { System.realloc(p, l, new) }
        }
    }
}

/// Serializes the tests of this target: they share the process setting.
static LOCK: Mutex<()> = Mutex::new(());

/// Holds [`LOCK`] and restores the default ceiling when dropped (also after a failed assertion).
struct Guard(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for Guard {
    fn drop(&mut self) {
        exec::set_memory_limit(MemoryLimit::Auto).unwrap();
        exec::set_memory_headroom(None).unwrap();
    }
}

fn exclusive() -> Guard {
    Guard(
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Whether this binary counts the live heap (feature `alloc-tracking`).
fn tracked() -> bool {
    cfg!(feature = "alloc-tracking")
}

/// The error under the step frames of `err`.
fn root(err: &TraverserError) -> &TraverserError {
    let mut current = err;
    while let TraverserError::StepFailed { source, .. } = current {
        current = source;
    }
    current
}

#[test]
fn the_default_is_auto_and_on() {
    if skip_on_ci("memory") {
        return;
    }
    let _guard = exclusive();
    let limit = exec::memory_limit().unwrap();
    assert_eq!(limit.setting(), MemoryLimit::Auto);
    assert_eq!(limit.headroom(), None);
    if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        assert!(
            matches!(
                limit.source(),
                MemoryLimitSource::Cgroup | MemoryLimitSource::PhysicalMemory
            ),
            "{limit:?}"
        );
        assert!(limit.bytes().unwrap() >= 64 << 20, "{limit:?}");
    }
    // Ordinary queries run under it.
    let graph = TraversalGraph::tinkerpop_modern();
    assert_eq!(
        graph.traversal().v(None).count().next().unwrap(),
        Some(6.into())
    );
}

#[test]
fn a_configured_ceiling_is_reported_and_enforced() {
    let _guard = exclusive();
    let graph = TraversalGraph::tinkerpop_modern();
    // Far below anything the process holds (tracked) or the graph's footprint (estimated).
    exec::set_memory_limit(MemoryLimit::Bytes(1_000)).unwrap();
    let limit = exec::memory_limit().unwrap();
    assert_eq!(limit.bytes(), Some(1_000));
    assert_eq!(limit.source(), MemoryLimitSource::Configured);
    assert_eq!(limit.source().as_str(), "configured");
    let err = graph.traversal().v(None).count().next().unwrap_err();
    match root(&err) {
        TraverserError::ResourceLimitExceeded {
            limit,
            max,
            observed,
            ..
        } => {
            assert_eq!(limit, "memory.limit");
            assert_eq!(*max, Some(1_000));
            assert!(observed.unwrap() > 1_000);
        }
        other => panic!("expected ResourceLimitExceeded, got {other:?}"),
    }
    let help = err.help().unwrap();
    let measure = if tracked() {
        "The figure is tracked: the process's exact live heap"
    } else {
        "The figure is estimated (no tracking allocator in this process)"
    };
    assert!(help.contains(measure), "{help}");
    assert!(help.contains("--memory-limit"), "{help}");
    // A write over the ceiling leaves nothing.
    let mut writable = TraversalGraph::tinkerpop_modern();
    assert!(writable.traversal_mut().add_v("x").next().is_err());
    assert_eq!(writable.vertex_count(), 6);
    // Raised again, the same graph answers.
    exec::set_memory_limit(MemoryLimit::Bytes(1 << 40)).unwrap();
    assert_eq!(
        graph.traversal().v(None).count().next().unwrap(),
        Some(6.into())
    );
}

#[test]
fn none_turns_the_ceiling_off() {
    let _guard = exclusive();
    exec::set_memory_limit(MemoryLimit::Unlimited).unwrap();
    let limit = exec::memory_limit().unwrap();
    assert_eq!(limit.bytes(), None);
    assert_eq!(limit.source(), MemoryLimitSource::Unlimited);
    assert_eq!(limit.source().as_str(), "none");
    let graph = TraversalGraph::tinkerpop_modern();
    assert_eq!(
        graph.traversal().v(None).count().next().unwrap(),
        Some(6.into())
    );
    // A test scope still lowers the ceiling for its thread.
    assert!(exec::memory_limit_scope(1_000, || graph.traversal().v(None).count().next()).is_err());
}

#[test]
fn invalid_values_are_refused_and_change_nothing() {
    let _guard = exclusive();
    exec::set_memory_limit(MemoryLimit::Bytes(5 << 30)).unwrap();
    let err = exec::set_memory_limit(MemoryLimit::Bytes(0)).unwrap_err();
    assert!(
        matches!(&*err, TraverserError::InvalidOption { key, .. } if key == "memory.limit"),
        "{err:?}"
    );
    assert_eq!(exec::memory_limit().unwrap().bytes(), Some(5 << 30));
    assert!("-1".parse::<MemoryLimit>().is_err());
}

#[test]
fn the_headroom_is_kept_and_reported() {
    let _guard = exclusive();
    exec::set_memory_headroom(Some(256 << 20)).unwrap();
    let limit = exec::memory_limit().unwrap();
    assert_eq!(limit.headroom(), Some(256 << 20));
    // It applies to a cgroup limit only; on a machine without one the physical default stays.
    if limit.source() == MemoryLimitSource::PhysicalMemory {
        exec::set_memory_headroom(None).unwrap();
        assert_eq!(exec::memory_limit().unwrap().bytes(), limit.bytes());
    }
}

#[test]
fn a_thread_scope_lowers_the_process_ceiling() {
    let _guard = exclusive();
    exec::set_memory_limit(MemoryLimit::Bytes(1 << 40)).unwrap();
    // The process ceiling is far above; the lower scope of this thread wins.
    let graph = TraversalGraph::tinkerpop_modern();
    let err =
        exec::memory_limit_scope(1_000, || graph.traversal().v(None).count().next()).unwrap_err();
    assert!(
        matches!(
            root(&err),
            TraverserError::ResourceLimitExceeded {
                max: Some(1_000),
                ..
            }
        ),
        "{err:?}"
    );
}

/// A Store whose graph does not fit under the PROCESS ceiling refuses the open before any
/// element is read, and its help names the minimum to raise the ceiling to (tracked: the live
/// heap plus the graph's estimate). The same store opens once the ceiling is raised.
#[test]
#[cfg(feature = "persist")]
fn a_store_open_over_the_process_ceiling_names_the_minimum_needed() {
    // The live heap is measured only with the tracking allocator (feature `alloc-tracking`).
    if cfg!(feature = "alloc-tracking") && skip_on_ci("memory") {
        return;
    }
    use graphersal::error::DiagnosticError;
    use graphersal::persist::{MemDir, PersistError, Store, StoreDir, StoreOptions};
    let _guard = exclusive();
    let dir: std::sync::Arc<dyn StoreDir> = std::sync::Arc::new(MemDir::named("ceiling-open"));
    let mut graph = TraversalGraph::new();
    for i in 0..2000 {
        graph
            .traversal_mut()
            .add_v("person")
            .property("name", format!("person {i}"))
            .iterate()
            .unwrap();
    }
    let options = || StoreOptions::new().with_checkpoint_after_bytes(0);
    Store::create_with(&dir, graph, options())
        .unwrap()
        .close()
        .unwrap();
    let live = graphersal::exec::memory_room().unwrap().live_bytes();
    assert_eq!(live.is_some(), tracked());
    // A ceiling just above what the process holds now: the graph does not fit.
    let ceiling = live.unwrap_or(0) + 10_000;
    exec::set_memory_limit(MemoryLimit::Bytes(ceiling)).unwrap();
    let err = match Store::open(&dir, options()) {
        Err(err) => err,
        Ok(_) => panic!("the open was not refused"),
    };
    let PersistError::MemoryBudget {
        needed,
        limit,
        operation,
        in_use,
        setting,
        ..
    } = &err
    else {
        panic!("expected MemoryBudget, got {err:?}");
    };
    assert_eq!(
        (*operation, *setting, *limit),
        ("store open", "memory.limit", ceiling)
    );
    assert_eq!(in_use.is_some(), tracked());
    let minimum = in_use.unwrap_or(0) + needed;
    let help = err.help().unwrap();
    assert!(
        help.contains(&format!("at least {minimum} bytes")),
        "{help}"
    );
    assert!(help.contains("--memory-limit"), "{help}");
    exec::set_memory_limit(MemoryLimit::Bytes(minimum.max(ceiling) * 4 + (64 << 20))).unwrap();
    let store = Store::open(&dir, options()).unwrap();
    assert_eq!(store.graph().read().vertex_count(), 2000);
    store.close().unwrap();
}

/// A checkpoint that runs into the process ceiling stops with the ceiling's error, writes
/// nothing visible and leaves the store working: the snapshot of a large graph runs for a
/// while, so the encoder checks the ceiling at every chunk, not only before it starts.
#[test]
#[cfg(feature = "persist")]
fn a_checkpoint_over_the_process_ceiling_stops_and_leaves_the_store_working() {
    // The live heap is measured only with the tracking allocator (feature `alloc-tracking`).
    if !tracked() || skip_on_ci("memory") {
        return;
    }
    use graphersal::persist::{MemDir, Store, StoreDir, StoreOptions};
    let _guard = exclusive();
    let dir: std::sync::Arc<dyn StoreDir> =
        std::sync::Arc::new(MemDir::named("ceiling-checkpoint"));
    let store = Store::create(&dir, StoreOptions::new().with_checkpoint_after_bytes(0)).unwrap();
    for i in 0..3000 {
        store
            .graph()
            .write()
            .traversal_mut()
            .add_v("person")
            .property("name", format!("person {i}"))
            .iterate()
            .unwrap();
    }
    let before = store.snapshots().unwrap().len();
    // Just above what the process holds: not even the id index of the encoder fits.
    let live = graphersal::exec::memory_room()
        .unwrap()
        .live_bytes()
        .unwrap();
    exec::set_memory_limit(MemoryLimit::Bytes(live + 1000)).unwrap();
    let err = store.checkpoint(Some("too big")).unwrap_err();
    assert!(err.to_string().contains("memory.limit"), "{err}");
    assert_eq!(store.snapshots().unwrap().len(), before);
    // The ceiling lifted: the same store checkpoints.
    exec::set_memory_limit(MemoryLimit::Bytes(live * 4 + (64 << 20))).unwrap();
    let info = store.checkpoint(Some("fits")).unwrap();
    assert_eq!(info.vertex_count, 3000);
    store.close().unwrap();
}

/// The per-query limit `traversal.max_materialized_bytes` counts the LIVE bytes the query holds
/// at once (tracked: the live heap of its thread since it started; estimated: the engine's
/// count), never a sum of allocations: a chain of twenty `fold().unfold()` holds no more at
/// once than one (within allocator noise), and runs under a limit far below the sum of its
/// lists. What a writing query adds to the GRAPH does not count against it.
#[test]
fn the_per_query_limit_counts_live_bytes_when_tracked() {
    // The live heap is measured only with the tracking allocator (feature `alloc-tracking`).
    if cfg!(feature = "alloc-tracking") && skip_on_ci("memory") {
        return;
    }
    const LIMIT: &str = "traversal.max_materialized_bytes";
    let _guard = exclusive();
    let mut graph = TraversalGraph::new();
    for _ in 0..5000 {
        graph.traversal_mut().add_v("x").iterate().unwrap();
    }
    let peak = |graph: &TraversalGraph, folds: usize| {
        let mut traversal = graph.traversal().with(LIMIT, 1i64 << 40).v(None);
        for _ in 0..folds {
            traversal = traversal.fold().unfold();
        }
        let metrics = traversal.count().profile().unwrap();
        let memory = metrics.memory().unwrap();
        let expected = if tracked() {
            graphersal::profile::MemorySource::Tracked
        } else {
            graphersal::profile::MemorySource::Estimated
        };
        assert_eq!(memory.source(), expected);
        memory.peak_bytes()
    };
    let one = peak(&graph, 1);
    let twenty = peak(&graph, 20);
    assert!(
        one >= 5000 * 80,
        "the stream of 5000 traversers is held: {one}"
    );
    assert!(twenty <= one + one / 2, "{twenty} vs {one}");
    // Twenty lists of 5000 values (at least 32 bytes each) sum to 3.2 MB; the chain runs under
    // twice what one fold holds.
    let limit = one * 2;
    assert!(20 * 5000 * 32 > limit);
    let mut traversal = graph.traversal().with(LIMIT, limit as i64).v(None);
    for _ in 0..20 {
        traversal = traversal.fold().unfold();
    }
    assert_eq!(traversal.count().to_list().unwrap().len(), 1);
    // Below what one fold holds, the query fails on the per-query limit.
    let err = graph
        .traversal()
        .with(LIMIT, (one / 4) as i64)
        .v(None)
        .fold()
        .unfold()
        .count()
        .to_list()
        .unwrap_err();
    assert!(
        matches!(root(&err), TraverserError::ResourceLimitExceeded { limit, .. } if limit == LIMIT),
        "{err}"
    );
    // A query that adds 20 000 vertices one at a time: its own memory stays below what the
    // graph gained. Not "far below": the unit's undo record (one entry per added vertex) is
    // the run's memory until the commit frees it, and right after its Vec doubles the spare
    // half of it (up to 112 bytes per added vertex) counts against the run; the graph's slots
    // grow by 1/8, so its growth carries no doubling slack to hide that behind.
    let before = graph.memory_usage().unwrap().unwrap().total_bytes();
    let metrics = graph
        .traversal_mut()
        .with(LIMIT, 1i64 << 40)
        .inject(vec![1i64])
        .repeat(__::add_v("y"))
        .times(20_000)
        .count()
        .profile()
        .unwrap();
    let grown = graph
        .memory_usage()
        .unwrap()
        .unwrap()
        .total_bytes()
        .saturating_sub(before);
    let peak = metrics.memory().unwrap().peak_bytes();
    assert!(grown > 1_000_000, "{grown}");
    assert!(
        peak < grown,
        "the graph's growth is not the query's: {peak} vs {grown}"
    );
}

/// A system journal segment the PROCESS ceiling does not let be read whole: a query of the
/// journal fails with `JournalError::MemoryLimit` (never a partial answer); the store still opens
/// (the journal decides nothing) and continues in a new segment without reusing a seq; with
/// the ceiling raised every record is there, in order.
#[test]
#[cfg(feature = "persist")]
fn a_journal_segment_over_the_process_ceiling_refuses_the_query_not_the_store() {
    // The live heap is measured only with the tracking allocator (feature `alloc-tracking`).
    if cfg!(feature = "alloc-tracking") && skip_on_ci("memory") {
        return;
    }
    use graphersal::error::DiagnosticError;
    use graphersal::persist::{MemDir, PersistError, Store, StoreDir, StoreOptions};
    use graphersal::system_journal::{JournalError, JournalQuery};
    let _guard = exclusive();
    let mem = MemDir::named("ceiling-journal");
    let dir: std::sync::Arc<dyn StoreDir> = std::sync::Arc::new(mem.clone());
    let options = || StoreOptions::new().with_checkpoint_after_bytes(0);
    Store::create(&dir, options()).unwrap().close().unwrap();
    let before = Store::journal_dir(&dir, &JournalQuery::new())
        .unwrap()
        .records;
    let last_seq = before.last().unwrap().seq;
    let name = mem
        .file_names()
        .into_iter()
        .find(|name| name.starts_with("journal/"))
        .unwrap();
    // The segment grows by 1 MiB of zeros (a torn tail of a crashed writer, as far as the
    // format is concerned): too large to read under the ceiling below.
    let mut bytes = mem.file(&name).unwrap();
    bytes.resize(bytes.len() + (1 << 20), 0);
    let padded = bytes.len() as u64;
    mem.put_file(&name, bytes);

    let live = exec::memory_room().unwrap().live_bytes();
    exec::set_memory_limit(MemoryLimit::Bytes(live.unwrap_or(0) + (256 << 10))).unwrap();
    let err = Store::journal_dir(&dir, &JournalQuery::new()).unwrap_err();
    let PersistError::Journal(journal) = &err else {
        panic!("expected a journal error, got {err:?}");
    };
    assert!(
        matches!(journal, JournalError::MemoryLimit { .. }),
        "{journal:?}"
    );
    assert!(
        journal.help().contains("memory ceiling"),
        "{}",
        journal.help()
    );
    assert!(err.help().unwrap().contains("memory ceiling"));

    // The store opens; its journal goes on in a new segment.
    let store = Store::open(&dir, options()).unwrap();
    // Its own query of the old records needs the segment: refused the same way.
    assert!(matches!(
        store.journal().unwrap().query(&JournalQuery::new()),
        Err(JournalError::MemoryLimit { .. })
    ));
    store.close().unwrap();
    let segments: Vec<String> = mem
        .file_names()
        .into_iter()
        .filter(|name| name.starts_with("journal/"))
        .collect();
    assert_eq!(segments.len(), 2, "{segments:?}");

    exec::set_memory_limit(MemoryLimit::Auto).unwrap();
    let after = Store::journal_dir(&dir, &JournalQuery::new().limit(10_000))
        .unwrap()
        .records;
    assert_eq!(&after[..before.len()], &before[..]);
    let added = &after[before.len()..];
    assert_eq!(added.first().map(|r| r.kind.as_str()), Some("store.opened"));
    let new_seq = added.first().unwrap().seq;
    // Past every frame the unread segment could have held: no seq reused.
    let first = name
        .trim_start_matches("journal/")
        .trim_end_matches(".jnl")
        .parse::<u64>()
        .unwrap();
    assert!(new_seq > last_seq);
    assert!(new_seq > first + padded / 26, "{new_seq}");
    assert!(after.windows(2).all(|w| w[0].seq < w[1].seq));
}

/// Whether this run is on a CI runner (`CI` set and not empty, "false" or "0", as GitHub Actions
/// sets it). A test whose result depends on how much CPU time or memory the machine gives it
/// (an upper bound on wall-clock time, a speed ratio, measured process memory) returns early
/// there, because a shared runner guarantees neither; such tests run locally, before every
/// release in particular. Prints why it skipped.
fn skip_on_ci(what: &str) -> bool {
    let on_ci = std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "false" && v != "0");
    if on_ci {
        eprintln!("skipped on CI ({what}): depends on the runner's CPU or memory");
    }
    on_ci
}

// ----- overshoot of the process ceiling inside one step (paged-pipeline plan, S0) -----

/// The vertices of the overshoot graph; the user's report used 300k vertices and 1.5M edges
/// (231 MiB over a 300 MiB room for `ORDER BY`); a third of it keeps the debug test short.
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
const OVERSHOOT_VERTICES: usize = 100_000;

/// How far above its ceiling the peak of one query may go, per query: the BASELINE of
/// 2026-12-19 measured on main (single thread, room 80 MiB). Main measured order 97, distinct 97, group 11 (ratchets
/// 120, 120, 15); S1 (the ceiling is compared inside a step, every 1024 units) brought all three
/// to 5, ratchets 10; S4 (`order` and `distinct` take their input in pages and check the growth of
/// what they hold before it happens) brought those two to -6 and -7 (they stop below the ceiling),
/// ratchets 2. Every
/// task of the paged-pipeline plan that bounds a step's memory lowers these numbers; never raise
/// one. `(name, query, most MiB over the ceiling)`.
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
const OVERSHOOT_QUERIES: [(&str, &str, i64); 3] = [
    (
        "order",
        "MATCH (a)-[r]->(b) RETURN a.name AS x, b.name AS y ORDER BY x, y",
        2,
    ),
    (
        "distinct",
        "MATCH (a)-[r]->(b) RETURN DISTINCT a.name AS x, b.name AS y",
        2,
    ),
    (
        "group",
        "MATCH (a)-[r]->(b) RETURN a.name AS x, b.name AS y, count(*) AS n",
        2,
    ),
];

#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
fn overshoot_graph() -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let mut handles = Vec::with_capacity(OVERSHOOT_VERTICES);
    for i in 0..OVERSHOOT_VERTICES {
        let mut p = PropertyMap::new();
        p.insert(
            "name",
            ElementProperty::from(format!("com.example.module{}.Class{i}", i % 97).as_str()),
        );
        let id = format!("v{i}");
        handles.push(
            graph
                .add_vertex(Some(id.as_str().into()), vec!["node".into()], p)
                .unwrap(),
        );
    }
    for i in 0..OVERSHOOT_VERTICES {
        for k in 0..5 {
            let to = handles[(i * 7919 + k * 104_729 + 1) % OVERSHOOT_VERTICES];
            graph
                .add_edge(
                    None,
                    Some("calls".into()),
                    handles[i],
                    to,
                    PropertyMap::new(),
                )
                .unwrap();
        }
    }
    graph
}

/// One thread, the ceiling at the live heap plus a room that is too small for the query: the
/// peak above the ceiling is what a host must leave as `memory.headroom`. The query must fail
/// with `memory.limit`; the overshoot is printed (`--nocapture`) and held to its ratchet.
#[test]
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
fn a_step_overshoots_the_ceiling_by_no_more_than_its_ratchet() {
    use std::sync::atomic::Ordering::Relaxed;
    if skip_on_ci("memory") {
        return;
    }
    const ROOM_MIB: usize = 80;
    let _guard = exclusive();
    let graph = overshoot_graph();
    for (name, query, most) in OVERSHOOT_QUERIES {
        let start = peak::LIVE.load(Relaxed);
        exec::set_memory_limit(MemoryLimit::Bytes((start + (ROOM_MIB << 20)) as u64)).unwrap();
        peak::PEAK.store(start, Relaxed);
        let result = graph
            .traversal()
            .with("evaluationTimeout", 300_000_i64)
            .with("traversal.max_materialized_bytes", i64::MAX)
            .gql(query)
            .to_list();
        let over = (peak::PEAK.load(Relaxed) - start) as i64 / (1 << 20) - ROOM_MIB as i64;
        exec::set_memory_limit(MemoryLimit::Auto).unwrap();
        eprintln!(
            "overshoot {name}: {over} MiB over a {ROOM_MIB} MiB room, {}",
            if result.is_ok() {
                "finished"
            } else {
                "stopped"
            }
        );
        let err = result.err().unwrap_or_else(|| {
            panic!("{name}: the query fits in {ROOM_MIB} MiB, make the graph larger")
        });
        match root(&err) {
            TraverserError::ResourceLimitExceeded { limit, .. } => {
                assert_eq!(limit, "memory.limit", "{name}")
            }
            other => panic!("{name}: expected the memory ceiling, got {other:?}"),
        }
        assert!(
            over <= most,
            "{name}: {over} MiB over the ceiling, ratchet {most}"
        );
    }
}

/// The PEAK of the unlimited queries of [`OVERSHOOT_QUERIES`] (no ceiling, no per-query limit),
/// in MiB above the live heap at the start, with the result held: the barrier's state is
/// inherent (every row of `ORDER BY`, every distinct key), so paging (S4) lowers the peak by the
/// intermediate copies only. Measured on main before S4: order 260, distinct 300, group 407; after:
/// 255, 266, 407 (the ratchets leave 8 MiB of noise). `(name, most MiB)`.
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
const PEAK_RATCHETS: [(&str, i64); 3] = [("order", 263), ("distinct", 274), ("group", 415)];

#[test]
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
fn the_peak_of_the_unlimited_queries_does_not_grow() {
    use std::sync::atomic::Ordering::Relaxed;
    if skip_on_ci("memory") {
        return;
    }
    let _guard = exclusive();
    exec::set_memory_limit(MemoryLimit::Unlimited).unwrap();
    let graph = overshoot_graph();
    for ((name, query, _), (_, most)) in OVERSHOOT_QUERIES.iter().zip(PEAK_RATCHETS) {
        let start = peak::LIVE.load(Relaxed);
        peak::PEAK.store(start, Relaxed);
        let result = graph
            .traversal()
            .with("evaluationTimeout", 300_000_i64)
            .with("traversal.max_materialized_bytes", i64::MAX)
            .gql(query)
            .to_list()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let peak_mib = (peak::PEAK.load(Relaxed) - start) as i64 / (1 << 20);
        let held_mib = (peak::LIVE.load(Relaxed) - start) as i64 / (1 << 20);
        drop(result);
        eprintln!("peak {name}: {peak_mib} MiB above the start, {held_mib} MiB held by the result");
        assert!(
            peak_mib <= most,
            "{name}: peak {peak_mib} MiB, ratchet {most}"
        );
    }
}

/// Paged-pipeline plan, S7: the pages of a paged start shrink with the process's use of its
/// ceiling (halved at 50 %, 70 % and 85 %, `paged::pressured_page`), and the answer is the one of
/// the calm run. The ceiling is set so the live heap sits at the given share of it; the source
/// step's `Call` count of the profile is the number of pages.
#[test]
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
fn pages_shrink_under_process_pressure_and_the_result_is_equal() {
    use std::sync::atomic::Ordering::Relaxed;
    if skip_on_ci("memory") {
        return;
    }
    let _guard = exclusive();
    let graph = overshoot_graph();
    let query = "MATCH (a)-[r]->(b) RETURN a.name = b.name AS same, count(*) AS n ORDER BY same";
    let run = |used_percent: Option<usize>| {
        match used_percent {
            Some(p) => {
                let live = peak::LIVE.load(Relaxed);
                exec::set_memory_limit(MemoryLimit::Bytes((live * 100 / p) as u64)).unwrap();
            }
            None => exec::set_memory_limit(MemoryLimit::Unlimited).unwrap(),
        }
        let source = || {
            graph
                .traversal()
                .with("evaluationTimeout", 300_000_i64)
                .with("traversal.max_materialized_bytes", i64::MAX)
                .gql(query)
        };
        let rows = source()
            .to_list()
            .unwrap_or_else(|e| panic!("{used_percent:?}: {e}"));
        let profile = source().profile().unwrap();
        let pages = profile.metrics()[0].calls();
        exec::set_memory_limit(MemoryLimit::Auto).unwrap();
        (format!("{rows:?}"), pages)
    };
    let (calm_rows, calm_pages) = run(None);
    assert!(
        calm_pages > 1,
        "the scan must be paged, got {calm_pages} pages"
    );
    // A share well inside each rung (the live figure moves a little between the steps).
    let mut previous = calm_pages;
    for (share, divisor) in [(60, 2), (78, 4), (87, 8)] {
        let (rows, pages) = run(Some(share));
        eprintln!("{share} %: {pages} pages (calm {calm_pages}, rung /{divisor})");
        assert_eq!(rows, calm_rows, "{share} %: the result must not change");
        assert!(
            pages > previous,
            "{share} %: {pages} pages, the rung before had {previous}"
        );
        previous = pages;
    }
}

/// Threads of the parallel overshoot test (the user's report used 8).
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
const PARALLEL_THREADS: usize = 8;

/// How far above its ceiling the peak of ALL running queries together may go when
/// [`PARALLEL_THREADS`] threads run the same query against one process ceiling that leaves them
/// 80 MiB (S8, measured on macOS, 100 000 vertices and 500 000 edges): the figures of the book's
/// resource-limits page. Each running query can overshoot independently, so the bound for a host
/// is about the thread count times the single-thread figure, but the pages and the checks before
/// growth keep it small. Measured over five runs (debug build): order 0-1, distinct 1-2, group
/// 6-8 MiB over the ceiling (S9: the capped reserve and the checked growth of the group table: -1 to 1), all 8 queries stopped by it; the ratchets are the largest value plus
/// about 25 % (a whole MiB at least). `(name, most MiB over the ceiling)`.
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
const PARALLEL_RATCHETS: [(&str, i64); 3] = [("order", 16), ("distinct", 16), ("group", 8)];

#[test]
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
fn parallel_queries_overshoot_the_ceiling_by_no_more_than_their_ratchet() {
    use std::sync::atomic::Ordering::Relaxed;
    if skip_on_ci("memory") {
        return;
    }
    const ROOM_MIB: usize = 80;
    let _guard = exclusive();
    let graph = overshoot_graph();
    for ((name, query, _), (_, most)) in OVERSHOOT_QUERIES.iter().zip(PARALLEL_RATCHETS) {
        let start = peak::LIVE.load(Relaxed);
        exec::set_memory_limit(MemoryLimit::Bytes((start + (ROOM_MIB << 20)) as u64)).unwrap();
        peak::PEAK.store(start, Relaxed);
        let barrier = std::sync::Barrier::new(PARALLEL_THREADS);
        let results: Vec<Result<usize, Box<TraverserError>>> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..PARALLEL_THREADS)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        graph
                            .traversal()
                            .with("evaluationTimeout", 300_000_i64)
                            .with("traversal.max_materialized_bytes", i64::MAX)
                            .gql(query)
                            .to_list()
                            .map(|rows| rows.len())
                    })
                })
                .collect();
            runs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let over = (peak::PEAK.load(Relaxed) - start) as i64 / (1 << 20) - ROOM_MIB as i64;
        exec::set_memory_limit(MemoryLimit::Auto).unwrap();
        let failed = results.iter().filter(|r| r.is_err()).count();
        eprintln!(
            "parallel {name}: {over} MiB over a {ROOM_MIB} MiB room, {PARALLEL_THREADS} threads, \
             {failed} stopped"
        );
        for result in &results {
            if let Err(err) = result {
                match root(err) {
                    TraverserError::ResourceLimitExceeded { limit, .. } => {
                        assert_eq!(limit, "memory.limit", "{name}")
                    }
                    other => panic!("{name}: expected the memory ceiling, got {other:?}"),
                }
            }
        }
        assert_eq!(
            failed, PARALLEL_THREADS,
            "{name}: the room fits none of them"
        );
        assert!(
            over <= most,
            "{name}: {over} MiB over the ceiling, ratchet {most}"
        );
    }
}

/// The room of the group-presizing test, MiB: more than the parallel test's, so that the
/// up-front reserve of the group table of every thread passes the memory check (S9).
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
const PRESIZE_ROOM_MIB: usize = 400;

/// Most MiB over the ceiling for [`PRESIZE_ROOM_MIB`] with 8 threads (S9: before the reserve was
/// capped at 8 MiB, each thread reserved its whole estimate after all had passed the check).
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
const PRESIZE_RATCHET: i64 = 16;

/// Eight threads group the same rows in a room that fits each thread's check but not all of
/// their reserves: the peak stays near the ceiling (S9, issue: 249..1021 MiB over at 1000 MiB).
#[test]
#[cfg(all(feature = "alloc-tracking", feature = "gql"))]
fn parallel_group_presizing_does_not_overshoot_a_large_room() {
    use std::sync::atomic::Ordering::Relaxed;
    if skip_on_ci("memory") {
        return;
    }
    let _guard = exclusive();
    let graph = overshoot_graph();
    let query = OVERSHOOT_QUERIES[2].1;
    let start = peak::LIVE.load(Relaxed);
    exec::set_memory_limit(MemoryLimit::Bytes(
        (start + (PRESIZE_ROOM_MIB << 20)) as u64,
    ))
    .unwrap();
    peak::PEAK.store(start, Relaxed);
    let barrier = std::sync::Barrier::new(PARALLEL_THREADS);
    let results: Vec<Result<usize, Box<TraverserError>>> = std::thread::scope(|s| {
        let runs: Vec<_> = (0..PARALLEL_THREADS)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    graph
                        .traversal()
                        .with("evaluationTimeout", 300_000_i64)
                        .with("traversal.max_materialized_bytes", i64::MAX)
                        .gql(query)
                        .to_list()
                        .map(|rows| rows.len())
                })
            })
            .collect();
        runs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let over = (peak::PEAK.load(Relaxed) - start) as i64 / (1 << 20) - PRESIZE_ROOM_MIB as i64;
    exec::set_memory_limit(MemoryLimit::Auto).unwrap();
    let failed = results.iter().filter(|r| r.is_err()).count();
    eprintln!("presize group: {over} MiB over a {PRESIZE_ROOM_MIB} MiB room, {failed} stopped");
    assert!(
        over <= PRESIZE_RATCHET,
        "{over} MiB over the ceiling, ratchet {PRESIZE_RATCHET}"
    );
}
