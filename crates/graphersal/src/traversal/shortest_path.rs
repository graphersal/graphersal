//! The shortest-path search core: every shortest path from one start vertex to the target
//! vertices, over a direction or an edge traversal, by hops or by edge weights.
//!
//! The `shortest_path()` step (`step/flatmap_steps/step_shortest_path.rs`) calls
//! [`shortest_paths`] once per start vertex, and so does the GQL path search step
//! `gql:shortest` (`step/flatmap_steps/step_gql_shortest.rs`: `ANY SHORTEST`, `ALL SHORTEST`,
//! `SHORTEST k`, `SHORTEST k GROUP`, `shortestPath()`, issue #41). It knows nothing about
//! traversers: it reports each path to a sink as its vertices, its edges and its distance.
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
//! - **K-shortest trails** ([`Algorithm::Trails`]): by hops, the trails (no edge twice) from
//!   the start in order of length, best first: a partial trail is ranked by its length plus a
//!   lower bound of the hops still needed (the BFS distance to the nearest target walked
//!   backwards, for a known target set over a native expansion; 0 otherwise), at least the
//!   lower bound [`SearchSpec::min_hops`], ties deepest first. A complete trail leaves the queue
//!   only when no partial trail can still end shorter, so each target's trails come out
//!   shortest first and exactly ([`Selection::Shortest`], [`Selection::Groups`], and the other
//!   selections when a lower bound of 2 or more, or a cycle back to the start, needs trails
//!   longer than the shortest path). The weight is not read. With a target filter or every
//!   vertex as a target nothing prunes the queue: the trails from the start are enumerated up to
//!   `max_distance`, within the memory budget and `traversal.max_traversers` (each queued
//!   partial trail counts as a traverser).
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

/// Which paths to one target are reported.
///
/// Only GQL path searches (`gql:shortest`) build `Limit`, `Shortest` and `Groups`;
/// `shortest_path()` always asks for `All`. Without the `gql` feature those three variants are
/// never constructed, but the search core keeps handling them (the trail search, the
/// algorithm choice) instead of gating every arm, so their dead-code warning is allowed there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "gql"), allow(dead_code))]
pub(crate) enum Selection {
    /// Every shortest path (ties included): TinkerPop's `shortestPath()`, GQL `ALL SHORTEST`.
    All,
    /// At most this many of the shortest paths, in enumeration order (`Limit(1)` is GQL `ANY
    /// SHORTEST`).
    Limit(u64),
    /// The `k` shortest trails of any length, shortest first, ties in enumeration order (GQL
    /// `SHORTEST k`; [`Algorithm::Trails`]).
    Shortest(u64),
    /// Every trail whose length is among the `k` smallest lengths (GQL `SHORTEST k GROUP`;
    /// [`Algorithm::Trails`]).
    Groups(u64),
}

impl Selection {
    /// The most distinct lengths and the most paths per target, as the trail search counts.
    fn trail_limits(self) -> (u64, u64) {
        match self {
            Selection::All => (1, u64::MAX),
            Selection::Limit(k) => (1, k),
            Selection::Shortest(k) => (u64::MAX, k),
            Selection::Groups(k) => (k, u64::MAX),
        }
    }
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
    /// Which paths per target are reported.
    pub(crate) selection: Selection,
    /// The fewest hops a reported path has (GQL's lower bound; 0 for `shortest_path()`): the
    /// shortest paths of at least this many hops are selected, so a target nearer than that is
    /// reached by a longer trail ([`Algorithm::Trails`] for 2 or more).
    pub(crate) min_hops: u64,
    /// With `min_hops` of 1 or more: whether a path back to the start (a cycle) is a result
    /// when the start is a target (ISO path searches: yes; Neo4j-style `shortestPath()`: no).
    pub(crate) cycles: bool,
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
    /// Best-first enumeration of the trails from the start in order of length (hops).
    Trails,
}

