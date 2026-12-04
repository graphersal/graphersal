use crate::graph::GraphStorage;
use crate::traversal::optimizer::plan::Plan;
use crate::traversal::optimizer::rule::OptimizationRule;
use crate::traversal::step::GraphStep;
use crate::traversal::step::flatmap_steps::step_degree::degree_step;

/// Optimizer rule `degree_count`: an adjacency step (`out()`, `in()`, `both()`, `out_e()`,
/// `in_e()`, `both_e()`, with or without edge labels) directly followed by a reducing step that
/// reads nothing of its input but path labels and bulk
/// ([`GraphStepFlatBarrier::ignores_current_object`](crate::traversal::step::GraphStepFlatBarrier::ignores_current_object):
/// a GQL `gql:aggregate` whose keys and aggregates read only pattern variables) becomes the
/// step's degree form ([`degree_step`]): the input traverser with the number of edges as its
/// bulk, instead of one traverser per edge. `MATCH (p:Person)-[:KNOWS]->() RETURN p.id,
/// count(*)` groups one row per person (bulk = its out-degree) instead of one per edge.
///
/// The results are the same: the reducing step counts bulk as rows, the rows of one input were
/// consecutive anyway (so the groups form in the same order), and an input without edges still
/// gives no row. Every level, nested ones included: the rewrite is local to the two steps.
/// Rendered `out("KNOWS") [degree]`.
#[derive(Default)]
pub(crate) struct DegreeCountRule;

impl DegreeCountRule {
    pub fn new() -> Self {
        Self
    }
}

/// Whether `step` is one of the adjacency steps whose `count()` is its edge count.
fn is_counted_adjacency<S: GraphStorage>(step: &GraphStep<'_, S>) -> bool {
    matches!(
        step,
        GraphStep::FlatMap("out" | "in" | "both" | "out_e" | "in_e" | "both_e", _)
    )
}

impl<'g, S: GraphStorage + 'g> OptimizationRule<'g, S> for DegreeCountRule {
    fn name(&self) -> &'static str {
        "degree_count"
    }

    fn apply(&self, plan: &mut Plan<'g, S>) -> bool {
        let mut modified = false;
        let mut at = 0;
        while at + 1 < plan.len() {
            let reads_only_labels = match &plan[at + 1] {
                GraphStep::FlatBarrier(_, next) => next.ignores_current_object(),
                _ => false,
            };
            if reads_only_labels && is_counted_adjacency(&plan[at]) {
                let (step, origin) = plan.take_step(at);
                if let GraphStep::FlatMap(_, inner) = step {
                    plan.insert_steps(at, vec![degree_step(inner)], &origin);
                    modified = true;
                }
            }
            at += 1;
        }
        modified
    }
}
