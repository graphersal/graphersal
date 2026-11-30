//! `shortest_path()` (TinkerPop's `shortestPath()`, an OLTP step here) and its step-level
//! `with(ShortestPath.x, value)` options. The search itself is `traversal/shortest_path.rs`.

use crate::graph::GraphStorage;
use crate::traversal::optimizer::path_analysis::{PathAnalysis, PathRequirement};
use crate::traversal::shortest_path::{
    Algorithm, EdgeSpec, SearchSpec, Selection, TargetSet, TargetSpec, WeightSpec, shortest_paths,
};
use crate::*;

/// The value of a `with(ShortestPath.x, value)` option: a traversal, a `Direction` or a value.
///
/// Built through its `From` impls: an [`AnonymousTraversal`] (`ShortestPath.target`,
/// `ShortestPath.edges`, `ShortestPath.distance`), a [`Direction`] (`ShortestPath.edges`), a
/// string (`ShortestPath.distance`: the edge property key), a number
/// (`ShortestPath.maxDistance`) or a bool (`ShortestPath.includeEdges`).
#[non_exhaustive]
pub enum ShortestPathArg<'g, S: GraphStorage + 'g> {
    /// A traversal.
    Traversal(AnonymousTraversal<'g, S>),
    /// A direction.
    Direction(Direction),
    /// Any other value.
    Value(ElementProperty),
}

impl<'g, S: GraphStorage + 'g> Clone for ShortestPathArg<'g, S> {
    fn clone(&self) -> Self {
        match self {
            ShortestPathArg::Traversal(traversal) => ShortestPathArg::Traversal(traversal.clone()),
            ShortestPathArg::Direction(direction) => ShortestPathArg::Direction(*direction),
            ShortestPathArg::Value(value) => ShortestPathArg::Value(value.clone()),
        }
    }
}

impl<'g, S: GraphStorage + 'g> From<AnonymousTraversal<'g, S>> for ShortestPathArg<'g, S> {
    fn from(traversal: AnonymousTraversal<'g, S>) -> Self {
        ShortestPathArg::Traversal(traversal)
    }
}

impl<'g, S: GraphStorage + 'g> From<Direction> for ShortestPathArg<'g, S> {
    fn from(direction: Direction) -> Self {
        ShortestPathArg::Direction(direction)
    }
}

impl<'g, S: GraphStorage + 'g> From<ElementProperty> for ShortestPathArg<'g, S> {
    fn from(value: ElementProperty) -> Self {
        ShortestPathArg::Value(value)
    }
}

impl<'g, S: GraphStorage + 'g> From<&str> for ShortestPathArg<'g, S> {
    fn from(value: &str) -> Self {
        ShortestPathArg::Value(ElementProperty::from(value))
    }
}

impl<'g, S: GraphStorage + 'g> From<bool> for ShortestPathArg<'g, S> {
    fn from(value: bool) -> Self {
        ShortestPathArg::Value(ElementProperty::Boolean(value))
    }
}

impl<'g, S: GraphStorage + 'g> From<i64> for ShortestPathArg<'g, S> {
    fn from(value: i64) -> Self {
        ShortestPathArg::Value(ElementProperty::Number(Number::from_i64(value)))
    }
}

impl<'g, S: GraphStorage + 'g> From<f64> for ShortestPathArg<'g, S> {
    fn from(value: f64) -> Self {
        ShortestPathArg::Value(ElementProperty::Number(Number::from_f64(value)))
    }
}