impl Algorithm {
    /// The name the profile shows.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Algorithm::Bfs => "bfs",
            Algorithm::Bidirectional => "bidirectional bfs",
            Algorithm::Dijkstra => "dijkstra",
            Algorithm::Trails => "k-shortest trails",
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

/// One path collected from a [`PathSink`] call: its vertices (start first) and the edges between
/// them, owned.
pub(crate) type CollectedPath<S> = (
    Vec<<S as GraphStorage>::VertexId>,
    Vec<<S as GraphStorage>::EdgeId>,
);

/// The visitor of `Tree::walk_to_root`: one call per path, as the vertex indices from the start
/// vertex of the walk to the root, each with the edge to the vertex before it (`None` for the
/// first).
type ChainVisitor<'v, S> =
    dyn FnMut(&[(u32, Option<<S as GraphStorage>::EdgeId>)]) -> TraverserResult<()> + 'v;

/// The algorithm [`shortest_paths`] runs for `spec`.
pub(crate) fn algorithm_for<S: GraphStorage>(spec: &SearchSpec<'_, '_, S>) -> Algorithm {
    if matches!(
        spec.selection,
        Selection::Shortest(_) | Selection::Groups(_)
    ) || spec.min_hops >= 2
    {
        return Algorithm::Trails;
    }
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
/// Fails with the error of a child traversal, a weight that is negative or not a number (a
/// missing weight counts 0;
/// [`ValueError::ShortestPathDistance`](crate::error::ValueError::ShortestPathDistance)), an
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
    let (groups, paths) = spec.selection.trail_limits();
    if algorithm == Algorithm::Trails {
        let visited = search.trails(context, start, &spec.targets, groups, paths, sink)?;
        return Ok(SearchStats {
            algorithm,
            visited,
            paths: search.reported,
        });
    }
    // A lower bound of 1: the trivial path is no result, a cycle back to the start may be.
    let positive = spec.min_hops >= 1;
    let mut skip_trivial = |vertices: &[S::VertexId], edges: &[S::EdgeId], distance: f64| {
        if positive && edges.is_empty() {
            Ok(())
        } else {
            sink(vertices, edges, distance)
        }
    };
    let mut visited = match algorithm {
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
                visited += search.bidirectional(context, start, target, &mut skip_trivial)?;
            }
            visited
        }
        Algorithm::Bfs => search.bfs(context, start, &mut skip_trivial)?,
        Algorithm::Dijkstra => search.dijkstra(context, start, &mut skip_trivial)?,
        Algorithm::Trails => 0,
    };
    if positive && spec.cycles && search.is_target(context, start)? {
        let own = TargetSet::new([start]);
        let cycle = TargetSpec::Set(&own);
        visited += search.trails(context, start, &cycle, groups, paths, sink)?;
    }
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
        visit: &mut ChainVisitor<'_, S>,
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

