use super::numeric::{handle_key_cache, resolve_number};
use crate::graph::GraphStorage;
use crate::traversal::step::{BarrierFeed, charge_held_rows};
use crate::*;

#[derive(Default, Clone)]
struct StepMedian {}

impl fmt::Display for StepMedian {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "median()")
    }
}

impl<'g, S: GraphStorage + 'g> GraphTraversalSource<'g, S> {
    /// Yields the median of the numbers in the stream.
    pub fn median(self) -> Self {
        self.push_step(GraphStep::Barrier(
            "median",
            Box::new(StepMedian::default()),
        ))
    }
}

impl __ {
    /// Yields the median of the numbers in the stream. Starts an anonymous traversal
    /// (`__.median()`).
    pub fn median<'g, S: GraphStorage + 'g>() -> AnonymousTraversal<'g, S> {
        AnonymousTraversal::new().median()
    }
}

impl<'g, S: GraphStorage + 'g> AnonymousTraversal<'g, S> {
    /// Yields the median of the numbers in the stream.
    pub fn median(self) -> Self {
        let step = GraphStep::Barrier("median", Box::new(StepMedian::default()));
        self.push_step(step)
    }
}

/// The weighted median of `values` (each `(value, bulk)` counting `bulk` times, without
/// expanding the copies; `total` the sum of the bulks), `None` for no values. Sorts `values`.
fn weighted_median(values: &mut [(f64, u64)], total: u64) -> Option<f64> {
    // Matches `sum()`/`mean()`/`min()`/`max()`: nothing on an empty (or all-null) numeric
    // stream, not an error.
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.0.total_cmp(&b.0));
    let values = &*values;
    // The value at position `index` of the sorted, conceptually expanded list.
    let at = |index: u64| -> f64 {
        let mut seen: u64 = 0;
        for (value, bulk) in values {
            seen += bulk;
            if index < seen {
                return *value;
            }
        }
        values.last().map_or(0.0, |(value, _)| *value)
    };
    Some(if total.is_multiple_of(2) {
        (at(total / 2 - 1) + at(total / 2)) / 2_f64
    } else {
        at((total - 1) / 2)
    })
}

/// `median()` fed page by page (`GraphStepBarrier::feed`): the `(value, bulk)` pairs of `process`
/// (held until `finish`, charged per page), sorted once at the end.
struct MedianFeed {
    values: Vec<(f64, u64)>,
    total: u64,
    keys: crate::value::property_map::KeyPositionCache,
    charged: u64,
}

impl<'g, S: GraphStorage + 'g> BarrierFeed<'g, S> for MedianFeed {
    fn add(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        crate::traversal::capacity::grow_held(context, &mut self.values, source.len())?;
        for traverser in source {
            let bulk = traverser.bulk;
            if let Some((number, _)) = resolve_number(context, traverser, &mut self.keys)? {
                self.total = self.total.checked_add(bulk).ok_or_else(|| {
                    Box::new(TraverserError::BulkOverflow {
                        step: "median".to_string(),
                    })
                })?;
                self.values.push((number.as_f64(), bulk));
            }
        }
        charge_held_rows(
            context,
            &mut self.charged,
            self.values.len(),
            std::mem::size_of::<(f64, u64)>(),
        )
    }

    fn finish(
        mut self: Box<Self>,
        context: &mut TraverserContext<'_, S>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>> {
        context.memory.release(self.charged);
        Ok(Some(
            weighted_median(&mut self.values, self.total)
                .map(|median| {
                    Traverser::start(
                        context,
                        TraverserValue::Computed(ElementProperty::Number(median.into()), None),
                    )
                })
                .into_iter()
                .collect(),
        ))
    }
}