/// What the search walks from a vertex (`ShortestPath.edges`).
enum Edges<'g, S: GraphStorage + 'g> {
    Direction(Direction),
    Traversal(AnonymousTraversal<'g, S>),
}

/// How long an edge is (`ShortestPath.distance`).
enum Distance<'g, S: GraphStorage + 'g> {
    Hops,
    Key(CompactString),
    Traversal(AnonymousTraversal<'g, S>),
}

/// `shortest_path()`: for each incoming vertex, every shortest path from it to each target
/// vertex (ties included), as a path value starting at the vertex; the vertex alone (distance 0)
/// when it is a target itself.
///
/// Options (`with(ShortestPath.x, value)`, see [`ShortestPath`]): `target` (a traversal that
/// keeps the targets; default every vertex), `edges` (a `Direction` or an edge traversal;
/// default `Direction.BOTH`), `distance` (an edge property key or edge traversal giving the
/// weights; default 1 per edge), `maxDistance` (inclusive) and `includeEdges` (paths alternate
/// vertices and edges). Unweighted searches are BFS, bidirectional when the targets are a small
/// known set and the edges a direction or a plain `out_e`/`in_e`/`both_e`; weighted ones
/// Dijkstra: an edge without a weight counts 0 (as TinkerPop), a weight that is not a number
/// fails the query (as TinkerPop). See `traversal/shortest_path.rs`.
///
/// Every output traverser is derived from its start traverser (`Traverser::with_parts`: the
/// start's path, bulk and sack); its value is the path. Deviations from TinkerPop: (1) its
/// GraphComputer program collapses equal start vertices into one source; here one result set
/// per incoming traverser, its bulk kept, so `both().shortest_path()` repeats the paths of a
/// vertex reached twice; `both().dedup().shortest_path()` gives TinkerPop's result. (2) A
/// negative weight fails the query (`ValueError::ShortestPathDistance`, its `help()` names the
/// fix): Dijkstra settles each vertex once, while TinkerPop allows negative weights through an
/// exhaustive simple-path search.
struct StepShortestPath<'g, S: GraphStorage + 'g> {
    target: Option<AnonymousTraversal<'g, S>>,
    /// `v()` followed by the target filter: the target set in one scan of the graph (indexes and
    /// id lookups apply), run when it is cheap or the step has several start vertices.
    target_scan: Option<AnonymousTraversal<'g, S>>,
    edges: Edges<'g, S>,
    distance: Distance<'g, S>,
    max_distance: Option<Number>,
    include_edges: bool,
    /// Whether each child traversal reads the path of the element it runs on (set by the path
    /// analysis): target, edges, distance.
    needs_path: [bool; 3],
}

impl<'g, S: GraphStorage + 'g> Clone for StepShortestPath<'g, S> {
    fn clone(&self) -> Self {
        Self {
            target: self.target.clone(),
            target_scan: self.target_scan.clone(),
            edges: match &self.edges {
                Edges::Direction(direction) => Edges::Direction(*direction),
                Edges::Traversal(traversal) => Edges::Traversal(traversal.clone()),
            },
            distance: match &self.distance {
                Distance::Hops => Distance::Hops,
                Distance::Key(key) => Distance::Key(key.clone()),
                Distance::Traversal(traversal) => Distance::Traversal(traversal.clone()),
            },
            max_distance: self.max_distance.clone(),
            include_edges: self.include_edges,
            needs_path: self.needs_path,
        }
    }
}

impl<'g, S: GraphStorage + 'g> StepShortestPath<'g, S> {
    fn new() -> Self {
        Self {
            target: None,
            target_scan: None,
            edges: Edges::Direction(Direction::Both),
            distance: Distance::Hops,
            max_distance: None,
            include_edges: false,
            needs_path: [false; 3],
        }
    }
}

impl<'g, S: GraphStorage + 'g> fmt::Display for StepShortestPath<'g, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("shortest_path()")?;
        if let Some(target) = &self.target {
            write!(f, ".with(ShortestPath.target, {target})")?;
        }
        match &self.edges {
            Edges::Direction(Direction::Both) => {}
            Edges::Direction(direction) => {
                write!(f, ".with(ShortestPath.edges, Direction.{direction})")?
            }
            Edges::Traversal(traversal) => write!(f, ".with(ShortestPath.edges, {traversal})")?,
        }
        match &self.distance {
            Distance::Hops => {}
            Distance::Key(key) => write!(
                f,
                ".with(ShortestPath.distance, {})",
                crate::value::literal::rhai_string(key)
            )?,
            Distance::Traversal(traversal) => {
                write!(f, ".with(ShortestPath.distance, {traversal})")?
            }
        }
        if let Some(max) = &self.max_distance {
            write!(
                f,
                ".with(ShortestPath.maxDistance, {})",
                crate::value::literal::rhai_number(max)
            )?;
        }
        if self.include_edges {
            f.write_str(".with(ShortestPath.includeEdges, true)")?;
        }
        Ok(())
    }
}

