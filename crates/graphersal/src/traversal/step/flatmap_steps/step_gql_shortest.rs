//! `gql:shortest(..)`: a GQL path search over one quantified edge (feature `gql`, internal;
//! issue #41).

use std::sync::Arc;

use crate::gql::runtime::{Binding, Row, labels_read_by};
use crate::graph::GraphStorage;
use crate::traversal::optimizer::path_analysis::{PathAnalysis, PathMode, PathRequirement};
use crate::traversal::shortest_path::{
    Algorithm, CollectedPath, EdgeSpec, SearchSpec, Selection, TargetSet, TargetSpec, WeightSpec,
    shortest_paths,
};
use crate::*;

/// What a [`StepGqlShortest`] selects per pair of endpoints (the lowering's
/// `ast::PathSelector`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GqlSearchSelector {
    /// The `k` shortest trails (`ANY SHORTEST`, `shortestPath()`: 1; `SHORTEST k`, `ANY k`).
    Paths(u64),
    /// Every trail whose length is among the `k` smallest (`ALL SHORTEST`,
    /// `allShortestPaths()`: 1; `SHORTEST k GROUP`).
    Groups(u64),
}

/// A GQL path search, as the lowering configures it.
pub(crate) struct GqlShortest<'g, S: GraphStorage + 'g> {
    /// The prefix or function as written (`ANY SHORTEST`, `shortestPath`), for the profile.
    pub(crate) text: CompactString,
    /// What is selected per pair of endpoints.
    pub(crate) selector: GqlSearchSelector,
    /// The direction walked from the current vertex.
    pub(crate) direction: Direction,
    /// The edge labels (`None`: any edge).
    pub(crate) labels: Option<Vec<String>>,
    /// The edge traversal when the edge has conditions of its own (`__.out_e("knows")
    /// .has("w", P.gt(1))`): each edge it yields is walked; `None`: the native expansion.
    pub(crate) edges: Option<AnonymousTraversal<'g, S>>,
    /// The quantifier's bounds (hops); `max` `None`: unbounded.
    pub(crate) min: u64,
    /// The upper bound.
    pub(crate) max: Option<u64>,
    /// Whether a trail back to the start is a result (ISO forms; not the Neo4j-style
    /// functions).
    pub(crate) cycles: bool,
    /// The far node when it is bound before the search (a single target per row); `None`:
    /// every vertex reached is a target, the far node's own filters follow the step.
    pub(crate) target: Option<Binding>,
    /// The label of each edge on the path (the edge variable, `#<id>`), when read.
    pub(crate) edge_label: Option<CompactString>,
    /// The label of each vertex an iteration reaches (`#gv<id>`), when a path variable reads it.
    pub(crate) vertex_label: Option<CompactString>,
}

/// Searches from each incoming vertex along the edge's direction and labels (or its edge
/// traversal) to the bound far node (or to every vertex reached), and emits one traverser per
/// selected trail at its far end: [`GqlSearchSelector::Paths`]`(1)` one shortest trail, `(k)`
/// the `k` shortest trails of any length; [`GqlSearchSelector::Groups`]`(1)` every shortest
/// trail, `(k)` every trail of the `k` smallest lengths; each between `min` and `max` hops.
/// The search core is [`shortest_paths`]: the bidirectional BFS for a bound far node over the
/// native expansion with `ANY` / `ALL SHORTEST` and a lower bound of at most 1, a BFS without a
/// bound far node, the k-shortest-trail enumeration otherwise.
///
/// A flat map: every output is derived from its input (rule 20: path, bulk and sack), its
/// path extended by the positions the `repeat()` of the quantified edge would have labelled
/// (each edge with `edge_label`, each vertex reached with `vertex_label`; under a full path
/// every edge and inner vertex, the executor appending the last), so the group variable of the
/// edge and the path variable read it unchanged. It produces those labels (`produced_labels`),
/// reads the target's (rule 13). Access: `Read` on edges and vertices, like `out()`, plus its
/// edge traversal's own requests. Built only by the GQL lowering; not a DSL step.
pub(crate) struct StepGqlShortest<'g, S: GraphStorage + 'g> {
    search: GqlShortest<'g, S>,
    /// `target` as a one-slot binding table.
    target: Option<Arc<[Binding]>>,
    /// The labels `target` reads.
    reads: Vec<CompactString>,
    /// The labels the step sets (edge, vertex).
    produced: Vec<CompactString>,
    edge_labels: Option<Arc<[CompactString]>>,
    vertex_labels: Option<Arc<[CompactString]>>,
    /// Whether the edge traversal reads a path (it then gets `[vertex]`).
    needs_path: bool,
}

