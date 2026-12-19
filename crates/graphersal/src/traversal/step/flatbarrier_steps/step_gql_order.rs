//! `gql:order(keys)`: the `ORDER BY` of a GQL query (feature `gql`, internal).

use std::sync::Arc;

use crate::gql::runtime::{
    Binding, OrderValue, RowExpr, SubqueryAnswers, SubqueryHost, compare_order, eval_error,
    history_read, labels_read, source_text,
};
use crate::graph::GraphStorage;
use crate::traversal::optimizer::path_analysis::PathRequirement;
use crate::traversal::step::top_k::TopK;
use crate::traversal::step::{BarrierFeed, TopKBound, charge_held_rows};
use crate::*;

/// One `ORDER BY` item.
pub(crate) struct GqlSortKey<S: GraphStorage> {
    /// The sort expression.
    pub(crate) expr: RowExpr<S>,
    /// `DESC`.
    pub(crate) descending: bool,
}

/// Sorts the whole stream by GQL sort keys, NULL-aware: every row is kept (a missing value is
/// `NULL`, never a dropped row as with `order().by(k)`), `NULL` sorts last ascending and first
/// descending, and values of different kinds follow one fixed order of types
/// (`gql::runtime::compare_order`, Neo4j's global sort order where Graphersal has the type).
/// The keys are evaluated once per traverser, the sort is stable (equal keys keep their input
/// order), and each traverser keeps its bulk, path and sack, as `order()` does.
///
/// The keys read the row map of the preceding `gql:project` (`Binding::Column`) or path labels
/// (`Binding::Label`, declared as the path requirement, rule 13). A flat barrier that passes its
/// input on, so the permission flow and the path analysis treat it like `order()`. A key holding
/// `EXISTS` runs the bodies as the children of a [`SubqueryHost`] (stage 2b), each at most once
/// per row. Built only by the GQL lowering; not a DSL step.
///
/// Bounded by the `SKIP` / `LIMIT` after it (the `top_k` optimizer rule, `top`), it keeps only
/// the rows they take ([`TopK`]: same rows, same order, same ties) and takes its input in pieces
/// ([`GraphStepFlatBarrier::feed`]), so a paged start never holds every row.
struct StepGqlOrder<'g, S: GraphStorage + 'g> {
    query: Arc<str>,
    keys: Arc<[GqlSortKey<S>]>,
    bindings: Arc<[Binding]>,
    labels: Arc<[CompactString]>,
    history: Arc<[CompactString]>,
    /// The subqueries the keys hold.
    host: SubqueryHost<'g, S>,
    /// The bound of the slice after it, see [`TopKBound`].
    top: Option<TopKBound>,
}

impl<'g, S: GraphStorage + 'g> Clone for StepGqlOrder<'g, S> {
    fn clone(&self) -> Self {
        Self {
            query: Arc::clone(&self.query),
            keys: Arc::clone(&self.keys),
            bindings: Arc::clone(&self.bindings),
            labels: Arc::clone(&self.labels),
            history: Arc::clone(&self.history),
            host: self.host.clone(),
            top: self.top,
        }
    }
}

impl<'g, S: GraphStorage + 'g> fmt::Display for StepGqlOrder<'g, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<String> = self
            .keys
            .iter()
            .map(|key| {
                let text = source_text(&self.query, &key.expr);
                if key.descending {
                    format!("{text} DESC")
                } else {
                    text.to_string()
                }
            })
            .collect();
        write!(
            f,
            "gql:order({})",
            crate::value::literal::rhai_strings(&keys)
        )?;
        match &self.top {
            Some(top) => f.write_str(&top.render()),
            None => Ok(()),
        }
    }
}

