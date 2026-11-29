//! The cost side of the paged start (issue #37, stage E1b): a scan is read from the storage
//! exactly once, whichever way it runs. A plain scan followed directly by `count()` (its folded
//! `has()`s checked while scanning) is counted while it scans, with no page and no traverser, so
//! it runs under a `traversal.max_materialized_bytes` smaller than one page; a scan the storage
//! knows to fit one page runs as before without being paged; a scan whose size the storage does
//! not know reuses its first page when that page ends the scan. The profile tells each shape
//! as it ran. The reads are counted by a storage that forwards to a `TraversalGraph`.

use std::sync::atomic::{AtomicUsize, Ordering};

use graphersal::prelude::*;
use graphersal::storage::{
    CompactString, EdgeHandle, GraphError, GraphStatistics, GraphStorage, PropertyMap, VertexHandle,
};

const LIMIT: &str = "traversal.max_materialized_bytes";

/// `vertices` vertices labelled `Person` (`k` = i % 10) and `edges` edges labelled `KNOWS`
/// (`w` = j % 100) from vertex `j % vertices` to vertex `(j * 7 + 1) % vertices`.
fn graph(vertices: usize, edges: usize) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<_> = (0..vertices)
        .map(|i| {
            let props = PropertyMap::from([("k", ElementProperty::from((i % 10) as i64))]);
            graph
                .insert_vertex(None, vec!["Person".into()], props)
                .expect("vertex")
        })
        .collect();
    for j in 0..edges {
        let props = PropertyMap::from([("w", ElementProperty::from((j % 100) as i64))]);
        graph
            .insert_edge(
                None,
                Some("KNOWS".into()),
                handles[j % vertices],
                handles[(j * 7 + 1) % vertices],
                props,
            )
            .expect("edge");
    }
    graph
}

/// How often a storage was asked for a scan, by kind of read.
#[derive(Default)]
struct Reads {
    /// `vertices()`, `edges()`, `vertices_by_label()`, `edges_by_label()`.
    whole: AtomicUsize,
    /// `vertex_scan_page()`, `edge_scan_page()`.
    pages: AtomicUsize,
}

impl Reads {
    fn whole(&self) -> usize {
        self.whole.load(Ordering::Relaxed)
    }
    fn pages(&self) -> usize {
        self.pages.load(Ordering::Relaxed)
    }
}

/// A storage that forwards to a `TraversalGraph` and counts its scans. Without `statistics` it
/// keeps the trait default (`None`): the engine cannot know a label's size before reading it.
struct Counting {
    graph: TraversalGraph,
    statistics: bool,
    reads: Reads,
}

impl Counting {
    fn new(graph: TraversalGraph, statistics: bool) -> Self {
        Self {
            graph,
            statistics,
            reads: Reads::default(),
        }
    }
}

impl GraphStorage for Counting {
    type VertexId = VertexHandle;
    type EdgeId = EdgeHandle;