/// `InvalidModulator` reasons of a step-level `with(ShortestPath..)`; `help()` keys on them.
pub(crate) mod shortest_path_reason {
    /// The `modulator` shown in the `InvalidModulator` error.
    pub(crate) const MODULATOR: &str = "with(ShortestPath..)";
    /// The step before it is not `shortest_path()`.
    pub(crate) const NOT_ACCEPTED: &str = "only shortest_path() takes ShortestPath options";
    /// A `with(ShortestPath..)` with no step before it.
    pub(crate) const NO_STEP: &str =
        "with(ShortestPath..) configures the shortest_path() before it, and there is none";
    /// `ShortestPath.target` with something else than a traversal.
    pub(crate) const TARGET: &str = "ShortestPath.target takes a traversal";
    /// `ShortestPath.edges` with something else than a direction or a traversal.
    pub(crate) const EDGES: &str = "ShortestPath.edges takes a Direction or an edge traversal";
    /// `ShortestPath.distance` with something else than a string or a traversal.
    pub(crate) const DISTANCE: &str =
        "ShortestPath.distance takes an edge property key or an edge traversal";
    /// `ShortestPath.maxDistance` with something else than a number.
    pub(crate) const MAX_DISTANCE: &str = "ShortestPath.maxDistance takes a number";
    /// `ShortestPath.includeEdges` with something else than a bool.
    pub(crate) const INCLUDE_EDGES: &str = "ShortestPath.includeEdges takes true or false";
}

