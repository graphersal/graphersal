//! The shortest-path search core: every shortest path from one start vertex to the target
//! vertices, over a direction or an edge traversal, by hops or by edge weights.
//!
//! The `shortest_path()` step (`step/flatmap_steps/step_shortest_path.rs`) calls
//! [`shortest_paths`] once per start vertex; the GQL path searches (`ANY SHORTEST`,
//! `ALL SHORTEST`, a later stage) are meant to lower onto the same function. It knows nothing
//! about traversers: it reports each path to a sink as its vertices, its edges and its distance.
//!
//! # Algorithms
//!
//! - **Bidirectional BFS** ([`Algorithm::Bidirectional`]): unweighted, edges given as a
//!   direction (a native expansion that can be walked backwards), and a known target set of at
//!   most [`BIDIRECTIONAL_MAX_TARGETS`] vertices: one search per target, expanding a whole level of
//!   the smaller frontier at a time from the start or from the target, until the two trees meet.
//!   All shortest paths go through the vertices where they met (one level of one side), so the
//!   paths are the products of the start-side prefixes and the target-side suffixes there.
//! - **BFS** ([`Algorithm::Bfs`]): unweighted otherwise, level by level from the start; a known
//!   target set stops it after the level that found its last target, a target filter is tested
//!   on each newly reached vertex (no early stop: the reachable part or `max_distance` bounds it).
//! - **Dijkstra** ([`Algorithm::Dijkstra`]): weighted (an edge property or an edge traversal);
//!   a known target set stops it once every target is settled and no vertex at the same distance
//!   is left (ties).
//!
//! Every search keeps all predecessors at the shortest distance (ties), then enumerates the
//! paths through them; an enumeration never visits a vertex twice on one path, so zero-weight
//! cycles end. The trivial path (the start alone, distance 0) is a result when the start is a
//! target.
//!
//! # Limits
//!
//! Each expanded vertex ticks the deadline and the cancellation token
//! ([`TraverserContext::tick`]); the visited trees, the frontier and the paths reported so far
//! are checked against the run's memory budget ([`TraverserContext::check_memory`]) every
//! [`CHECK_EVERY`] vertices and paths, so a search that outgrows it fails with the usual
//! `ResourceLimitExceeded`, not an allocation failure.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use fnv::{FnvHashMap, FnvHashSet};

use crate::graph::GraphStorage;
use crate::*;

/// The most target vertices a known target set may have for the bidirectional search (one
/// search per target); a larger set is searched by one BFS from the start.
pub(crate) const BIDIRECTIONAL_MAX_TARGETS: usize = 16;

/// How many newly visited vertices (or reported paths) pass between two memory checks.
const CHECK_EVERY: usize = 1024;

/// "No link": the end of a predecessor list.
const NONE: u32 = u32::MAX;

/// What the search walks from a vertex.
pub(crate) enum EdgeSpec<'a, 'g, S: GraphStorage + 'g> {
    /// The incident edges in `direction`, only those with one of `labels` when given; walked
    /// backwards by the bidirectional search.
    Native {
        /// The side of the vertex the edges leave from (`Out`: outgoing edges).
        direction: Direction,
        /// The edge labels to follow; `None` follows every edge.
        labels: Option<&'a [String]>,
    },
    /// An edge traversal run on each vertex (`__.out_e("uses").has("weight", gt(1))`): every edge
    /// it yields is walked to its other end.
    Traversal {
        /// The edge traversal.
        traversal: &'a AnonymousTraversal<'g, S>,
        /// Whether the traversal reads the path of the vertex it runs on (it then gets the
        /// one-element path `[vertex]`).
        needs_path: bool,
    },
}

/// How long an edge is.
pub(crate) enum WeightSpec<'a, 'g, S: GraphStorage + 'g> {
    /// Every edge counts 1 (unweighted: BFS).
    Hops,
    /// The number in this edge property (Dijkstra).
    Key(&'a str),
    /// The first result of this traversal run on the edge (Dijkstra).
    Traversal {
        /// The distance traversal.
        traversal: &'a AnonymousTraversal<'g, S>,
        /// Whether it reads the path of the edge it runs on.
        needs_path: bool,
    },
}