    fn vertex_count(&self) -> Result<usize, GraphError> {
        GraphStorage::vertex_count(&self.graph)
    }
    fn edge_count(&self) -> Result<usize, GraphError> {
        GraphStorage::edge_count(&self.graph)
    }
    fn vertices(&self) -> Result<impl Iterator<Item = VertexHandle> + '_, GraphError> {
        self.reads.whole.fetch_add(1, Ordering::Relaxed);
        GraphStorage::vertices(&self.graph)
    }
    fn edges(&self) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        self.reads.whole.fetch_add(1, Ordering::Relaxed);
        GraphStorage::edges(&self.graph)
    }
    fn vertices_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = VertexHandle> + 'a>, GraphError> {
        self.reads.whole.fetch_add(1, Ordering::Relaxed);
        GraphStorage::vertices_by_label(&self.graph, label)
    }
    fn edges_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = EdgeHandle> + 'a>, GraphError> {
        self.reads.whole.fetch_add(1, Ordering::Relaxed);
        GraphStorage::edges_by_label(&self.graph, label)
    }
    fn vertex_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<VertexHandle>,
    ) -> Result<Option<usize>, GraphError> {
        self.reads.pages.fetch_add(1, Ordering::Relaxed);
        GraphStorage::vertex_scan_page(&self.graph, label, cursor, max, out)
    }
    fn edge_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<EdgeHandle>,
    ) -> Result<Option<usize>, GraphError> {
        self.reads.pages.fetch_add(1, Ordering::Relaxed);
        GraphStorage::edge_scan_page(&self.graph, label, cursor, max, out)
    }
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        if self.statistics {
            GraphStorage::statistics(&self.graph)
        } else {
            Ok(None)
        }
    }
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<VertexHandle>, GraphError> {
        GraphStorage::get_vertex_by_id(&self.graph, id)
    }
    fn get_edge_by_id(&self, id: &str) -> Result<Option<EdgeHandle>, GraphError> {
        GraphStorage::get_edge_by_id(&self.graph, id)
    }
    fn out_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::out_edges(&self.graph, node)
    }
    fn in_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::in_edges(&self.graph, node)
    }
    fn vertex_id(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::vertex_id(&self.graph, node)
    }
    fn edge_id(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::edge_id(&self.graph, edge)
    }
    fn vertex_label(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::vertex_label(&self.graph, node)
    }
    fn edge_label(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        GraphStorage::edge_label(&self.graph, edge)
    }
    fn vertex_labels(&self, node: VertexHandle) -> Result<&[CompactString], GraphError> {
        GraphStorage::vertex_labels(&self.graph, node)
    }
    fn vertex_properties(&self, node: VertexHandle) -> Result<Option<&PropertyMap>, GraphError> {
        GraphStorage::vertex_properties(&self.graph, node)
    }
    fn edge_properties(&self, edge: EdgeHandle) -> Result<Option<&PropertyMap>, GraphError> {
        GraphStorage::edge_properties(&self.graph, edge)
    }
    fn edge_endpoints(
        &self,
        edge: EdgeHandle,
    ) -> Result<Option<(VertexHandle, VertexHandle)>, GraphError> {
        GraphStorage::edge_endpoints(&self.graph, edge)
    }
    fn insert_vertex(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<VertexHandle, GraphError> {
        GraphStorage::insert_vertex(&mut self.graph, id, labels, properties)
    }
    fn add_vertex_label(
        &mut self,
        node: VertexHandle,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        GraphStorage::add_vertex_label(&mut self.graph, node, label)
    }
    fn remove_vertex_label(&mut self, node: VertexHandle, label: &str) -> Result<bool, GraphError> {
        GraphStorage::remove_vertex_label(&mut self.graph, node, label)
    }
    fn insert_edge(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: VertexHandle,
        to: VertexHandle,
        properties: PropertyMap,
    ) -> Result<EdgeHandle, GraphError> {
        GraphStorage::insert_edge(&mut self.graph, id, label, from, to, properties)
    }
    fn set_vertex_property(
        &mut self,
        node: VertexHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        GraphStorage::set_vertex_property(&mut self.graph, node, key, value)
    }
    fn set_edge_property(
        &mut self,
        edge: EdgeHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        GraphStorage::set_edge_property(&mut self.graph, edge, key, value)
    }
    fn drop_vertex(&mut self, node: VertexHandle) -> Result<(), GraphError> {
        GraphStorage::drop_vertex(&mut self.graph, node)
    }
    fn drop_vertex_property(&mut self, prop: &str, node: VertexHandle) -> Result<(), GraphError> {
        GraphStorage::drop_vertex_property(&mut self.graph, prop, node)
    }
    fn drop_edge(&mut self, edge: EdgeHandle) -> Result<(), GraphError> {
        GraphStorage::drop_edge(&mut self.graph, edge)
    }
    fn drop_edge_property(&mut self, prop: &str, edge: EdgeHandle) -> Result<(), GraphError> {
        GraphStorage::drop_edge_property(&mut self.graph, prop, edge)
    }
}

/// The number of a Gremlin count.
fn number(value: Option<ElementProperty>) -> u64 {
    match value {
        Some(ElementProperty::Number(n)) => n
            .as_i64()
            .and_then(|n| u64::try_from(n).ok())
            .expect("a count"),
        other => panic!("not a count: {other:?}"),
    }
}

/// `(calls, count in, traverser count)` of every step of a profile.
fn shape(profile: &graphersal::profile::TraversalMetrics) -> Vec<(u64, u64, u64)> {
    profile
        .metrics()
        .iter()
        .map(|m| (m.calls(), m.count_in(), m.counts().traverser_count()))
        .collect()
}