impl<'g, S: GraphStorage + 'g> StepGqlOrder<'g, S> {
    fn new(
        query: Arc<str>,
        keys: Vec<GqlSortKey<S>>,
        bindings: Arc<[Binding]>,
        host: SubqueryHost<'g, S>,
    ) -> Self {
        let labels = labels_read(keys.iter().map(|key| &key.expr), &bindings).into();
        let history = history_read(keys.iter().map(|key| &key.expr), &bindings).into();
        Self {
            query,
            keys: keys.into(),
            bindings,
            labels,
            history,
            host,
            top: None,
        }
    }

    /// The sort keys of `traverser` into `values` (cleared first).
    fn keys_into(
        &self,
        context: &mut TraverserContext<'_, S>,
        traverser: &Traverser<S>,
        values: &mut Vec<OrderValue>,
    ) -> TraverserResult<()> {
        values.clear();
        let mut answers = SubqueryAnswers::default();
        for key in self.keys.iter() {
            // A limit error the row kept (a refused `Env::reserve`) wins over the evaluator's
            // fallback error (`SubqueryHost::evaluate`).
            let value =
                self.host
                    .evaluate(context, traverser, &self.bindings, &mut answers, |row| {
                        key.expr.eval(row).map(|value| OrderValue::of(value, row))
                    })?;
            values.push(value.map_err(|error| Box::new(eval_error(&self.query, error)))?);
        }
        Ok(())
    }

    /// The order of two rows' keys: key by key, `DESC` reversed, the first difference wins.
    fn compare(&self, a: &[OrderValue], b: &[OrderValue]) -> std::cmp::Ordering {
        for ((a, b), key) in a.iter().zip(b).zip(self.keys.iter()) {
            let order = compare_order(a, b);
            let order = if key.descending {
                order.reverse()
            } else {
                order
            };
            if order != std::cmp::Ordering::Equal {
                return order;
            }
        }
        std::cmp::Ordering::Equal
    }
}

/// The bounded `gql:order` fed in pieces: the best rows so far ([`TopK`]) and one reused key
/// buffer, so a row that does not enter keeps nothing.
struct GqlOrderTopK<'s, 'g, S: GraphStorage + 'g> {
    step: &'s StepGqlOrder<'g, S>,
    top: TopK<Vec<OrderValue>, S>,
    values: Vec<OrderValue>,
    /// What the kept rows charged to the run's estimated memory (released by `finish`).
    charged: u64,
}

impl<'s, 'g, S: GraphStorage + 'g> BarrierFeed<'g, S> for GqlOrderTopK<'s, 'g, S> {
    fn add(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        let step = self.step;
        let compare = |a: &Vec<OrderValue>, b: &Vec<OrderValue>| step.compare(a, b);
        for traverser in source {
            context.tick()?;
            step.keys_into(context, &traverser, &mut self.values)?;
            if self.top.admits(&self.values, &compare) {
                let values =
                    std::mem::replace(&mut self.values, Vec::with_capacity(step.keys.len()));
                self.top.push(values, traverser, &compare);
            }
        }
        // The kept rows are held until the end: charged, then checked with everything else the
        // run holds. A row is charged as the stream buffer of the full sort charges it (its
        // traverser; the keys are not counted there either), so a bounded sort never needs more
        // of `traversal.max_materialized_bytes` than the full sort of the same rows.
        let row = std::mem::size_of::<Traverser<S>>();
        let held = (self.top.len() as u64).saturating_mul(row as u64);
        if held > self.charged {
            context.memory.charge(held - self.charged);
            self.charged = held;
        }
        context.check_memory_boundary()
    }

    fn finish(
        self: Box<Self>,
        context: &mut TraverserContext<'_, S>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>> {
        let step = self.step;
        let compare = |a: &Vec<OrderValue>, b: &Vec<OrderValue>| step.compare(a, b);
        context.memory.release(self.charged);
        let sorted = self.top.into_sorted(&compare);
        context.check_deadline()?;
        Ok(Some(sorted))
    }
}