/// A known set of target vertices, in a stable order.
pub(crate) struct TargetSet<S: GraphStorage> {
    order: Vec<S::VertexId>,
    members: FnvHashSet<S::VertexId>,
}

impl<S: GraphStorage> TargetSet<S> {
    /// The set of `vertices`, duplicates dropped, first occurrence first.
    pub(crate) fn new(vertices: impl IntoIterator<Item = S::VertexId>) -> Self {
        let mut order = Vec::new();
        let mut members = FnvHashSet::default();
        for vertex in vertices {
            if members.insert(vertex) {
                order.push(vertex);
            }
        }
        Self { order, members }
    }

    /// The number of targets.
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    /// Whether `vertex` is a target.
    pub(crate) fn contains(&self, vertex: &S::VertexId) -> bool {
        self.members.contains(vertex)
    }

    /// The estimated bytes the set holds.
    pub(crate) fn bytes(&self) -> u64 {
        (self.order.len() as u64).saturating_mul(3 * std::mem::size_of::<S::VertexId>() as u64 + 8)
    }
}

/// Which vertices end a path.
pub(crate) enum TargetSpec<'a, 'g, S: GraphStorage + 'g> {
    /// Every vertex reached (the start included).
    All,
    /// The vertices of a known set.
    Set(&'a TargetSet<S>),
    /// The vertices for which this traversal yields a result.
    Filter {
        /// The target traversal.
        traversal: &'a AnonymousTraversal<'g, S>,
        /// Whether it reads the path of the vertex it runs on.
        needs_path: bool,
    },
}

/// How many of the shortest paths to one target are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selection {
    /// Every shortest path (ties included): TinkerPop's `shortestPath()`, GQL `ALL SHORTEST`.
    All,
    /// At most this many of them, in enumeration order (`Limit(1)` is GQL `ANY SHORTEST`).
    /// Built by no caller yet: the GQL path searches (a later stage) are its users.
    #[allow(dead_code)]
    Limit(u64),
}

/// One search: from a start vertex (an argument of [`shortest_paths`]) to the targets.
pub(crate) struct SearchSpec<'a, 'g, S: GraphStorage + 'g> {
    /// What is walked from a vertex.
    pub(crate) edges: EdgeSpec<'a, 'g, S>,
    /// How long an edge is.
    pub(crate) weight: WeightSpec<'a, 'g, S>,
    /// Which vertices end a path.
    pub(crate) targets: TargetSpec<'a, 'g, S>,
    /// The largest distance a reported path may have (inclusive); `None`: no bound.
    pub(crate) max_distance: Option<f64>,
    /// How many shortest paths per target are reported.
    pub(crate) selection: Selection,
}

/// The algorithm a search ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Algorithm {
    /// Level-by-level search from the start.
    Bfs,
    /// Level-by-level search from both ends, one search per target.
    Bidirectional,
    /// Weighted search (Dijkstra) from the start.
    Dijkstra,
}

impl Algorithm {
    /// The name the profile shows.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Algorithm::Bfs => "bfs",
            Algorithm::Bidirectional => "bidirectional bfs",
            Algorithm::Dijkstra => "dijkstra",
        }
    }
}

/// What one search did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SearchStats {
    /// The algorithm it ran.
    pub(crate) algorithm: Algorithm,
    /// The vertices it visited (both trees of a bidirectional search, every target's search).
    pub(crate) visited: usize,
    /// The paths it reported.
    pub(crate) paths: usize,
}

/// The sink of [`shortest_paths`]: one call per path with its vertices (start first), the edges
/// between them (`vertices.len() - 1` of them) and its distance.
pub(crate) type PathSink<'s, S> = dyn FnMut(
        &[<S as GraphStorage>::VertexId],
        &[<S as GraphStorage>::EdgeId],
        f64,
    ) -> TraverserResult<()>
    + 's;