/// A filtered count with the `count()` right after the source (the folded `has()`) is counted
/// while scanning: one whole scan, no page, under a limit far below one page (256 traversers of
/// 80 bytes), for vertices and edges, with and without a label, with and without statistics.
#[test]
fn a_folded_filter_count_is_counted_while_scanning() {
    for statistics in [true, false] {
        let storage = Counting::new(graph(5_000, 20_000), statistics);
        let g = || GraphTraversalSource::new(&storage).with(LIMIT, 4_096);
        let counts = [
            number(g().v(None).has("k", 3).count().next().expect("count")),
            number(
                g().v(None)
                    .has_label("Person")
                    .has("k", 3)
                    .count()
                    .next()
                    .expect("count"),
            ),
            number(g().e(None).has("w", 7).count().next().expect("count")),
            number(
                g().e(None)
                    .has_label("KNOWS")
                    .has("w", 7)
                    .count()
                    .next()
                    .expect("count"),
            ),
        ];
        assert_eq!(counts, [500, 500, 200, 200], "statistics: {statistics}");
        assert_eq!(storage.reads.whole(), 4, "statistics: {statistics}");
        assert_eq!(storage.reads.pages(), 0, "statistics: {statistics}");
    }
}

/// The streaming count holds no traverser of the scan: its peak is the same for 2 000 and
/// 200 000 edges, and below one page of traversers.
#[test]
fn the_streaming_count_holds_the_same_peak_at_every_size() {
    let peak = |graph: &TraversalGraph| {
        graph
            .traversal()
            .with(LIMIT, 4_096)
            .e(None)
            .has_label("KNOWS")
            .has("w", 95)
            .count()
            .profile_with(ProfileType::Memory)
            .expect("profile")
            .memory()
            .expect("query memory")
            .peak_bytes()
    };
    let small = peak(&graph(1_000, 2_000));
    let large = peak(&graph(20_000, 200_000));
    assert_eq!(small, large);
    assert!(large < 256 * 80, "{large}");
}

/// The streaming count's numbers equal the ones of the unpaged forms (the elements listed,
/// a timeout set, full paths), and the `count()` it resumes at hands on to the steps after it.
#[test]
fn the_streaming_count_equals_the_listed_elements() {
    let graph = graph(3_000, 9_000);
    let g = || graph.traversal();
    let listed = g().v(None).has("k", 4).to_list().expect("list").len() as u64;
    assert_eq!(listed, 300);
    assert_eq!(
        number(g().v(None).has("k", 4).count().next().expect("count")),
        listed
    );
    assert_eq!(
        number(
            g().with("path.analysis", false)
                .v(None)
                .has("k", 4)
                .count()
                .next()
                .expect("count")
        ),
        listed
    );
    assert_eq!(
        number(
            g().with("evaluationTimeout", 60_000)
                .e(None)
                .has("w", 4)
                .count()
                .next()
                .expect("count")
        ),
        90
    );
    // Without the optimizer's count pushdown a bare scan counts while scanning too.
    assert_eq!(
        number(
            g().with("optimizer.disabled", vec!["count_pushdown"])
                .v(None)
                .count()
                .next()
                .expect("count")
        ),
        3_000
    );
    let is = g()
        .v(None)
        .has("k", 4)
        .count()
        .is(300)
        .to_list()
        .expect("is");
    assert_eq!(is.len(), 1);
}

/// The profile of the streaming count: the source once with the matches as its output, the
/// `count()` once with them as its input (what the source handing its traversers to the
/// `count()` recorded before), whatever the limit.
#[test]
fn the_profile_of_the_streaming_count() {
    let graph = graph(5_000, 20_000);
    for limit in [4_096i64, 1 << 30] {
        let profile = graph
            .traversal()
            .with(LIMIT, limit)
            .e(None)
            .has_label("KNOWS")
            .has("w", 7)
            .count()
            .profile()
            .expect("profile");
        let names: Vec<&str> = profile.metrics().iter().map(|m| m.name()).collect();
        assert_eq!(names.len(), 2, "{profile}");
        assert!(names[0].starts_with("e(labels: [\"KNOWS\"]"), "{profile}");
        assert_eq!(names[1], "count()", "{profile}");
        assert_eq!(shape(&profile), [(1, 0, 200), (1, 200, 1)], "{profile}");
    }
}