impl<'g, S: GraphStorage + 'g> StepShortestPath<'g, S> {
    /// Takes one option: `None` when accepted, otherwise the `InvalidModulator` reason.
    fn set_option(&mut self, key: ShortestPath, value: ShortestPathArg<'g, S>) -> Option<String> {
        use shortest_path_reason as reason;
        let rejected = |text: &str| Some(text.to_string());
        match (key, value) {
            (ShortestPath::Target, ShortestPathArg::Traversal(target)) => {
                let mut scan = AnonymousTraversal::new().v(ArgStrings::None);
                if !target.steps.is_empty()
                    && target
                        .steps
                        .iter()
                        .all(|step| matches!(step, GraphStep::Filter(_, _)))
                {
                    // Filters right after `v()`: the optimizer folds ids and labels and picks
                    // property indexes for them.
                    scan.steps.extend(target.steps.iter().cloned());
                } else {
                    scan = scan.filter_t(target.clone());
                }
                self.target = Some(target);
                self.target_scan = Some(scan);
                None
            }
            (ShortestPath::Target, _) => rejected(reason::TARGET),
            (ShortestPath::Edges, ShortestPathArg::Direction(direction)) => {
                self.edges = Edges::Direction(direction);
                None
            }
            (ShortestPath::Edges, ShortestPathArg::Traversal(traversal)) => {
                self.edges = Edges::Traversal(traversal);
                None
            }
            (ShortestPath::Edges, _) => rejected(reason::EDGES),
            (ShortestPath::Distance, ShortestPathArg::Value(ElementProperty::String(key))) => {
                self.distance = Distance::Key(key);
                None
            }
            (ShortestPath::Distance, ShortestPathArg::Traversal(traversal)) => {
                self.distance = Distance::Traversal(traversal);
                None
            }
            (ShortestPath::Distance, _) => rejected(reason::DISTANCE),
            (ShortestPath::MaxDistance, ShortestPathArg::Value(ElementProperty::Number(max)))
                if max_as_f64(&max).is_some() =>
            {
                self.max_distance = Some(max);
                None
            }
            (ShortestPath::MaxDistance, _) => rejected(reason::MAX_DISTANCE),
            (ShortestPath::IncludeEdges, ShortestPathArg::Value(ElementProperty::Boolean(on))) => {
                self.include_edges = on;
                None
            }
            (ShortestPath::IncludeEdges, _) => rejected(reason::INCLUDE_EDGES),
        }
    }

    /// The edges as the search walks them: a direction, a plain `out_e`/`in_e`/`both_e` edge
    /// traversal (labels included) as the same native expansion, any other traversal as is.
    fn edge_spec(&self) -> EdgeSpec<'_, 'g, S> {
        match &self.edges {
            Edges::Direction(direction) => EdgeSpec::Native {
                direction: *direction,
                labels: None,
            },
            Edges::Traversal(traversal) => {
                if let [GraphStep::FlatMap(name, step)] = traversal.steps.as_slice() {
                    let direction = match *name {
                        "out_e" => Some(Direction::Out),
                        "in_e" => Some(Direction::In),
                        "both_e" => Some(Direction::Both),
                        _ => None,
                    };
                    if let Some(direction) = direction {
                        return EdgeSpec::Native {
                            direction,
                            labels: step.labels().filter(|labels| !labels.is_empty()),
                        };
                    }
                }
                EdgeSpec::Traversal {
                    traversal,
                    needs_path: self.needs_path[1],
                }
            }
        }
    }

    fn weight_spec(&self) -> WeightSpec<'_, 'g, S> {
        match &self.distance {
            Distance::Hops => WeightSpec::Hops,
            Distance::Key(key) => WeightSpec::Key(key.as_str()),
            Distance::Traversal(traversal) => WeightSpec::Traversal {
                traversal,
                needs_path: self.needs_path[2],
            },
        }
    }

    /// Whether the target scan reads few vertices: its `v()` looks up ids, reads an index or
    /// scans labels.
    fn target_scan_is_cheap(&self) -> bool {
        match self
            .target_scan
            .as_ref()
            .and_then(|scan| scan.steps.first())
        {
            Some(GraphStep::Init(_, init)) => {
                init.ids().is_some() || init.index_access().is_some() || init.labels().is_some()
            }
            _ => false,
        }
    }

    /// The target set from one run of the target scan.
    fn resolve_targets(
        &self,
        context: &mut TraverserContext<'_, S>,
        scan: &AnonymousTraversal<'g, S>,
    ) -> TraverserResult<TargetSet<S>> {
        let seed = Traverser::start(
            context,
            TraverserValue::Computed(ElementProperty::Null, None),
        );
        let found = context.with_persist(false, |context| scan.to_list(context, vec![seed]))?;
        let set = TargetSet::new(found.into_iter().filter_map(|t| match t.value {
            TraverserValue::Vertex(vertex) => Some(vertex),
            _ => None,
        }));
        context.check_memory(if context.memory.is_tracked() {
            0
        } else {
            set.bytes()
        })?;
        Ok(set)
    }

    fn run(
        &self,
        context: &mut TraverserContext<'_, S>,
        input: Vec<Traverser<S>>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        if input.is_empty() {
            return Ok(());
        }
        let resolved = match (&self.target, &self.target_scan) {
            (Some(_), Some(scan)) if self.target_scan_is_cheap() || input.len() > 1 => {
                Some(self.resolve_targets(context, scan)?)
            }
            _ => None,
        };
        let targets = match (&resolved, &self.target) {
            (Some(set), _) => TargetSpec::Set(set),
            (None, Some(target)) => TargetSpec::Filter {
                traversal: target,
                needs_path: self.needs_path[0],
            },
            (None, None) => TargetSpec::All,
        };
        let spec = SearchSpec {
            edges: self.edge_spec(),
            weight: self.weight_spec(),
            targets,
            max_distance: self.max_distance.as_ref().and_then(max_as_f64),
            selection: Selection::All,
            min_hops: 0,
            cycles: true,
        };
        let mut algorithm: Option<Algorithm> = None;
        let mut visited = 0usize;
        for source in input {
            let start = match source.value {
                TraverserValue::Vertex(vertex) => vertex,
                ref other => {
                    return Err(Box::new(TraverserError::cast_exception(&["vertex"], other)));
                }
            };
            let include_edges = self.include_edges;
            let mut sink = |vertices: &[S::VertexId], edges: &[S::EdgeId], _distance: f64| {
                let mut steps = Vec::with_capacity(if include_edges {
                    vertices.len() + edges.len()
                } else {
                    vertices.len()
                });
                for (i, vertex) in vertices.iter().enumerate() {
                    if include_edges && i > 0 {
                        if let Some(edge) = edges.get(i - 1) {
                            steps.push(crate::value::path::TraverserPathStep {
                                value: TraverserValue::Edge(*edge),
                                label: None,
                            });
                        }
                    }
                    steps.push(crate::value::path::TraverserPathStep {
                        value: TraverserValue::Vertex(*vertex),
                        label: None,
                    });
                }
                // Derived from the start traverser: its path, bulk and sack.
                output.push(Traverser::with_parts(
                    TraverserValue::Path(TraverserPath { steps }),
                    source.path,
                    source.bulk,
                    source.sack,
                ));
                Ok(())
            };
            let stats = shortest_paths(context, &spec, start, &mut sink)?;
            algorithm.get_or_insert(stats.algorithm);
            visited = visited.saturating_add(stats.visited);
        }
        if let Some(algorithm) = algorithm
            && context.strategy.contains(TraversalStrategy::ProfileEnabled)
        {
            let targets = resolved.as_ref().map(TargetSet::len);
            context.profile.rename_current(|name| {
                if name.contains(" [search: ") {
                    return None;
                }
                let mut renamed = format!("{name} [search: {}", algorithm.name());
                if let Some(targets) = targets {
                    renamed.push_str(&format!(", targets: {targets}"));
                }
                renamed.push_str(&format!(", visited: {visited}]"));
                Some(renamed)
            });
        }
        Ok(())
    }
}