/// The unbounded `gql:order` fed in pieces: every row with its keys (in one flat buffer, row `i`
/// owns the `width` keys from `i * width`, as in [`GraphStepFlatBarrier::process`]), sorted once
/// at `finish` by the same stable sort. The rows are held until then, charged to the run per
/// page.
struct GqlOrderAll<'s, 'g, S: GraphStorage + 'g> {
    step: &'s StepGqlOrder<'g, S>,
    values: Vec<OrderValue>,
    keyed: Vec<(usize, Traverser<S>)>,
    /// Reused key buffer of one row.
    row: Vec<OrderValue>,
    /// What the held rows charged to the run's estimated memory (released by `finish`).
    charged: u64,
    /// The rows the caller expects in all ([`BarrierFeed::expect`]), taken by the first page:
    /// the room is made once (checked) instead of by a move per growth step.
    expected: usize,
}

impl<'s, 'g, S: GraphStorage + 'g> BarrierFeed<'g, S> for GqlOrderAll<'s, 'g, S> {
    fn add(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        let width = self.step.keys.len();
        let room = source.len().max(std::mem::take(&mut self.expected));
        crate::traversal::capacity::grow_held(context, &mut self.keyed, room)?;
        crate::traversal::capacity::grow_held(
            context,
            &mut self.values,
            room.saturating_mul(width),
        )?;
        for traverser in source {
            context.tick()?;
            self.step.keys_into(context, &traverser, &mut self.row)?;
            self.values.append(&mut self.row);
            self.keyed.push((self.keyed.len(), traverser));
        }
        // Charged as the stream buffer of the full sort charges a row (its traverser; the keys
        // are not counted there either).
        charge_held_rows(
            context,
            &mut self.charged,
            self.keyed.len(),
            std::mem::size_of::<Traverser<S>>(),
        )
    }

    fn expect(&mut self, rows: u64) {
        self.expected = usize::try_from(rows).unwrap_or(usize::MAX);
    }

    fn finish(
        mut self: Box<Self>,
        context: &mut TraverserContext<'_, S>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>> {
        context.memory.release(self.charged);
        let width = self.step.keys.len();
        let values = std::mem::take(&mut self.values);
        let row_keys = |row: usize| {
            let start = row.saturating_mul(width);
            values
                .get(start..start.saturating_add(width))
                .unwrap_or(&[])
        };
        let step = self.step;
        self.keyed
            .sort_by(|(a, _), (b, _)| step.compare(row_keys(*a), row_keys(*b)));
        context.check_deadline()?;
        Ok(Some(
            self.keyed
                .into_iter()
                .map(|(_, traverser)| traverser)
                .collect(),
        ))
    }
}

impl<'g, S: GraphStorage + 'g> GraphTraversalSource<'g, S> {
    /// Appends `gql:order(keys)`; see [`StepGqlOrder`].
    #[cfg_attr(not(test), allow(dead_code, reason = "used by the tests"))]
    pub(crate) fn gql_order(
        self,
        query: Arc<str>,
        keys: Vec<GqlSortKey<S>>,
        bindings: Arc<[Binding]>,
    ) -> Self {
        self.push_step(GraphStep::FlatBarrier(
            "gql:order",
            Box::new(StepGqlOrder::new(
                query,
                keys,
                bindings,
                SubqueryHost::default(),
            )),
        ))
    }

    /// Appends `gql:order(keys)` hosting the subqueries `children` (child `i` answers the keys'
    /// subquery `i`); see [`StepGqlOrder`].
    pub(crate) fn gql_order_hosted(
        self,
        query: Arc<str>,
        keys: Vec<GqlSortKey<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self {
        self.push_step(GraphStep::FlatBarrier(
            "gql:order",
            Box::new(StepGqlOrder::new(
                query,
                keys,
                bindings,
                SubqueryHost::new(children),
            )),
        ))
    }
}

