//! The degree form of an adjacency step (`out()`, `in()`, `both()`, `out_e()`, `in_e()`,
//! `both_e()`), put in place of the step by the `degree_count` optimizer rule (internal, not a
//! DSL step; book page `optimizer/degree_count.md`).

use crate::graph::GraphStorage;
use crate::*;

/// Emits, per input traverser, the input itself with its bulk multiplied by the number of
/// outputs the wrapped adjacency step would emit for it (the edge count of its labels in its
/// direction, read from the adjacency through the step's own
/// [`GraphStepFlatMap::count`]), and nothing when there are none: `n` edges become one
/// traverser of bulk `n` instead of `n` traversers.
///
/// Only correct before a step that reads nothing of its input but path labels and bulk
/// ([`GraphStepFlatBarrier::ignores_current_object`]: the object and the path position the
/// wrapped step would have produced are never read there), which is what the rule checks. The
/// input's path, sack and value are kept (a derived traverser, rule 20: `extends_path` is
/// `false`, nothing is pushed). A bulk above 1 sets `context.bulk_active` (the bulk invariant
/// of `traversal/bulk.rs`).
///
/// Where a bulk above 1 changes what the stream means (`bulk.one`, a sack merge operator,
/// merging switched off by `bulk.merge` or a writing plan), it runs the wrapped step unchanged.
/// Errors are the wrapped step's (a non-vertex input fails the same way). The deadline is
/// ticked per input only, like the `count()` fast path after an adjacency step.
struct StepDegree<'g, S: GraphStorage + 'g> {
    inner: std::sync::Arc<dyn GraphStepFlatMap<'g, S> + 'g>,
}

impl<'g, S: GraphStorage + 'g> Clone for StepDegree<'g, S> {
    fn clone(&self) -> Self {
        Self {
            inner: std::sync::Arc::clone(&self.inner),
        }
    }
}

impl<'g, S: GraphStorage + 'g> fmt::Display for StepDegree<'g, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} [degree]", self.inner)
    }
}

/// The degree form of the adjacency step `inner` (see [`StepDegree`]), as the step the
/// `degree_count` rule puts in its place.
pub(crate) fn degree_step<'g, S: GraphStorage + 'g>(
    inner: Box<dyn GraphStepFlatMap<'g, S> + 'g>,
) -> GraphStep<'g, S> {
    GraphStep::FlatMap(
        "degree",
        Box::new(StepDegree {
            inner: std::sync::Arc::from(inner),
        }),
    )
}

impl<'g, S: GraphStorage + 'g> GraphStepFlatMap<'g, S> for StepDegree<'g, S> {
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        if context.bulk_one || context.sack_merge.is_some() || !context.bulk_merge {
            return self.inner.process(context, source, output);
        }
        // `count` already multiplies by the input's bulk (checked: `BulkOverflow`).
        let bulk = self.inner.count(context, source.clone())?;
        if bulk == 0 {
            return Ok(());
        }
        if bulk > 1 {
            context.bulk_active = true;
        }
        output.push(Traverser::with_parts(
            source.value,
            source.path,
            bulk,
            source.sack,
        ));
        Ok(())
    }

    fn extends_path(&self) -> bool {
        false
    }

    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        self.inner.property_access(visit);
    }

    fn clone_box(&self) -> Box<dyn GraphStepFlatMap<'g, S> + 'g> {
        Box::new(self.clone())
    }
}