/// A `maxDistance` as the search compares it; `None` for NaN.
fn max_as_f64(max: &Number) -> Option<f64> {
    let value = max.as_i64().map(|n| n as f64).or_else(|| max.as_f64())?;
    (!value.is_nan()).then_some(value)
}

impl<'g, S: GraphStorage + 'g> GraphTraversalSource<'g, S> {
    /// `shortest_path()`: every shortest path from each incoming vertex to each target vertex
    /// (ties included), as path values; configure it with
    /// [`with_shortest_path`](Self::with_shortest_path).
    ///
    /// ```rust
    /// use graphersal::prelude::*;
    ///
    /// let graph = GraphSource::tinkerpop_modern();
    /// let lock = graph.read();
    /// let paths = lock
    ///     .traversal()
    ///     .v("1")
    ///     .shortest_path()
    ///     .with_shortest_path(ShortestPath::MaxDistance, 1)
    ///     .to_list()
    ///     .unwrap();
    /// // marko alone, and marko to lop, vadas and josh
    /// assert_eq!(paths.len(), 4);
    /// ```
    pub fn shortest_path(self) -> Self {
        self.push_step(GraphStep::FlatMap(
            "shortest_path",
            Box::new(StepShortestPath::new()),
        ))
    }

    /// `with(ShortestPath.key, value)`: sets an option of the `shortest_path()` right before it
    /// (see [`ShortestPath`] for the keys and their values). A value of the wrong kind, or any
    /// other step before it, fails with `InvalidModulator` when the traversal runs.
    pub fn with_shortest_path<A: Into<ShortestPathArg<'g, S>>>(
        self,
        key: ShortestPath,
        value: A,
    ) -> Self {
        self.push_step(shortest_path_option(key, value.into()))
    }
}

impl __ {
    /// Anonymous `shortest_path()`; see [`GraphTraversalSource::shortest_path`].
    pub fn shortest_path<'g, S: GraphStorage + 'g>() -> AnonymousTraversal<'g, S> {
        AnonymousTraversal::new().shortest_path()
    }
}

impl<'g, S: GraphStorage + 'g> AnonymousTraversal<'g, S> {
    /// `shortest_path()` in a child traversal; see [`GraphTraversalSource::shortest_path`].
    pub fn shortest_path(self) -> Self {
        self.push_step(GraphStep::FlatMap(
            "shortest_path",
            Box::new(StepShortestPath::new()),
        ))
    }

    /// `with(ShortestPath.key, value)` in a child traversal; see
    /// [`GraphTraversalSource::with_shortest_path`].
    pub fn with_shortest_path<A: Into<ShortestPathArg<'g, S>>>(
        self,
        key: ShortestPath,
        value: A,
    ) -> Self {
        self.push_step(shortest_path_option(key, value.into()))
    }
}

