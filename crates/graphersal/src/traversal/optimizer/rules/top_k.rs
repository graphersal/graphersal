use crate::graph::GraphStorage;
use crate::traversal::optimizer::plan::Plan;
use crate::traversal::optimizer::rule::OptimizationRule;
use crate::traversal::step::{GraphStep, TopKBound, WindowPart};

/// Optimizer rule that bounds a sorting step (`order()`, GQL's `gql:order`) by the run of
/// `limit()`/valid `range()`/`skip()` steps directly after it (its `by()` modulators between
/// them): the slice takes at most `skip + take` units of the sorted stream, so the sort keeps only
/// those ([`GraphStepFlatBarrier::set_top_k`](crate::traversal::step::GraphStepFlatBarrier::set_top_k),
/// a bounded heap instead of a full sort). The slice steps stay and cut as before, so the answer,
/// step ids and the profile counts of the other steps are unchanged; the sorting step renders
/// ` [top k]`.
///
/// Only at the top level of a query (decision 2026-12-03, perf wave 3 E1): a sort inside a child
/// traversal (`local()`, `by(__..)`, a GQL `CALL { }` body) is left as it is. A slice with an
/// unbounded tail (`skip(n)` alone, `range(low, -1)`), an invalid `range()` (it must still fail
/// when it runs) and `Order.shuffle` are never bounded.
#[derive(Default)]
pub(crate) struct TopKRule;

impl TopKRule {
    pub fn new() -> Self {
        Self
    }
}

impl<'g, S: GraphStorage + 'g> OptimizationRule<'g, S> for TopKRule {
    fn name(&self) -> &'static str {
        "top_k"
    }

    fn apply(&self, steps: &mut Plan<'g, S>) -> bool {
        if steps.nested() {
            return false;
        }
        let mut modified = false;
        for index in 0..steps.len() {
            if !matches!(&steps[index], GraphStep::FlatBarrier(_, _)) {
                continue;
            }
            let mut next = index + 1;
            while next < steps.len() && matches!(&steps[next], GraphStep::Modulator(_, _)) {
                next += 1;
            }
            let parts: Vec<WindowPart> = (next..steps.len())
                .map_while(|at| match &steps[at] {
                    GraphStep::FlatBarrier(_, step) => step.source_window_part(),
                    _ => None,
                })
                .collect();
            let Some(bound) = TopKBound::of(&parts) else {
                continue;
            };
            // Checked first: `step_mut` records a rewrite of the level.
            let changes = match &steps[index] {
                GraphStep::FlatBarrier(_, step) => step.accepts_top_k(bound),
                _ => false,
            };
            if !changes {
                continue;
            }
            if let GraphStep::FlatBarrier(_, step) = steps.step_mut(index) {
                modified |= step.set_top_k(bound);
            }
        }
        modified
    }
}