impl<'g, S: GraphStorage + 'g> Clone for StepGqlShortest<'g, S> {
    fn clone(&self) -> Self {
        Self {
            search: GqlShortest {
                text: self.search.text.clone(),
                selector: self.search.selector,
                direction: self.search.direction,
                labels: self.search.labels.clone(),
                edges: self.search.edges.clone(),
                min: self.search.min,
                max: self.search.max,
                cycles: self.search.cycles,
                target: self.search.target.clone(),
                edge_label: self.search.edge_label.clone(),
                vertex_label: self.search.vertex_label.clone(),
            },
            target: self.target.clone(),
            reads: self.reads.clone(),
            produced: self.produced.clone(),
            edge_labels: self.edge_labels.clone(),
            vertex_labels: self.vertex_labels.clone(),
            needs_path: self.needs_path,
        }
    }
}

impl<'g, S: GraphStorage + 'g> fmt::Display for StepGqlShortest<'g, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = &self.search;
        write!(
            f,
            "gql:shortest({}, ",
            crate::value::literal::rhai_string(&s.text)
        )?;
        match &s.edges {
            Some(edges) => write!(f, "{edges}")?,
            None => {
                let name = match s.direction {
                    Direction::Out => "out",
                    Direction::In => "in",
                    Direction::Both => "both",
                };
                write!(f, "{name}({})", display_option_vec_string(&s.labels))?;
            }
        }
        match s.max {
            Some(max) => write!(f, ", {{{},{max}}}", s.min)?,
            None => write!(f, ", {{{},}}", s.min)?,
        }
        if s.target.is_some() {
            f.write_str(", target")?;
        }
        f.write_str(")")
    }
}

/// `gql:shortest(..)` as a step (see [`StepGqlShortest`]).
pub(crate) fn gql_shortest_step<'g, S: GraphStorage + 'g>(
    search: GqlShortest<'g, S>,
) -> GraphStep<'g, S> {
    let target: Option<Arc<[Binding]>> = search.target.clone().map(|b| Arc::from([b]));
    let reads = target.as_deref().map(labels_read_by).unwrap_or_default();
    let label = |l: &Option<CompactString>| -> Option<Arc<[CompactString]>> {
        l.clone().map(|l| Arc::from([l]))
    };
    let edge_labels = label(&search.edge_label);
    let vertex_labels = label(&search.vertex_label);
    let produced = search
        .edge_label
        .iter()
        .chain(search.vertex_label.iter())
        .cloned()
        .collect();
    GraphStep::FlatMap(
        "gql:shortest",
        Box::new(StepGqlShortest {
            search,
            target,
            reads,
            produced,
            edge_labels,
            vertex_labels,
            needs_path: false,
        }),
    )
}