/// The distance of `edge` from its weight `value`: a missing weight counts 0 (as TinkerPop's
/// `ShortestPathVertexProgram`, `tryNext().orElse(0)`), a finite number of at least 0 is
/// itself; a negative number fails (Dijkstra cannot take one; TinkerPop allows it through an
/// exhaustive search, the one deviation), and so does anything else (as in TinkerPop).
fn distance_of<S: GraphStorage>(
    context: &TraverserContext<'_, S>,
    edge: S::EdgeId,
    value: Option<&ElementProperty>,
) -> TraverserResult<f64> {
    let Some(value) = value else {
        return Ok(0.0);
    };
    let number = match value {
        ElementProperty::Number(number) => number
            .as_i64()
            .map(|n| n as f64)
            .or_else(|| number.as_f64()),
        _ => None,
    };
    if let Some(n) = number
        && n.is_finite()
        && n >= 0.0
    {
        return Ok(n);
    }
    let actual = match (value, number) {
        (ElementProperty::Number(_), Some(n)) => format!("{n}"),
        (ElementProperty::Number(_), None) => "a number".to_string(),
        (other, _) => TraverserValue::<S>::from(other).kind_name(),
    };
    let storage = &*context.storage;
    let id = storage
        .edge_id(edge)
        .ok()
        .flatten()
        .unwrap_or("?")
        .to_string();
    let edge = match storage.edge_label(edge).ok().flatten() {
        Some(label) => format!("{id} ({label})"),
        None => id,
    };
    Err(Box::new(TraverserError::Value(
        crate::error::ValueError::ShortestPathDistance {
            actual,
            edge,
            negative: number.is_some_and(|n| n < 0.0),
        },
    )))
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
                    let both = direction == Direction::Both;
                    for edge in storage.in_edges(vertex)? {
                        // Both ways a self-loop is one edge: its outgoing side was taken.
                        if label_ok(edge)?
                            && let Some((from, _)) = storage.edge_endpoints(edge)?
                            && !(both && from == vertex)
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
                distance_of(context, edge, value.as_ref())
            }
            WeightSpec::Traversal {
                traversal,
                needs_path,
            } => {
                let start = child_start(context, TraverserValue::Edge(edge), *needs_path)?;
                let value = match traversal.first(context, &start)? {
                    Some(found) => Some(found.value.into_stream_property(&*context.storage)?),
                    None => None,
                };
                distance_of(context, edge, value.as_ref())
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

    /// The most shortest paths per target the level searches report (the trail search counts
    /// with [`Selection::trail_limits`]).
    fn limit(&self) -> u64 {
        self.spec.selection.trail_limits().1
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
        if self.reported.is_multiple_of(CHECK_EVERY) {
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
            let mut pending: Vec<CollectedPath<S>> = Vec::new();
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
                for &(edge, other) in &self.scratch {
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
                for &(edge, neighbour) in &self.scratch {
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
            let mut prefixes: Vec<CollectedPath<S>> = Vec::new();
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
            let mut suffixes: Vec<CollectedPath<S>> = Vec::new();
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

    /// The hops from each vertex to the nearest of `set`, walking the native expansion
    /// backwards (multi-source BFS from the targets), up to `max_distance`: the lower bound
    /// of the trail search. A vertex missing from the map reaches no target.
    fn distances_to(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        set: &TargetSet<S>,
    ) -> TraverserResult<FnvHashMap<S::VertexId, u32>> {
        let mut dist: FnvHashMap<S::VertexId, u32> = FnvHashMap::default();
        let mut frontier: Vec<S::VertexId> = Vec::new();
        for &target in &set.order {
            if dist.insert(target, 0).is_none() {
                frontier.push(target);
            }
        }
        let mut next: Vec<S::VertexId> = Vec::new();
        let mut level = 0u32;
        let mut since_check = 0usize;
        while !frontier.is_empty() {
            let reach = level.saturating_add(1);
            if !self.within_max(f64::from(reach)) {
                break;
            }
            next.clear();
            for &vertex in &frontier {
                self.expand(context, vertex, true)?;
                for &(_, other) in &self.scratch {
                    if let std::collections::hash_map::Entry::Vacant(slot) = dist.entry(other) {
                        slot.insert(reach);
                        next.push(other);
                        since_check += 1;
                    }
                }
                if since_check >= CHECK_EVERY {
                    since_check = 0;
                    let entry = 2 * std::mem::size_of::<S::VertexId>() + 12;
                    let held = ((dist.len() * entry) + (frontier.len() + next.len()) * 8) as u64;
                    self.check(context, held)?;
                }
            }
            std::mem::swap(&mut frontier, &mut next);
            level = reach;
        }
        Ok(dist)
    }

    /// Whether `vertex` ends a path of `targets` (see [`Self::is_target`]).
    fn is_target_of(
        &self,
        context: &mut TraverserContext<'_, S>,
        targets: &TargetSpec<'_, 'g, S>,
        vertex: S::VertexId,
    ) -> TraverserResult<bool> {
        match targets {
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

    /// The k-shortest trails from `start` to `targets` ([`Algorithm::Trails`], module docs):
    /// per target at most `max_paths` trails whose lengths are among its `max_groups` smallest,
    /// each at least [`SearchSpec::min_hops`] and at most `max_distance` hops long, shortest
    /// first. Returns the partial trails it queued.
    fn trails(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        start: S::VertexId,
        targets: &TargetSpec<'_, 'g, S>,
        max_groups: u64,
        max_paths: u64,
        sink: &mut PathSink<'_, S>,
    ) -> TraverserResult<usize> {
        /// A partial trail: its last vertex, the edge into it, the trail before it.
        struct Partial<V, E> {
            vertex: V,
            edge: Option<E>,
            parent: u32,
            len: u32,
        }
        /// Per target: the trails reported, the distinct lengths seen, the last length.
        #[derive(Default)]
        struct Found {
            paths: u64,
            groups: u64,
            last: u32,
            done: bool,
        }
        let min = u32::try_from(self.spec.min_hops).unwrap_or(u32::MAX);
        let lower = match (targets, &self.spec.edges) {
            (TargetSpec::Set(set), EdgeSpec::Native { .. }) => {
                Some(self.distances_to(context, set)?)
            }
            _ => None,
        };
        let bound = |vertex: &S::VertexId| -> Option<u32> {
            match &lower {
                Some(map) => map.get(vertex).copied(),
                None => Some(0),
            }
        };
        let wanted = match targets {
            TargetSpec::Set(set) => Some(set.len()),
            TargetSpec::All | TargetSpec::Filter { .. } => None,
        };
        if bound(&start).is_none() || wanted == Some(0) {
            return Ok(0);
        }
        let mut partials: Vec<Partial<S::VertexId, S::EdgeId>> = vec![Partial {
            vertex: start,
            edge: None,
            parent: NONE,
            len: 0,
        }];
        // Smallest rank first, then the longest partial trail (deepest first), then the
        // earliest queued: deterministic.
        let mut queue: BinaryHeap<std::cmp::Reverse<(u32, std::cmp::Reverse<u32>, u32)>> =
            BinaryHeap::new();
        queue.push(std::cmp::Reverse((
            min.max(bound(&start).unwrap_or(0)),
            std::cmp::Reverse(0),
            0,
        )));
        let mut found: FnvHashMap<S::VertexId, Found> = FnvHashMap::default();
        let mut filter_cache: FnvHashMap<S::VertexId, bool> = FnvHashMap::default();
        let mut done = 0usize;
        let mut since_check = 0usize;
        let mut vertices: Vec<S::VertexId> = Vec::new();
        let mut edges: Vec<S::EdgeId> = Vec::new();
        let partial_bytes = std::mem::size_of::<Partial<S::VertexId, S::EdgeId>>() as u64 + 12;
        while let Some(std::cmp::Reverse((_, _, index))) = queue.pop() {
            let Some(partial) = partials.get(index as usize) else {
                break;
            };
            let (vertex, len) = (partial.vertex, partial.len);
            let complete = len >= min
                && self.within_max(f64::from(len))
                && !(len > 0 && vertex == start && !self.spec.cycles);
            let is_target = complete
                && match targets {
                    TargetSpec::Filter { .. } => match filter_cache.get(&vertex) {
                        Some(&known) => known,
                        None => {
                            let known = self.is_target_of(context, targets, vertex)?;
                            filter_cache.insert(vertex, known);
                            known
                        }
                    },
                    _ => self.is_target_of(context, targets, vertex)?,
                };
            if is_target {
                let entry = found.entry(vertex).or_default();
                if !entry.done {
                    if entry.paths == 0 || entry.last != len {
                        entry.groups += 1;
                    }
                    if entry.groups > max_groups {
                        entry.done = true;
                    } else {
                        entry.paths += 1;
                        entry.last = len;
                        if entry.paths >= max_paths {
                            entry.done = true;
                        }
                        vertices.clear();
                        edges.clear();
                        let mut at = index;
                        while let Some(step) = partials.get(at as usize) {
                            vertices.push(step.vertex);
                            if let Some(edge) = step.edge {
                                edges.push(edge);
                            }
                            at = step.parent;
                        }
                        vertices.reverse();
                        edges.reverse();
                        let held = (partials.len() as u64).saturating_mul(partial_bytes);
                        self.report(context, held, &vertices, &edges, f64::from(len), sink)?;
                    }
                    if entry.done {
                        done += 1;
                        if wanted.is_some_and(|wanted| done >= wanted) {
                            break;
                        }
                    }
                }
            }
            let reach = len.saturating_add(1);
            if !self.within_max(f64::from(reach)) {
                continue;
            }
            self.expand(context, vertex, false)?;
            for i in 0..self.scratch.len() {
                let (edge, other) = self.scratch[i];
                let Some(rest) = bound(&other) else {
                    continue;
                };
                // A trail: the edge is not on the partial trail already.
                let mut at = index;
                let mut used = false;
                while let Some(step) = partials.get(at as usize) {
                    if step.edge == Some(edge) {
                        used = true;
                        break;
                    }
                    at = step.parent;
                }
                if used {
                    continue;
                }
                let rank = reach.saturating_add(rest).max(min);
                if !self.within_max(f64::from(rank)) {
                    continue;
                }
                let Ok(next) = u32::try_from(partials.len()) else {
                    return Err(Box::new(TraverserError::ResourceLimitExceeded {
                        limit: crate::traversal::context::MAX_TRAVERSERS.to_string(),
                        max: Some(context.options.max_traversers),
                        observed: Some(partials.len() as u64),
                    }));
                };
                partials.push(Partial {
                    vertex: other,
                    edge: Some(edge),
                    parent: index,
                    len: reach,
                });
                queue.push(std::cmp::Reverse((rank, std::cmp::Reverse(reach), next)));
                since_check += 1;
            }
            if since_check >= CHECK_EVERY {
                since_check = 0;
                context.check_traverser_limit(queue.len())?;
                let held = (partials.len() as u64)
                    .saturating_mul(partial_bytes)
                    .saturating_add((queue.len() * 12) as u64);
                self.check(context, held)?;
            }
        }
        Ok(partials.len())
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