/// The algorithm [`shortest_paths`] runs for `spec`.
pub(crate) fn algorithm_for<S: GraphStorage>(spec: &SearchSpec<'_, '_, S>) -> Algorithm {
    match (&spec.weight, &spec.edges, &spec.targets) {
        (WeightSpec::Key(_) | WeightSpec::Traversal { .. }, _, _) => Algorithm::Dijkstra,
        (WeightSpec::Hops, EdgeSpec::Native { .. }, TargetSpec::Set(set))
            if set.len() <= BIDIRECTIONAL_MAX_TARGETS =>
        {
            Algorithm::Bidirectional
        }
        (WeightSpec::Hops, _, _) => Algorithm::Bfs,
    }
}

/// Every shortest path from `start` to each target of `spec`, reported to `sink` target by
/// target (in the order the search reaches them; for a known set of at most
/// [`BIDIRECTIONAL_MAX_TARGETS`] targets, in the set's order). A path longer than
/// `spec.max_distance` is never reported; a target not reached reports nothing.
///
/// Fails with the error of a child traversal, a weight that is not a number of at least 0
/// ([`ValueError::ShortestPathDistance`](crate::error::ValueError::ShortestPathDistance)), an
/// edge traversal yielding something else than an edge, the deadline, the cancellation token or
/// the memory budget.
pub(crate) fn shortest_paths<'g, S: GraphStorage + 'g>(
    context: &mut TraverserContext<'_, S>,
    spec: &SearchSpec<'_, 'g, S>,
    start: S::VertexId,
    sink: &mut PathSink<'_, S>,
) -> TraverserResult<SearchStats> {
    let mut search = Search {
        spec,
        scratch: Vec::new(),
        reported: 0,
        reported_bytes: 0,
    };
    let algorithm = algorithm_for(spec);
    let visited = match algorithm {
        Algorithm::Bidirectional => {
            let TargetSpec::Set(set) = &spec.targets else {
                return Ok(SearchStats {
                    algorithm,
                    visited: 0,
                    paths: 0,
                });
            };
            let mut visited = 0;
            for &target in &set.order {
                visited += search.bidirectional(context, start, target, sink)?;
            }
            visited
        }
        Algorithm::Bfs => search.bfs(context, start, sink)?,
        Algorithm::Dijkstra => search.dijkstra(context, start, sink)?,
    };
    Ok(SearchStats {
        algorithm,
        visited,
        paths: search.reported,
    })
}

/// One link of a predecessor list: the vertex a shortest path comes from and the edge it takes.
struct Link<S: GraphStorage> {
    from: u32,
    edge: S::EdgeId,
    next: u32,
}

/// A search tree: the visited vertices (dense indices, the root is 0), their distances and
/// their predecessor lists (every predecessor at the shortest distance).
struct Tree<S: GraphStorage, D> {
    index: FnvHashMap<S::VertexId, u32>,
    nodes: Vec<S::VertexId>,
    dist: Vec<D>,
    head: Vec<u32>,
    links: Vec<Link<S>>,
}

impl<S: GraphStorage, D: Copy> Tree<S, D> {
    fn new(root: S::VertexId, zero: D) -> Self {
        let mut tree = Self {
            index: FnvHashMap::default(),
            nodes: Vec::new(),
            dist: Vec::new(),
            head: Vec::new(),
            links: Vec::new(),
        };
        tree.insert(root, zero);
        tree
    }

    fn get(&self, vertex: &S::VertexId) -> Option<u32> {
        self.index.get(vertex).copied()
    }

    fn insert(&mut self, vertex: S::VertexId, dist: D) -> u32 {
        let index = self.nodes.len() as u32;
        self.index.insert(vertex, index);
        self.nodes.push(vertex);
        self.dist.push(dist);
        self.head.push(NONE);
        index
    }

    fn link(&mut self, to: u32, from: u32, edge: S::EdgeId) {
        let next = self.head[to as usize];
        self.head[to as usize] = self.links.len() as u32;
        self.links.push(Link { from, edge, next });
    }

    fn len(&self) -> usize {
        self.nodes.len()
    }

    /// The estimated bytes the tree holds (map entry, node, distance, list head; links).
    fn bytes(&self) -> u64 {
        let node = 2 * std::mem::size_of::<S::VertexId>()
            + std::mem::size_of::<D>()
            + 2 * std::mem::size_of::<u32>()
            + 8;
        (self.nodes.len() as u64)
            .saturating_mul(node as u64)
            .saturating_add(
                (self.links.len() as u64).saturating_mul(std::mem::size_of::<Link<S>>() as u64),
            )
    }

