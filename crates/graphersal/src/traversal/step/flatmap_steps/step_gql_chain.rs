//! `gql:chain(hops)`: a run of single GQL edge hops with trail semantics, walked in one step
//! (feature `gql`, internal; issue #38).

use std::sync::Arc;

use crate::graph::GraphStorage;
use crate::traversal::context::{Deadline, tick_deadline};
use crate::traversal::optimizer::path_analysis::PathMode;
use crate::*;

/// The longest run of hops the lowering fuses into one [`StepGqlChain`]: the walk recurses
/// once per hop, so the bound keeps its native stack small whatever the pattern's length.
pub(crate) const MAX_CHAIN_HOPS: usize = 32;

/// One hop of a [`StepGqlChain`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GqlChainHop {
    /// Over outgoing edges (`out()`); else over incoming ones (`in()`).
    pub(crate) outgoing: bool,
    /// The edge labels (`None`: any edge), as for `out(labels)`.
    pub(crate) labels: Option<Vec<String>>,
    /// The earlier hops (indexes into the chain) whose edge this hop's edge must differ from:
    /// the trail checks of the `MATCH` clause between the chain's edges (the planner leaves
    /// out pairs whose label sets cannot overlap).
    pub(crate) distinct_from: Vec<usize>,
    /// Under a full path: whether the lowering's own form put this hop's edge on the path
    /// (`out_e(..)..in_v()`, the edge then the vertex) or only the vertex (`out(..)`), and the
    /// step label that form gave the edge (`as("#1")`), so `path()` after a GQL query reads
    /// exactly what it read before the hops were fused.
    pub(crate) path_edge: Option<Option<Arc<[CompactString]>>>,
}

/// Walks a run of `hops` from the current vertex and emits one traverser per match at the
/// vertex the last hop reaches: every sequence of edges `e1 .. ek` where `ei` leaves the vertex
/// `e(i-1)` reached in the hop's direction with one of its labels, and differs from every
/// earlier `ej` its hop lists in [`GqlChainHop::distinct_from`] (GQL's trail semantics within a
/// `MATCH`, Cypher's relationship uniqueness). With `closed`, only the matches whose last
/// vertex is the start vertex (a cycle closed back to the node the walk started at; the
/// lowering keeps the join `where(P.eq("a"))` after the step, which every such match passes).
///
/// The GQL lowering emits it in place of `out_e(T).as("#1").in_v()...out_e(T)
/// .where(P.neq("#1")).in_v()` when no node between the hops is read or filtered and no edge
/// is read but by these trail checks (issue #38): the edges then live in a stack of the walk
/// instead of the traversers' paths, so no traverser is built per intermediate vertex, and
/// each output is an ordinary derived traverser that merges by bulk downstream. The trail
/// checks are exact, never skipped: a 2-cycle or a self-loop can repeat an edge in any directed
/// chain of two or more hops. The matches are exactly those of the hops it replaces, in the
/// same order (edges in adjacency order, depth first).
///
/// A flat map: every output is derived from its input (rule 20: same path, bulk and sack, like
/// `out()`), except under a full path, where the hops' edges and vertices are pushed onto it as
/// the replaced steps would have (see [`GqlChainHop::path_edge`]). `count()` right after it
/// counts the matches without building the traversers (the last hop is only counted). The
/// deadline is ticked once per edge looked at. Access: `Read` on edges and vertices, like the
/// `out()` it stands for. Built only by the GQL lowering; not a DSL step.
#[derive(Clone)]
struct StepGqlChain {
    hops: Arc<[GqlChainHop]>,
    closed: bool,
}

impl fmt::Display for StepGqlChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("gql:chain(")?;
        for (at, hop) in self.hops.iter().enumerate() {
            if at > 0 {
                f.write_str(", ")?;
            }
            let name = if hop.outgoing { "out" } else { "in" };
            write!(f, "{name}({})", display_option_vec_string(&hop.labels))?;
        }
        if self.closed {
            f.write_str(", cycle")?;
        }
        f.write_str(")")
    }
}

/// `gql:chain(hops)` as a step (see [`StepGqlChain`]); `closed`: the last hop must reach the
/// start vertex again. `None` for no hop or more than [`MAX_CHAIN_HOPS`] (the walk keeps its
/// edges in fixed arrays of that size).
pub(crate) fn gql_chain_step<'g, S: GraphStorage + 'g>(
    hops: Vec<GqlChainHop>,
    closed: bool,
) -> Option<GraphStep<'g, S>> {
    if hops.is_empty() || hops.len() > MAX_CHAIN_HOPS {
        return None;
    }
    Some(GraphStep::FlatMap(
        "gql:chain",
        Box::new(StepGqlChain {
            hops: hops.into(),
            closed,
        }),
    ))
}

/// The state of one walk from one start vertex.
struct Walk<'w, S: GraphStorage> {
    hops: &'w [GqlChainHop],
    closed: bool,
    start: S::VertexId,
    storage: &'w S,
    deadline: &'w mut Option<Deadline>,
    /// The edge chosen at each hop so far.
    edges: [Option<S::EdgeId>; MAX_CHAIN_HOPS],
    /// The vertex reached by each hop so far.
    nodes: [Option<S::VertexId>; MAX_CHAIN_HOPS],
}

