//! `gql:distinct()`: the `RETURN DISTINCT` / `WITH DISTINCT` of a GQL query (feature `gql`,
//! internal).

use std::collections::HashSet;

use fnv::FnvBuildHasher;

use crate::gql::aggregate::GroupKey;
use crate::gql::runtime::{GqlElement, Row};
use crate::graph::GraphStorage;
use crate::traversal::step::{BarrierFeed, charge_held_rows};
use crate::*;

/// Keeps the first row of every distinct row map under GQL equality, the equality of grouping
/// (`gql::aggregate::GroupKey`, decision C3): `1` and `1.0` are one value, `NULL` equals `NULL`,
/// lists and paths element-wise, maps in any entry order, elements by identity. Gremlin's
/// `dedup()` keeps `1` and `1.0` apart and stays unchanged.
///
/// It reads the incoming row map of `gql:project` / `gql:aggregate` column by column (a value
/// that is not a row map is one column); the key of a row is built in a reused buffer and
/// stored only for a new row (rule 4). A kept row keeps its value, path and sack and gets bulk 1:
/// it stands for one row, as `dedup()` does (a derived traverser, rule 20). Rows keep their
/// order. A flat barrier that passes its input on, so the permission flow and the path analysis
/// treat it like `dedup()`. It reads no path labels. Built only by the GQL lowering; not a DSL
/// step.
///
/// Generic over the storage only so that a borrow of the step implies `S` outlives it, which the
/// feed it hands out ([`DistinctFeed`]) needs.
struct StepGqlDistinct<S>(std::marker::PhantomData<S>);

impl<S> Clone for StepGqlDistinct<S> {
    fn clone(&self) -> Self {
        Self(std::marker::PhantomData)
    }
}

impl<S> Default for StepGqlDistinct<S> {
    fn default() -> Self {
        Self(std::marker::PhantomData)
    }
}

impl<S> fmt::Display for StepGqlDistinct<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("gql:distinct()")
    }
}

impl<'g, S: GraphStorage + 'g> GraphTraversalSource<'g, S> {
    /// Appends `gql:distinct()`; see [`StepGqlDistinct`].
    pub(crate) fn gql_distinct(self) -> Self {
        self.push_step(GraphStep::FlatBarrier(
            "gql:distinct",
            Box::new(StepGqlDistinct::<S>::default()),
        ))
    }
}

impl<'g, S: GraphStorage + 'g> AnonymousTraversal<'g, S> {
    /// Appends `gql:distinct()`; see [`StepGqlDistinct`].
    pub(crate) fn gql_distinct(self) -> Self {
        self.push_step(GraphStep::FlatBarrier(
            "gql:distinct",
            Box::new(StepGqlDistinct::<S>::default()),
        ))
    }
}

/// The state of `gql:distinct()` over any cut of its input: the keys seen and the kept rows.
struct DistinctFeed<'s, S: GraphStorage> {
    /// Ties the feed's lifetime to the step, as every feed's.
    _step: &'s StepGqlDistinct<S>,
    seen: HashSet<Vec<GroupKey<GqlElement<S>>>, FnvBuildHasher>,
    /// Reused key buffer of one row.
    key: Vec<GroupKey<GqlElement<S>>>,
    output: Vec<Traverser<S>>,
    /// What the kept rows charged to the run's estimated memory (released by `finish`).
    charged: u64,
}

impl<'s, S: GraphStorage> DistinctFeed<'s, S> {
    fn new(step: &'s StepGqlDistinct<S>) -> Self {
        Self {
            _step: step,
            seen: HashSet::default(),
            key: Vec::new(),
            output: Vec::new(),
            charged: 0,
        }
    }
}

impl<S: GraphStorage> DistinctFeed<'_, S> {
    fn add_rows(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        for traverser in source {
            context.tick()?;
            self.key.clear();
            {
                let row = Row::new(context, &traverser, &[]);
                match &traverser.value {
                    TraverserValue::Record { values, .. } => {
                        for value in values {
                            self.key.push(GroupKey(row.value(value)));
                        }
                    }
                    other => self.key.push(GroupKey(row.value(other))),
                }
                row.finish()?;
            }
            if self.seen.contains(self.key.as_slice()) {
                continue;
            }
            self.seen.insert(std::mem::take(&mut self.key));
            self.output.push(Traverser::with_parts(
                traverser.value,
                traverser.path,
                1,
                traverser.sack,
            ));
        }
        Ok(())
    }
}

impl<'g, S: GraphStorage + 'g> BarrierFeed<'g, S> for DistinctFeed<'_, S> {
    fn add(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        // The growth of the key set and of the kept rows is checked before it happens.
        let more = source.len();
        let key = std::mem::size_of::<Vec<GroupKey<GqlElement<S>>>>() + 1;
        // Reserved until the page is added, so threads that grow their sets together count
        // each other's blocks.
        let _seen_room = crate::traversal::capacity::reserve_growth(
            context,
            (self.seen.len(), self.seen.capacity()),
            more,
            key,
        )?;
        let _output_room = crate::traversal::capacity::reserve_growth(
            context,
            (self.output.len(), self.output.capacity()),
            more,
            std::mem::size_of::<Traverser<S>>(),
        )?;
        self.add_rows(context, source)?;
        // The kept rows are held until the end: charged like the stream buffer that would hold
        // them (their keys are not counted, as in the full pass).
        charge_held_rows(
            context,
            &mut self.charged,
            self.output.len(),
            std::mem::size_of::<Traverser<S>>(),
        )
    }

    fn finish(
        self: Box<Self>,
        context: &mut TraverserContext<'_, S>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>> {
        context.memory.release(self.charged);
        Ok(Some(self.output))
    }
}

impl<'g, S: GraphStorage + 'g> GraphStepFlatBarrier<'g, S> for StepGqlDistinct<S> {
    /// Like `dedup()`, it holds the key of every distinct row.
    fn materializes(&self) -> bool {
        true
    }

    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>> {
        let mut feed = DistinctFeed::new(self);
        feed.add_rows(context, source)?;
        Ok(Some(feed.output))
    }

    /// The step keeps the first row of each key, whatever the cut of its input: it holds the
    /// keys and the kept rows, never the source.
    fn feed(&self) -> Option<Box<dyn BarrierFeed<'g, S> + '_>> {
        Some(Box::new(DistinctFeed::<S>::new(self)))
    }

    fn clone_box(&self) -> Box<dyn GraphStepFlatBarrier<'g, S> + 'g> {
        Box::new(self.clone())
    }
}