    /// Calls `visit` with every path from `from` to the root through the predecessor lists, as
    /// the vertex indices from `from` to the root and the edges between them, at most `limit`
    /// paths; never a path through a vertex twice. Returns how many it visited.
    fn walk_to_root(
        &self,
        from: u32,
        limit: u64,
        on_path: &mut Vec<bool>,
        visit: &mut dyn FnMut(&[(u32, Option<S::EdgeId>)]) -> TraverserResult<()>,
    ) -> TraverserResult<u64> {
        if on_path.len() < self.nodes.len() {
            on_path.resize(self.nodes.len(), false);
        }
        // Each frame: a vertex, the edge from it to the frame before, the next link to try.
        let mut frames: Vec<(u32, Option<S::EdgeId>, u32)> =
            vec![(from, None, self.head[from as usize])];
        let mut chain: Vec<(u32, Option<S::EdgeId>)> = Vec::new();
        on_path[from as usize] = true;
        let mut found = 0u64;
        while let Some(&mut (node, _, ref mut cursor)) = frames.last_mut() {
            if node == 0 {
                chain.clear();
                chain.extend(frames.iter().map(|&(node, edge, _)| (node, edge)));
                visit(&chain)?;
                found += 1;
                on_path[node as usize] = false;
                frames.pop();
                if found >= limit {
                    break;
                }
                continue;
            }
            if *cursor == NONE {
                on_path[node as usize] = false;
                frames.pop();
                continue;
            }
            let link = &self.links[*cursor as usize];
            let (from_node, edge, next) = (link.from, link.edge, link.next);
            *cursor = next;
            if on_path[from_node as usize] {
                continue;
            }
            on_path[from_node as usize] = true;
            frames.push((from_node, Some(edge), self.head[from_node as usize]));
        }
        for &(node, _, _) in &frames {
            on_path[node as usize] = false;
        }
        Ok(found)
    }
}

/// The state shared by the algorithms of one [`shortest_paths`] call.
struct Search<'s, 'a, 'g, S: GraphStorage + 'g> {
    spec: &'s SearchSpec<'a, 'g, S>,
    /// The `(edge, other end)` pairs of the vertex being expanded, reused for every vertex.
    scratch: Vec<(S::EdgeId, S::VertexId)>,
    reported: usize,
    reported_bytes: u64,
}

/// A total order on distances for the Dijkstra heap (smallest first).
#[derive(Clone, Copy, PartialEq)]
struct Queued(f64, u32);

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .0
            .total_cmp(&self.0)
            .then_with(|| other.1.cmp(&self.1))
    }
}

/// The direction walked backwards.
fn reversed(direction: Direction) -> Direction {
    match direction {
        Direction::Out => Direction::In,
        Direction::In => Direction::Out,
        Direction::Both => Direction::Both,
    }
}

/// A fresh traverser on `value` for a child traversal of the search (the one-element path
/// `[value]` when the child reads paths). Generated: it starts with the initial sack.
fn child_start<S: GraphStorage>(
    context: &mut TraverserContext<'_, S>,
    value: TraverserValue<S>,
    needs_path: bool,
) -> TraverserResult<Traverser<S>> {
    let mut start = Traverser::start(context, value);
    if needs_path {
        start.path = context
            .paths
            .push(crate::value::PathRef::NONE, start.value.clone(), None)?;
    }
    Ok(start)
}

/// A distance as the number it must be: finite and at least 0.
fn distance_of<S: GraphStorage>(value: Option<&ElementProperty>) -> TraverserResult<f64> {
    let number = match value {
        Some(ElementProperty::Number(number)) => number
            .as_i64()
            .map(|n| n as f64)
            .or_else(|| number.as_f64()),
        _ => None,
    };
    match number {
        Some(n) if n.is_finite() && n >= 0.0 => Ok(n),
        _ => {
            let actual = match value {
                None => "no value".to_string(),
                Some(ElementProperty::Number(_)) => match number {
                    Some(n) => format!("{n}"),
                    None => "a number".to_string(),
                },
                Some(other) => TraverserValue::<S>::from(other).kind_name(),
            };
            Err(Box::new(TraverserError::Value(
                crate::error::ValueError::ShortestPathDistance { actual },
            )))
        }
    }
}