impl<'g, S: GraphStorage + 'g> GraphStepBarrier<'g, S> for StepMedian {
    /// Builds an aggregation/materialization buffer (D3 of the memory-inspection spec) — reported
    /// to `.profile()` as a non-zero `bytes_materialized`.
    fn materializes(&self) -> bool {
        true
    }

    #[inline]
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<Option<Traverser<S>>> {
        // Weighted median: each value counts `bulk` times, without expanding the copies.
        let mut values: Vec<(f64, u64)> = Vec::with_capacity(source.len());
        let mut total: u64 = 0;
        let mut keys = handle_key_cache();
        for traverser in source.into_iter() {
            let bulk = traverser.bulk;
            if let Some((number, _)) = resolve_number(context, traverser, &mut keys)? {
                total = total.checked_add(bulk).ok_or_else(|| {
                    Box::new(TraverserError::BulkOverflow {
                        step: "median".to_string(),
                    })
                })?;
                values.push((number.as_f64(), bulk));
            }
        }
        let Some(median) = weighted_median(&mut values, total) else {
            return Ok(None);
        };
        Ok(Some(Traverser::start(
            context,
            TraverserValue::Computed(ElementProperty::Number(median.into()), None),
        )))
    }

    fn feed(&self) -> Option<Box<dyn BarrierFeed<'g, S> + 'g>> {
        Some(Box::new(MedianFeed {
            values: Vec::new(),
            total: 0,
            keys: handle_key_cache(),
            charged: 0,
        }))
    }

    fn clone_box(&self) -> Box<dyn GraphStepBarrier<'g, S> + 'g> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Consistent with `sum()`/`mean()`/`min()`/`max()`: an empty (or all-null) numeric stream
    /// emits nothing at all, not an error. `median()` is not itself a TinkerPop step, but it
    /// shares `numeric.rs`'s accumulator and is kept consistent with its siblings' seedless
    /// empty-input behavior.
    #[cfg(feature = "script")]
    #[test]
    fn empty_input_emits_nothing() {
        test_dual!(
            graph: GraphSource::tinkerpop_modern(),
            rust: |g| g.v(None).has_label("nope").values("age").median().to_list(),
            rhai: [
                r#"g.V().hasLabel("nope").values("age").median()"#,
                r#"g.v().has_label("nope").values("age").median()"#,
            ],
            assert: |res| assert!(res.is_empty()),
        );
    }

    #[cfg(feature = "script")]
    #[test]
    fn v() {
        test_dual!(
            graph: GraphSource::tinkerpop_modern(),
            rust: |g| g.v(None).values("age").median().to_list(),
            rhai: [
                r#"g.V().values("age").median()"#,
                r#"g.v().values("age").median()"#,
            ],
            assert: |res| assert_eq!(res[0].as_f64(), Some(30.5_f64)),
        );
    }

    #[cfg(feature = "script")]
    #[test]
    fn where_() {
        test_dual!(
            graph: GraphSource::tinkerpop_modern(),
            rust: |g| g.v(None).values("age").where_t(__::median()).count().to_list(),
            rhai: [
                r#"g.V().values("age").where(__.median()).count()"#,
                r#"g.v().values("age").where(__.median()).count()"#,
            ],
            assert: |res| assert_eq!(res[0].as_i64(), Some(4)),
        );
    }

    #[cfg(feature = "script")]
    #[test]
    fn where_inner() {
        test_dual!(
            graph: GraphSource::tinkerpop_modern(),
            rust: |g| g.v(None).where_t(__::values("age").median()).count().to_list(),
            rhai: [
                r#"g.V().where(__.values("age").median()).count()"#,
                r#"g.v().where(__.values("age").median()).count()"#,
            ],
            assert: |res| assert_eq!(res[0].as_i64(), Some(4)),
        );
    }

    #[cfg(feature = "script")]
    #[test]
    fn e() {
        test_dual!(
            graph: GraphSource::tinkerpop_modern(),
            rust: |g| g.e(None).values("weight").median().to_list(),
            rhai: [
                r#"g.E().values("weight").median()"#,
                r#"g.e().values("weight").median()"#,
            ],
            assert: |res| assert_eq!(res[0].as_f64(), Some(0.45_f64)),
        );
    }

    #[test]
    fn profile() {
        let graph = GraphSource::tinkerpop_modern();
        let g_lock = graph.read();
        let g = g_lock.traversal();
        let result = g.e(None).values("weight").median().profile().unwrap();
        assert!(result.to_string().contains("median("));
    }
}