impl<S: GraphStorage> Walk<'_, S> {
    /// Walks hop `level` from `node`, calling `leaf` with the vertex every match ends on.
    fn walk(
        &mut self,
        level: usize,
        node: S::VertexId,
        leaf: &mut dyn FnMut(&Self, S::VertexId) -> TraverserResult<()>,
    ) -> TraverserResult<()> {
        let Some(hop) = self.hops.get(level) else {
            return Ok(());
        };
        let storage = self.storage;
        if hop.outgoing {
            self.edges_of(level, storage.out_edges(node)?, leaf)
        } else {
            self.edges_of(level, storage.in_edges(node)?, leaf)
        }
    }

    fn edges_of(
        &mut self,
        level: usize,
        edges: impl Iterator<Item = S::EdgeId>,
        leaf: &mut dyn FnMut(&Self, S::VertexId) -> TraverserResult<()>,
    ) -> TraverserResult<()> {
        let Some(hop) = self.hops.get(level) else {
            return Ok(());
        };
        let storage = self.storage;
        let last = level + 1 == self.hops.len();
        for edge in edges {
            tick_deadline(self.deadline)?;
            let Some((from, to)) = storage.edge_endpoints(edge)? else {
                continue;
            };
            if let Some(labels) = &hop.labels {
                let found = storage
                    .edge_label(edge)?
                    .is_some_and(|label| labels.iter().any(|l| l == label));
                if !found {
                    continue;
                }
            }
            if hop
                .distinct_from
                .iter()
                .any(|&earlier| self.edges.get(earlier).copied().flatten() == Some(edge))
            {
                continue;
            }
            let next = if hop.outgoing { to } else { from };
            if last && self.closed && next != self.start {
                continue;
            }
            if let (Some(e), Some(n)) = (self.edges.get_mut(level), self.nodes.get_mut(level)) {
                *e = Some(edge);
                *n = Some(next);
            }
            if last {
                leaf(self, next)?;
            } else {
                self.walk(level + 1, next, leaf)?;
            }
        }
        if let (Some(e), Some(n)) = (self.edges.get_mut(level), self.nodes.get_mut(level)) {
            *e = None;
            *n = None;
        }
        Ok(())
    }
}

/// The vertex a hop starts from, or the error `out()` raises for any other value.
fn start_vertex<S: GraphStorage>(value: &TraverserValue<S>) -> TraverserResult<S::VertexId> {
    match value {
        TraverserValue::Vertex(v) | TraverserValue::VertexProperty(_, v, _) => Ok(*v),
        TraverserValue::Computed(_, Some(v)) => Ok(*v),
        other => Err(Box::new(TraverserError::cast_exception(
            &["vertex", "vertexProperty", "computed (linked to vertex)"],
            other,
        ))),
    }
}

impl<'g, S: GraphStorage + 'g> GraphStepFlatMap<'g, S> for StepGqlChain {
    fn is_adjacency(&self) -> bool {
        true
    }

    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        let start = start_vertex(&source.value)?;
        let full = matches!(context.path_mode, PathMode::Full);
        let paths = &mut context.paths;
        let mut walk = Walk {
            hops: &self.hops,
            closed: self.closed,
            start,
            storage: &*context.storage,
            deadline: &mut context.deadline,
            edges: [None; MAX_CHAIN_HOPS],
            nodes: [None; MAX_CHAIN_HOPS],
        };
        let mut leaf = |walk: &Walk<'_, S>, end: S::VertexId| -> TraverserResult<()> {
            let mut path = source.path;
            if full {
                // The positions the replaced steps recorded: per hop its edge (when its form
                // walked the edge) and every vertex but the last, which the executor appends.
                let last = walk.hops.len().saturating_sub(1);
                for (at, hop) in walk.hops.iter().enumerate() {
                    if let (Some(labels), Some(Some(edge))) = (&hop.path_edge, walk.edges.get(at)) {
                        path = paths.push(path, TraverserValue::Edge(*edge), labels.clone())?;
                    }
                    if at < last
                        && let Some(Some(node)) = walk.nodes.get(at)
                    {
                        path = paths.push(path, TraverserValue::Vertex(*node), None)?;
                    }
                }
            }
            output.push(Traverser::with_parts(
                TraverserValue::Vertex(end),
                path,
                source.bulk,
                source.sack,
            ));
            Ok(())
        };
        walk.walk(0, start, &mut leaf)
    }

    fn count(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
    ) -> TraverserResult<u64> {
        let start = start_vertex(&source.value)?;
        let mut walk = Walk {
            hops: &self.hops,
            closed: self.closed,
            start,
            storage: &*context.storage,
            deadline: &mut context.deadline,
            edges: [None; MAX_CHAIN_HOPS],
            nodes: [None; MAX_CHAIN_HOPS],
        };
        let mut matches = 0u64;
        let mut leaf = |_: &Walk<'_, S>, _: S::VertexId| -> TraverserResult<()> {
            matches = matches.checked_add(1).ok_or_else(|| {
                Box::new(TraverserError::BulkOverflow {
                    step: "gql:chain".to_string(),
                })
            })?;
            Ok(())
        };
        walk.walk(0, start, &mut leaf)?;
        crate::traversal::bulk::mul_bulk(matches, source.bulk, "gql:chain")
    }

    fn clone_box(&self) -> Box<dyn GraphStepFlatMap<'g, S> + 'g> {
        Box::new(self.clone())
    }
}