impl<'s, 'a, 'g, S: GraphStorage + 'g> Search<'s, 'a, 'g, S> {
    /// Fills `scratch` with the `(edge, other end)` pairs walked from `vertex` (`backwards`: the
    /// edges a native expansion reaches `vertex` by).
    fn expand(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        vertex: S::VertexId,
        backwards: bool,
    ) -> TraverserResult<()> {
        self.scratch.clear();
        context.tick()?;
        match &self.spec.edges {
            EdgeSpec::Native { direction, labels } => {
                let direction = if backwards {
                    reversed(*direction)
                } else {
                    *direction
                };
                let storage = &*context.storage;
                let label_ok = |edge: S::EdgeId| -> TraverserResult<bool> {
                    Ok(match labels {
                        None => true,
                        Some(labels) => storage
                            .edge_label(edge)?
                            .is_some_and(|label| labels.iter().any(|l| l == label)),
                    })
                };
                if matches!(direction, Direction::Out | Direction::Both) {
                    for edge in storage.out_edges(vertex)? {
                        if label_ok(edge)?
                            && let Some((_, to)) = storage.edge_endpoints(edge)?
                        {
                            self.scratch.push((edge, to));
                        }
                    }
                }
                if matches!(direction, Direction::In | Direction::Both) {
                    for edge in storage.in_edges(vertex)? {
                        if label_ok(edge)?
                            && let Some((from, _)) = storage.edge_endpoints(edge)?
                        {
                            self.scratch.push((edge, from));
                        }
                    }
                }
            }
            EdgeSpec::Traversal {
                traversal,
                needs_path,
            } => {
                let start = child_start(context, TraverserValue::Vertex(vertex), *needs_path)?;
                for item in traversal.apply_to(context, &start)? {
                    let TraverserValue::Edge(edge) = item.value else {
                        return Err(Box::new(TraverserError::cast_exception_str(
                            &["edge"],
                            item.value.kind_name(),
                        )));
                    };
                    if let Some((from, to)) = context.storage.edge_endpoints(edge)? {
                        let other = if from == vertex { to } else { from };
                        self.scratch.push((edge, other));
                    }
                }
            }
        }
        context.tick_n(self.scratch.len())
    }

    /// The weight of `edge` (1 when unweighted).
    fn weight(
        &self,
        context: &mut TraverserContext<'_, S>,
        edge: S::EdgeId,
    ) -> TraverserResult<f64> {
        match &self.spec.weight {
            WeightSpec::Hops => Ok(1.0),
            WeightSpec::Key(key) => {
                let value =
                    TraverserValue::fetch_property(context, &TraverserValue::Edge(edge), key)?;
                distance_of::<S>(value.as_ref())
            }
            WeightSpec::Traversal {
                traversal,
                needs_path,
            } => {
                let start = child_start(context, TraverserValue::Edge(edge), *needs_path)?;
                let value = match traversal.first(context, &start)? {
                    Some(found) => Some(found.value.into_node_property(&*context.storage)?),
                    None => None,
                };
                distance_of::<S>(value.as_ref())
            }
        }
    }

    /// Whether `vertex` is a target.
    fn is_target(
        &self,
        context: &mut TraverserContext<'_, S>,
        vertex: S::VertexId,
    ) -> TraverserResult<bool> {
        match &self.spec.targets {
            TargetSpec::All => Ok(true),
            TargetSpec::Set(set) => Ok(set.contains(&vertex)),
            TargetSpec::Filter {
                traversal,
                needs_path,
            } => {
                let start = child_start(context, TraverserValue::Vertex(vertex), *needs_path)?;
                traversal.exists(context, &start)
            }
        }
    }

    fn within_max(&self, distance: f64) -> bool {
        self.spec.max_distance.is_none_or(|max| distance <= max)
    }

    fn limit(&self) -> u64 {
        match self.spec.selection {
            Selection::All => u64::MAX,
            Selection::Limit(n) => n,
        }
    }

    /// Checks the memory budget with `held` bytes of search state plus the paths reported.
    fn check(&self, context: &TraverserContext<'_, S>, held: u64) -> TraverserResult<()> {
        if context.memory.is_tracked() {
            context.check_memory(0)
        } else {
            context.check_memory(held.saturating_add(self.reported_bytes))
        }
    }

    /// Reports one path to the sink and counts its estimated bytes.
    fn report(
        &mut self,
        context: &TraverserContext<'_, S>,
        held: u64,
        vertices: &[S::VertexId],
        edges: &[S::EdgeId],
        distance: f64,
        sink: &mut PathSink<'_, S>,
    ) -> TraverserResult<()> {
        sink(vertices, edges, distance)?;
        self.reported += 1;
        let step = std::mem::size_of::<crate::value::path::TraverserPathStep<S>>() as u64;
        self.reported_bytes = self.reported_bytes.saturating_add(
            ((vertices.len() + edges.len()) as u64)
                .saturating_mul(step)
                .saturating_add(std::mem::size_of::<Traverser<S>>() as u64),
        );
        if self.reported % CHECK_EVERY == 0 {
            self.check(context, held)?;
        }
        Ok(())
    }

    /// Reports the paths from the root of `tree` to each of `found`, in order.
    fn report_tree<D: Copy + Into<f64>>(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        tree: &Tree<S, D>,
        found: &[u32],
        sink: &mut PathSink<'_, S>,
    ) -> TraverserResult<()> {
        let held = tree.bytes();
        let limit = self.limit();
        let mut on_path = Vec::new();
        let mut vertices = Vec::new();
        let mut edges = Vec::new();
        for &target in found {
            let distance: f64 = tree.dist[target as usize].into();
            let mut pending: Vec<(Vec<S::VertexId>, Vec<S::EdgeId>)> = Vec::new();
            tree.walk_to_root(target, limit, &mut on_path, &mut |chain| {
                // The chain runs from the target to the root: reverse it.
                vertices.clear();
                edges.clear();
                for &(node, _) in chain.iter().rev() {
                    vertices.push(tree.nodes[node as usize]);
                }
                for &(_, edge) in chain.iter().rev() {
                    if let Some(edge) = edge {
                        edges.push(edge);
                    }
                }
                pending.push((vertices.clone(), edges.clone()));
                Ok(())
            })?;
            for (vertices, edges) in pending {
                self.report(context, held, &vertices, &edges, distance, sink)?;
            }
        }
        Ok(())
    }

    /// Level-by-level search from `start`; returns the vertices visited.
    fn bfs(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        start: S::VertexId,
        sink: &mut PathSink<'_, S>,
    ) -> TraverserResult<usize> {
        let mut tree: Tree<S, u32> = Tree::new(start, 0);
        let mut found: Vec<u32> = Vec::new();
        let wanted = match &self.spec.targets {
            TargetSpec::Set(set) => Some(set.len()),
            TargetSpec::All | TargetSpec::Filter { .. } => None,
        };
        if self.is_target(context, start)? {
            found.push(0);
        }
        let mut frontier: Vec<u32> = vec![0];
        let mut next: Vec<u32> = Vec::new();
        let mut level: u32 = 0;
        let mut since_check = 0usize;
        while !frontier.is_empty() {
            if wanted.is_some_and(|wanted| found.len() >= wanted) {
                break;
            }
            let reach = level.saturating_add(1);
            if !self.within_max(f64::from(reach)) {
                break;
            }
            next.clear();
            for &node in &frontier {
                let vertex = tree.nodes[node as usize];
                self.expand(context, vertex, false)?;
                for i in 0..self.scratch.len() {
                    let (edge, other) = self.scratch[i];
                    match tree.get(&other) {
                        None => {
                            let index = tree.insert(other, reach);
                            tree.link(index, node, edge);
                            next.push(index);
                            since_check += 1;
                        }
                        Some(index) if index != 0 && tree.dist[index as usize] == reach => {
                            tree.link(index, node, edge);
                        }
                        Some(_) => {}
                    }
                }
                if since_check >= CHECK_EVERY {
                    since_check = 0;
                    let frontier_bytes = ((frontier.len() + next.len()) * 4) as u64;
                    self.check(context, tree.bytes().saturating_add(frontier_bytes))?;
                }
            }
            for &index in &next {
                if self.is_target(context, tree.nodes[index as usize])? {
                    found.push(index);
                }
            }
            std::mem::swap(&mut frontier, &mut next);
            level = reach;
        }
        self.report_tree(context, &tree, &found, sink)?;
        Ok(tree.len())
    }

    /// Bidirectional search between `start` and `target`; returns the vertices visited.
    fn bidirectional(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        start: S::VertexId,
        target: S::VertexId,
        sink: &mut PathSink<'_, S>,
    ) -> TraverserResult<usize> {
        if start == target {
            self.report(context, 0, &[start], &[], 0.0, sink)?;
            return Ok(1);
        }
        let mut forward: Tree<S, u32> = Tree::new(start, 0);
        let mut backward: Tree<S, u32> = Tree::new(target, 0);
        let mut forward_frontier: Vec<u32> = vec![0];
        let mut backward_frontier: Vec<u32> = vec![0];
        let mut next: Vec<u32> = Vec::new();
        let mut meeting: Vec<u32> = Vec::new();
        let (mut forward_depth, mut backward_depth) = (0u32, 0u32);
        let mut since_check = 0usize;
        let mut forward_side = true;
        while !forward_frontier.is_empty() && !backward_frontier.is_empty() {
            let length = forward_depth + backward_depth + 1;
            if !self.within_max(f64::from(length)) {
                break;
            }
            // Expand the smaller frontier by one whole level.
            forward_side = forward_frontier.len() <= backward_frontier.len();
            let (tree, other, frontier, depth) = if forward_side {
                (
                    &mut forward,
                    &backward,
                    &mut forward_frontier,
                    &mut forward_depth,
                )
            } else {
                (
                    &mut backward,
                    &forward,
                    &mut backward_frontier,
                    &mut backward_depth,
                )
            };
            let reach = *depth + 1;
            next.clear();
            for &node in frontier.iter() {
                let vertex = tree.nodes[node as usize];
                self.expand(context, vertex, !forward_side)?;
                for i in 0..self.scratch.len() {
                    let (edge, neighbour) = self.scratch[i];
                    match tree.get(&neighbour) {
                        None => {
                            let index = tree.insert(neighbour, reach);
                            tree.link(index, node, edge);
                            next.push(index);
                            since_check += 1;
                        }
                        Some(index) if index != 0 && tree.dist[index as usize] == reach => {
                            tree.link(index, node, edge);
                        }
                        Some(_) => {}
                    }
                }
                if since_check >= CHECK_EVERY {
                    since_check = 0;
                    let held = tree
                        .bytes()
                        .saturating_add(other.bytes())
                        .saturating_add(((frontier.len() + next.len()) * 4) as u64);
                    self.check(context, held)?;
                }
            }
            *depth = reach;
            meeting.clear();
            meeting.extend(
                next.iter()
                    .copied()
                    .filter(|&index| other.get(&tree.nodes[index as usize]).is_some()),
            );
            std::mem::swap(frontier, &mut next);
            if !meeting.is_empty() {
                break;
            }
        }
        let visited = forward.len() + backward.len();
        if meeting.is_empty() {
            return Ok(visited);
        }
        // The meeting vertices are indices of the side that expanded last.
        let distance = f64::from(forward_depth + backward_depth);
        let held = forward.bytes().saturating_add(backward.bytes());
        let limit = self.limit();
        let mut on_path = Vec::new();
        let mut reported = 0u64;
        for &index in &meeting {
            let (forward_index, backward_index) = if forward_side {
                let vertex = forward.nodes[index as usize];
                (index, backward.get(&vertex).unwrap_or(0))
            } else {
                let vertex = backward.nodes[index as usize];
                (forward.get(&vertex).unwrap_or(0), index)
            };
            // Start-side prefixes, each from the start to the meeting vertex.
            let mut prefixes: Vec<(Vec<S::VertexId>, Vec<S::EdgeId>)> = Vec::new();
            forward.walk_to_root(forward_index, limit, &mut on_path, &mut |chain| {
                let vertices = chain
                    .iter()
                    .rev()
                    .map(|&(node, _)| forward.nodes[node as usize])
                    .collect();
                let edges = chain.iter().rev().filter_map(|&(_, edge)| edge).collect();
                prefixes.push((vertices, edges));
                Ok(())
            })?;
            // Target-side suffixes, each from the meeting vertex to the target.
            let mut suffixes: Vec<(Vec<S::VertexId>, Vec<S::EdgeId>)> = Vec::new();
            let mut on_path_back = Vec::new();
            backward.walk_to_root(backward_index, limit, &mut on_path_back, &mut |chain| {
                let vertices = chain
                    .iter()
                    .map(|&(node, _)| backward.nodes[node as usize])
                    .collect();
                let edges = chain.iter().filter_map(|&(_, edge)| edge).collect();
                suffixes.push((vertices, edges));
                Ok(())
            })?;
            let mut vertices = Vec::new();
            let mut edges = Vec::new();
            for (prefix_vertices, prefix_edges) in &prefixes {
                for (suffix_vertices, suffix_edges) in &suffixes {
                    if reported >= limit {
                        return Ok(visited);
                    }
                    vertices.clear();
                    edges.clear();
                    vertices.extend_from_slice(prefix_vertices);
                    vertices.extend_from_slice(suffix_vertices.get(1..).unwrap_or_default());
                    edges.extend_from_slice(prefix_edges);
                    edges.extend_from_slice(suffix_edges);
                    self.report(context, held, &vertices, &edges, distance, sink)?;
                    reported += 1;
                }
            }
        }
        Ok(visited)
    }

    /// Weighted search (Dijkstra) from `start`; returns the vertices visited.
    fn dijkstra(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        start: S::VertexId,
        sink: &mut PathSink<'_, S>,
    ) -> TraverserResult<usize> {
        let mut tree: Tree<S, f64> = Tree::new(start, 0.0);
        let mut settled: Vec<bool> = vec![false];
        let mut heap: BinaryHeap<Queued> = BinaryHeap::new();
        heap.push(Queued(0.0, 0));
        let mut found: Vec<u32> = Vec::new();
        let wanted = match &self.spec.targets {
            TargetSpec::Set(set) => Some(set.len()),
            TargetSpec::All | TargetSpec::Filter { .. } => None,
        };
        // Once every target is settled at most at this distance, a vertex further away ends
        // the search (one at the same distance may still add a tied predecessor).
        let mut bound: Option<f64> = None;
        let mut since_check = 0usize;
        while let Some(Queued(distance, node)) = heap.pop() {
            if bound.is_some_and(|bound| distance > bound) {
                break;
            }
            if settled[node as usize] || distance > tree.dist[node as usize] {
                continue;
            }
            settled[node as usize] = true;
            let vertex = tree.nodes[node as usize];
            if self.is_target(context, vertex)? {
                found.push(node);
                if wanted.is_some_and(|wanted| found.len() >= wanted) {
                    bound = Some(distance);
                }
            }
            self.expand(context, vertex, false)?;
            for i in 0..self.scratch.len() {
                let (edge, other) = self.scratch[i];
                let reach = distance + self.weight(context, edge)?;
                if !self.within_max(reach) {
                    continue;
                }
                match tree.get(&other) {
                    None => {
                        let index = tree.insert(other, reach);
                        settled.push(false);
                        tree.link(index, node, edge);
                        heap.push(Queued(reach, index));
                        since_check += 1;
                    }
                    Some(0) => {}
                    Some(index) => {
                        let known = tree.dist[index as usize];
                        if reach < known {
                            tree.dist[index as usize] = reach;
                            tree.head[index as usize] = NONE;
                            tree.link(index, node, edge);
                            heap.push(Queued(reach, index));
                        } else if reach == known {
                            tree.link(index, node, edge);
                        }
                    }
                }
            }
            if since_check >= CHECK_EVERY {
                since_check = 0;
                let held = tree.bytes().saturating_add(
                    (heap.len() * std::mem::size_of::<Queued>() + settled.len()) as u64,
                );
                self.check(context, held)?;
            }
        }
        self.report_tree(context, &tree, &found, sink)?;
        Ok(tree.len())
    }
}