/// A scan the storage knows to fit one page (its element or label count) runs as before: one
/// whole scan, no page read, every step called once.
#[test]
fn a_scan_known_to_fit_one_page_is_read_once_unpaged() {
    let storage = Counting::new(graph(1_000, 3_000), true);
    let g = || GraphTraversalSource::new(&storage);
    let profile = g()
        .v(None)
        .has_label("Person")
        .values("k")
        .count()
        .profile()
        .expect("profile");
    assert_eq!(
        shape(&profile),
        [(1, 0, 1_000), (1, 1_000, 1_000), (1, 1_000, 1)],
        "{profile}"
    );
    assert_eq!(
        number(g().e(None).values("w").count().next().expect("count")),
        3_000
    );
    assert_eq!(storage.reads.whole(), 2);
    assert_eq!(storage.reads.pages(), 0);
}

/// A scan whose size the storage does not know (no statistics, a label) reads its first page;
/// when that page ends the scan it is not read again but runs as the one page: one page read,
/// no whole scan, the same profile and count as the unpaged run.
#[test]
fn a_first_page_that_ends_the_scan_is_not_read_again() {
    let storage = Counting::new(graph(1_000, 3_000), false);
    let g = || GraphTraversalSource::new(&storage);
    let profile = g()
        .v(None)
        .has_label("Person")
        .values("k")
        .count()
        .profile()
        .expect("profile");
    assert_eq!(
        shape(&profile),
        [(1, 0, 1_000), (1, 1_000, 1_000), (1, 1_000, 1)],
        "{profile}"
    );
    assert_eq!(storage.reads.pages(), 1);
    assert_eq!(storage.reads.whole(), 0);
    assert_eq!(
        number(
            g().e(None)
                .has_label("KNOWS")
                .values("w")
                .count()
                .next()
                .expect("count")
        ),
        3_000
    );
    assert_eq!(storage.reads.pages(), 2);
    assert_eq!(storage.reads.whole(), 0);
}

/// A scan of several pages reads every page once and never the whole scan, with or without
/// statistics; its page buffers are reused, its numbers unchanged.
#[test]
fn a_paged_scan_reads_each_page_once() {
    for statistics in [true, false] {
        let storage = Counting::new(graph(2_000, 0), statistics);
        let counted = number(
            GraphTraversalSource::new(&storage)
                .with(LIMIT, 1_000_000)
                .v(None)
                .has_label("Person")
                .values("k")
                .count()
                .next()
                .expect("count"),
        );
        assert_eq!(counted, 2_000);
        // Pages of 256 under 1 MB.
        assert_eq!(storage.reads.pages(), 2_000usize.div_ceil(256));
        assert_eq!(storage.reads.whole(), 0);
    }
}

/// The streaming count reads each element's own key list: vertices whose maps hold the key at
/// different positions, or not at all, alternate, and the count equals the listed elements, for
/// a single and a double condition and a paged form.
#[test]
fn the_streaming_count_reads_every_key_list() {
    let mut graph = TraversalGraph::new();
    for i in 0..3_000i64 {
        let props = match i % 4 {
            0 => PropertyMap::from([("k", ElementProperty::from(i % 3)), ("a", 1.into())]),
            1 => PropertyMap::from([("a", ElementProperty::from(1)), ("k", (i % 3).into())]),
            2 => PropertyMap::from([("b", ElementProperty::from(i % 3))]),
            _ => PropertyMap::from([
                ("z", ElementProperty::from(0)),
                ("y", 0.into()),
                ("k", (i % 3).into()),
            ]),
        };
        graph
            .insert_vertex(None, vec!["V".into()], props)
            .expect("vertex");
    }
    let g = || graph.traversal();
    for value in 0..3i64 {
        let listed = g().v(None).has("k", value).to_list().expect("list").len() as u64;
        assert!(listed > 0);
        assert_eq!(
            number(g().v(None).has("k", value).count().next().expect("count")),
            listed
        );
        let both = g()
            .v(None)
            .has("k", value)
            .has("a", 1)
            .to_list()
            .expect("list")
            .len() as u64;
        assert_eq!(
            number(
                g().v(None)
                    .has("k", value)
                    .has("a", 1)
                    .count()
                    .next()
                    .expect("count")
            ),
            both
        );
        // Paged (pages of 256 under 1 MB): the filters checked per page.
        assert_eq!(
            number(
                g().with(LIMIT, 1_000_000)
                    .v(None)
                    .has("k", value)
                    .values("k")
                    .count()
                    .next()
                    .expect("count")
            ),
            listed
        );
    }
}