impl<'g, S: GraphStorage + 'g> AnonymousTraversal<'g, S> {
    /// Appends `gql:order(keys)` hosting the subqueries `children` (child `i` answers the keys'
    /// subquery `i`); see [`StepGqlOrder`].
    pub(crate) fn gql_order_hosted(
        self,
        query: Arc<str>,
        keys: Vec<GqlSortKey<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self {
        self.push_step(GraphStep::FlatBarrier(
            "gql:order",
            Box::new(StepGqlOrder::new(
                query,
                keys,
                bindings,
                SubqueryHost::new(children),
            )),
        ))
    }
}

impl<'g, S: GraphStorage + 'g> GraphStepFlatBarrier<'g, S> for StepGqlOrder<'g, S> {
    /// Like `order()`, it holds the whole stream with its keys.
    fn materializes(&self) -> bool {
        true
    }

    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>> {
        if self.top.is_some()
            && let Some(mut feed) = self.feed()
        {
            feed.add(context, source)?;
            return feed.finish(context);
        }
        // The sort keys of every row in one flat buffer (row `i` owns the `width` keys from
        // `i * width`), so a row allocates no key vector of its own (rule 4).
        let width = self.keys.len();
        let mut values: Vec<OrderValue> = Vec::with_capacity(source.len().saturating_mul(width));
        let mut keyed: Vec<(usize, Traverser<S>)> = Vec::with_capacity(source.len());
        for (index, traverser) in source.into_iter().enumerate() {
            context.tick()?;
            let mut answers = SubqueryAnswers::default();
            for key in self.keys.iter() {
                // A limit error the row kept (a refused `Env::reserve`) wins over the
                // evaluator's fallback error (`SubqueryHost::evaluate`).
                let value = self.host.evaluate(
                    context,
                    &traverser,
                    &self.bindings,
                    &mut answers,
                    |row| key.expr.eval(row).map(|value| OrderValue::of(value, row)),
                )?;
                values.push(value.map_err(|error| Box::new(eval_error(&self.query, error)))?);
            }
            keyed.push((index, traverser));
        }
        let row_keys = |row: usize| {
            let start = row.saturating_mul(width);
            values
                .get(start..start.saturating_add(width))
                .unwrap_or(&[])
        };
        keyed.sort_by(|(a, _), (b, _)| self.compare(row_keys(*a), row_keys(*b)));
        // The sort itself cannot be interrupted; a budget it used up fails here.
        context.check_deadline()?;
        Ok(Some(
            keyed.into_iter().map(|(_, traverser)| traverser).collect(),
        ))
    }

    /// The step takes its input in pieces: bounded by the slice after it, it holds only the rows
    /// it keeps; unbounded, every row with its keys ([`GqlOrderAll`]).
    fn feed(&self) -> Option<Box<dyn BarrierFeed<'g, S> + '_>> {
        match self.top {
            Some(top) => Some(Box::new(GqlOrderTopK {
                step: self,
                top: TopK::new(top.keep),
                values: Vec::with_capacity(self.keys.len()),
                charged: 0,
            })),
            None => Some(Box::new(GqlOrderAll {
                step: self,
                values: Vec::new(),
                keyed: Vec::new(),
                row: Vec::with_capacity(self.keys.len()),
                charged: 0,
                expected: 0,
            })),
        }
    }

    fn set_top_k(&mut self, bound: TopKBound) -> bool {
        let changes = self.accepts_top_k(bound);
        if changes {
            self.top = Some(bound);
        }
        changes
    }

    fn accepts_top_k(&self, bound: TopKBound) -> bool {
        self.top != Some(bound)
    }

    fn path_requirement(&self) -> PathRequirement {
        PathRequirement::labels(self.labels.iter().cloned())
    }

    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        self.host.children_mut()
    }

    fn analyze_nested_paths(
        &mut self,
        analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &PathRequirement,
    ) -> PathRequirement {
        self.host.analyze_paths(analysis)
    }

    fn history_labels(&self) -> &[CompactString] {
        &self.history
    }

    fn clone_box(&self) -> Box<dyn GraphStepFlatBarrier<'g, S> + 'g> {
        Box::new(self.clone())
    }
}