/// The step-level `with(ShortestPath.key, value)` modulator: hands its option to the
/// `shortest_path()` before it (`push_step_into`).
struct StepShortestPathWith<'g, S: GraphStorage + 'g> {
    option: Option<(ShortestPath, ShortestPathArg<'g, S>)>,
}

impl<'g, S: GraphStorage + 'g> Clone for StepShortestPathWith<'g, S> {
    fn clone(&self) -> Self {
        Self {
            option: self.option.clone(),
        }
    }
}

/// Never shown in a plan (modulators are left out; the step renders its options).
impl<'g, S: GraphStorage + 'g> fmt::Display for StepShortestPathWith<'g, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.option {
            Some((key, _)) => write!(f, "with({key}, ..)"),
            None => f.write_str("with()"),
        }
    }
}

impl<'g, S: GraphStorage + 'g> GraphStepModulator<'g, S> for StepShortestPathWith<'g, S> {
    fn get_shortest_path_option(&mut self) -> Option<(ShortestPath, ShortestPathArg<'g, S>)> {
        self.option.take()
    }

    fn clone_box(&self) -> Box<dyn GraphStepModulator<'g, S> + 'g> {
        Box::new(self.clone())
    }
}

fn shortest_path_option<'g, S: GraphStorage + 'g>(
    key: ShortestPath,
    value: ShortestPathArg<'g, S>,
) -> GraphStep<'g, S> {
    GraphStep::Modulator(
        "with",
        Box::new(StepShortestPathWith {
            option: Some((key, value)),
        }),
    )
}

impl<'g, S: GraphStorage + 'g> GraphStepFlatMap<'g, S> for StepShortestPath<'g, S> {
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        self.run(context, vec![source], output)
    }

    fn process_batch(
        &self,
        context: &mut TraverserContext<'_, S>,
        input: Vec<Traverser<S>>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        self.run(context, input, output)
    }

    /// The whole input at once: the target set is resolved once for every start vertex.
    fn is_batch(&self) -> bool {
        true
    }

    fn push_shortest_path_option(
        &mut self,
        key: ShortestPath,
        value: ShortestPathArg<'g, S>,
    ) -> Option<String> {
        self.set_option(key, value)
    }

    fn materializes(&self) -> bool {
        true
    }

    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        if let Distance::Key(key) = &self.distance {
            visit(Some(key), crate::graph::workload::AccessKind::Read);
        }
    }

    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        let mut children = Vec::new();
        if let Some(target) = self.target.as_mut() {
            children.push(target);
        }
        if let Some(scan) = self.target_scan.as_mut() {
            children.push(scan);
        }
        if let Edges::Traversal(traversal) = &mut self.edges {
            children.push(traversal);
        }
        if let Distance::Traversal(traversal) = &mut self.distance {
            children.push(traversal);
        }
        children
    }

    fn analyze_nested_paths(
        &mut self,
        analysis: &PathAnalysis,
        _downstream: &PathRequirement,
    ) -> PathRequirement {
        // Every child runs on a fresh traverser (a vertex or an edge of the search, or the
        // scan's seed): none reads the incoming path. What is recorded is whether a child reads
        // a path at all, so it gets the one-element path of the element it runs on.
        if let Some(target) = self.target.as_mut() {
            self.needs_path[0] = !target
                .analyze_paths(analysis, PathRequirement::None)
                .is_none();
        }
        if let Some(scan) = self.target_scan.as_mut() {
            scan.analyze_paths(analysis, PathRequirement::None);
        }
        if let Edges::Traversal(traversal) = &mut self.edges {
            self.needs_path[1] = !traversal
                .analyze_paths(analysis, PathRequirement::None)
                .is_none();
        }
        if let Distance::Traversal(traversal) = &mut self.distance {
            self.needs_path[2] = !traversal
                .analyze_paths(analysis, PathRequirement::None)
                .is_none();
        }
        PathRequirement::None
    }

    fn clone_box(&self) -> Box<dyn GraphStepFlatMap<'g, S> + 'g> {
        Box::new(self.clone())
    }
}