impl<'g, S: GraphStorage + 'g> StepGqlShortest<'g, S> {
    fn selection(&self) -> Selection {
        match self.search.selector {
            GqlSearchSelector::Paths(1) => Selection::Limit(1),
            GqlSearchSelector::Paths(k) => Selection::Shortest(k),
            GqlSearchSelector::Groups(1) => Selection::All,
            GqlSearchSelector::Groups(k) => Selection::Groups(k),
        }
    }

    fn run(
        &self,
        context: &mut TraverserContext<'_, S>,
        input: Vec<Traverser<S>>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        let mut algorithm: Option<Algorithm> = None;
        let mut visited = 0usize;
        let max_distance = self
            .search
            .max
            .and_then(|max| u32::try_from(max).ok())
            .map(f64::from);
        for source in input {
            let start = match &source.value {
                TraverserValue::Vertex(v) => *v,
                other => {
                    return Err(Box::new(TraverserError::cast_exception(&["vertex"], other)));
                }
            };
            let set = match &self.target {
                None => None,
                Some(binding) => {
                    let row = Row::new(context, &source, binding);
                    match row.bound(0).as_deref() {
                        Some(TraverserValue::Vertex(v)) => Some(TargetSet::<S>::new([*v])),
                        // An absent or non-vertex far node: the pattern cannot match.
                        _ => continue,
                    }
                }
            };
            let targets = match &set {
                Some(set) => TargetSpec::Set(set),
                None => TargetSpec::All,
            };
            let edges = match &self.search.edges {
                Some(traversal) => EdgeSpec::Traversal {
                    traversal,
                    needs_path: self.needs_path,
                },
                None => EdgeSpec::Native {
                    direction: self.search.direction,
                    labels: self.search.labels.as_deref(),
                },
            };
            let spec = SearchSpec {
                edges,
                weight: WeightSpec::Hops,
                targets,
                max_distance,
                selection: self.selection(),
                min_hops: self.search.min,
                cycles: self.search.cycles,
            };
            let full = matches!(context.path_mode, PathMode::Full);
            let (edge_on, vertex_on) = match &context.path_mode {
                PathMode::Full => (true, true),
                PathMode::Labels(read) => (
                    self.edge_labels
                        .as_deref()
                        .is_some_and(|labels| read.intersects(labels)),
                    self.vertex_labels
                        .as_deref()
                        .is_some_and(|labels| read.intersects(labels)),
                ),
                PathMode::None => (false, false),
            };
            let mut found: Vec<CollectedPath<S>> = Vec::new();
            let mut sink = |vertices: &[S::VertexId], edges: &[S::EdgeId], _distance: f64| {
                found.push((vertices.to_vec(), edges.to_vec()));
                Ok(())
            };
            let stats = shortest_paths(context, &spec, start, &mut sink)?;
            algorithm.get_or_insert(stats.algorithm);
            visited = visited.saturating_add(stats.visited);
            for (vertices, edges) in found {
                let Some(&end) = vertices.last() else {
                    continue;
                };
                let mut path = source.path;
                let last = edges.len();
                for (i, edge) in edges.iter().enumerate() {
                    if edge_on {
                        let labels = self.edge_labels.clone();
                        path = context
                            .paths
                            .push(path, TraverserValue::Edge(*edge), labels)?;
                    }
                    let inner = i + 1 < last;
                    if vertex_on
                        && (inner || !full)
                        && let Some(vertex) = vertices.get(i + 1)
                    {
                        let labels = self.vertex_labels.clone();
                        path = context
                            .paths
                            .push(path, TraverserValue::Vertex(*vertex), labels)?;
                    }
                }
                output.push(Traverser::with_parts(
                    TraverserValue::Vertex(end),
                    path,
                    source.bulk,
                    source.sack,
                ));
            }
        }
        if let Some(algorithm) = algorithm
            && context.strategy.contains(TraversalStrategy::ProfileEnabled)
        {
            context.profile.rename_current(|name| {
                if name.contains(" [search: ") {
                    return None;
                }
                Some(format!(
                    "{name} [search: {}, visited: {visited}]",
                    algorithm.name()
                ))
            });
        }
        Ok(())
    }
}

impl<'g, S: GraphStorage + 'g> GraphStepFlatMap<'g, S> for StepGqlShortest<'g, S> {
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

    /// The whole input at once, so the profile sums the search over every row.
    fn is_batch(&self) -> bool {
        true
    }

    fn is_adjacency(&self) -> bool {
        true
    }

    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        self.search.edges.iter_mut().collect()
    }

    fn path_requirement(&self) -> PathRequirement {
        PathRequirement::labels(self.reads.iter().cloned())
    }

    fn produced_labels(&self) -> &[CompactString] {
        &self.produced
    }

    fn analyze_nested_paths(
        &mut self,
        analysis: &PathAnalysis,
        _downstream: &PathRequirement,
    ) -> PathRequirement {
        // The edge traversal runs on a fresh traverser per vertex: it reads nothing of the
        // incoming path, only whether it needs the one-element path `[vertex]`.
        if let Some(edges) = self.search.edges.as_mut() {
            self.needs_path = !edges
                .analyze_paths(analysis, PathRequirement::None)
                .is_none();
        }
        PathRequirement::None
    }

    fn clone_box(&self) -> Box<dyn GraphStepFlatMap<'g, S> + 'g> {
        Box::new(self.clone())
    }
}
