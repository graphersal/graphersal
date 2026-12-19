//! The lowered query kept with its plan (perf wave 3 E3, roadmap D.3): a [`Template`] is the
//! lowering of a prepared query with every `$name` a slot ([`crate::gql::template`]), kept in
//! the per-thread cache next to the plan it was lowered from; a call whose values pass the
//! template's conditions only instantiates it (the slots filled with its values), with no
//! lowering.
//!
//! The cache is per thread and holds no storage type: a template is lowered over
//! [`TraversalGraph`] (the lowering never reads the storage, `S` only types the element values
//! of the evaluator) and instantiated over the storage of each call, which copies it.

use std::sync::Arc;

use super::{
    AggregateCall, Bodies, CallQuery, GqlAggregateColumn, GqlColumn, GqlDeleteTarget,
    GqlInsertProperty, GqlLookup, GqlSetItem, GqlSortKey, Hop, Instr, Lowered, PValue, PushSlot,
    Upsert, pushed_predicate,
};
use crate::gql::eval::Compiled;
use crate::gql::template::{Binder, Condition, Guard, Test, Unbound, parameter};
use crate::graph::{GraphStorage, TraversalGraph};
use crate::traversal::workload_key::{KeyMemo, ValueClass, WorkloadKey};
use crate::value::predicate::P;
use crate::{CompactString, ElementProperty};

/// Starts a template lowering on this thread ([`crate::gql::template::record`]): every
/// `$name` the lowering compiles becomes a slot, every value it reads a condition.
pub(super) fn record_lowering() -> Guard {
    crate::gql::template::record()
}

/// A lowered query with its parameter slots, and the tests the values of a call must pass for
/// it to be that call's lowering.
pub(crate) struct Template {
    /// The lowering, every slot holding `NULL` (not the values it was lowered with).
    lowered: Lowered<TraversalGraph>,
    /// What the lowering read of the values (each must hold for a call).
    conditions: Vec<Condition>,
    /// The query-statistics keys of its runs (roadmap D.4, `traversal::workload_key`).
    keys: Arc<KeyMemo>,
}

impl Template {
    /// The template of `lowered` (a template lowering over the values of one call, which it
    /// does not keep) under `conditions`; `None` when it cannot be kept (it holds what a
    /// template cannot instantiate).
    pub(super) fn keep(
        lowered: &Lowered<TraversalGraph>,
        conditions: Vec<Condition>,
    ) -> Option<Template> {
        Some(Template {
            lowered: lowered.instantiate(&Binder::empty()).ok()?,
            conditions,
            keys: Arc::default(),
        })
    }

    /// The query-statistics key memo for a call with `params`, with the kinds of the values of
    /// its pushed slots (the `has()` of a [`Test::Pushable`] that fits); `None` when one of
    /// them is of a kind that keeps no key.
    pub(super) fn workload_key(
        &self,
        params: &[(CompactString, ElementProperty)],
    ) -> Option<WorkloadKey> {
        let mut values = Vec::new();
        for condition in &self.conditions {
            if let Test::Pushable { op, fits: true } = condition.test {
                let value = parameter(params, &condition.name)?;
                values.push(ValueClass::of(&pushed_predicate(op, value)?)?);
            }
        }
        Some(WorkloadKey::new(Arc::clone(&self.keys), values))
    }

    /// Whether the call's `params` pass every condition.
    pub(crate) fn holds(&self, params: &[(CompactString, ElementProperty)]) -> bool {
        self.conditions.iter().all(|c| c.holds(params))
    }

    /// The lowering of a call with `params` (which pass [`Self::holds`]) over the storage `S`.
    pub(super) fn instantiate<S: GraphStorage>(
        &self,
        params: &[(CompactString, ElementProperty)],
    ) -> Result<Lowered<S>, Unbound> {
        self.lowered.instantiate(&Binder::new(params))
    }

    /// The conditions as text (tests).
    #[cfg(test)]
    pub(crate) fn conditions(&self) -> Vec<String> {
        self.conditions
            .iter()
            .map(|c| format!("{}: {:?}", c.name, c.test))
            .collect()
    }
}

impl<S: GraphStorage> Lowered<S> {
    /// This lowering over the storage `T`, its slots filled from `binder`.
    pub(super) fn instantiate<T: GraphStorage>(
        &self,
        binder: &Binder<'_>,
    ) -> Result<Lowered<T>, Unbound> {
        Ok(Lowered {
            query: Arc::clone(&self.query),
            instrs: instrs(&self.instrs, binder)?,
            labels: Arc::clone(&self.labels),
            labelled: Arc::clone(&self.labelled),
            columns: Arc::clone(&self.columns),
            row_labels: Arc::clone(&self.row_labels),
            rows_labelled: Arc::clone(&self.rows_labelled),
            ordered: Arc::clone(&self.ordered),
            items: Arc::clone(&self.items),
            groups: Arc::clone(&self.groups),
            part_labels: Arc::clone(&self.part_labels),
            inner_labels: Arc::clone(&self.inner_labels),
            paths: Arc::clone(&self.paths),
            created_paths: Arc::clone(&self.created_paths),
            writes: self.writes,
            result_columns: Arc::clone(&self.result_columns),
        })
    }
}

fn expr<S: GraphStorage, T: GraphStorage>(
    expr: &Compiled<crate::gql::runtime::GqlElement<S>>,
    binder: &Binder<'_>,
) -> Result<Compiled<crate::gql::runtime::GqlElement<T>>, Unbound> {
    expr.instantiate(binder)
}

/// `f` of every item of `items`, into a vector of their exact number (a collected `Result`
/// knows no size and would grow the vector, moving its items, as it goes).
fn each<A, B>(items: &[A], mut f: impl FnMut(&A) -> Result<B, Unbound>) -> Result<Vec<B>, Unbound> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(f(item)?);
    }
    Ok(out)
}

fn instrs<S: GraphStorage, T: GraphStorage>(
    instrs: &[Instr<S>],
    binder: &Binder<'_>,
) -> Result<Vec<Instr<T>>, Unbound> {
    each(instrs, |instr| instr.instantiate(binder))
}

fn bodies<S: GraphStorage, T: GraphStorage>(
    bodies: &Bodies<S>,
    binder: &Binder<'_>,
) -> Result<Bodies<T>, Unbound> {
    each(bodies, |body| instrs(body, binder))
}

fn columns<S: GraphStorage, T: GraphStorage>(
    columns: &[GqlColumn<S>],
    binder: &Binder<'_>,
) -> Result<Vec<GqlColumn<T>>, Unbound> {
    each(columns, |column| {
        Ok(GqlColumn {
            name: column.name.clone(),
            expr: expr(&column.expr, binder)?,
        })
    })
}

fn properties<S: GraphStorage, T: GraphStorage>(
    properties: &[GqlInsertProperty<S>],
    binder: &Binder<'_>,
) -> Result<Vec<GqlInsertProperty<T>>, Unbound> {
    each(properties, |property| {
        Ok(GqlInsertProperty {
            key: property.key.clone(),
            value: expr(&property.value, binder)?,
        })
    })
}

fn set_items<S: GraphStorage, T: GraphStorage>(
    items: &[GqlSetItem<S>],
    binder: &Binder<'_>,
) -> Result<Vec<GqlSetItem<T>>, Unbound> {
    items
        .iter()
        .map(|item| {
            Ok(match item {
                GqlSetItem::Property {
                    target,
                    key,
                    value,
                    span,
                } => GqlSetItem::Property {
                    target: target.clone(),
                    key: key.clone(),
                    value: expr(value, binder)?,
                    span: *span,
                },
                GqlSetItem::Replace {
                    target,
                    value,
                    span,
                } => GqlSetItem::Replace {
                    target: target.clone(),
                    value: expr(value, binder)?,
                    span: *span,
                },
                GqlSetItem::Merge {
                    target,
                    value,
                    span,
                } => GqlSetItem::Merge {
                    target: target.clone(),
                    value: expr(value, binder)?,
                    span: *span,
                },
                GqlSetItem::Labels {
                    target,
                    labels,
                    span,
                } => GqlSetItem::Labels {
                    target: target.clone(),
                    labels: labels.clone(),
                    span: *span,
                },
            })
        })
        .collect()
}

/// The predicate of a pushed comparison: made again from the call's value for a slot (the
/// template's conditions passed, so it fits), a placeholder in the template as kept.
fn pushed(
    predicate: &P<PValue>,
    slot: &Option<PushSlot>,
    binder: &Binder<'_>,
) -> Result<P<PValue>, Unbound> {
    match slot {
        None => Ok(predicate.clone()),
        Some(_) if binder.is_empty() => Ok(P::Eq(PValue::Null)),
        Some(slot) => pushed_predicate(slot.op, &binder.value(&slot.name)?).ok_or(Unbound),
    }
}

/// The id of a point lookup: the call's string value for a slot, a placeholder in the
/// template as kept.
fn point_id(
    id: &str,
    slot: &Option<CompactString>,
    binder: &Binder<'_>,
) -> Result<String, Unbound> {
    match slot {
        None => Ok(id.to_string()),
        Some(_) if binder.is_empty() => Ok(String::new()),
        Some(name) => match binder.value(name)? {
            ElementProperty::String(id) => Ok(id.to_string()),
            _ => Err(Unbound),
        },
    }
}

impl<S: GraphStorage> Instr<S> {
    fn instantiate<T: GraphStorage>(&self, binder: &Binder<'_>) -> Result<Instr<T>, Unbound> {
        Ok(match self {
            Instr::Scan => Instr::Scan,
            Instr::Lookup { lookup, site } => Instr::Lookup {
                lookup: GqlLookup {
                    pattern: lookup.pattern.clone(),
                    equality: lookup.equality.clone(),
                    value: expr(&lookup.value, binder)?,
                    key: lookup.key.clone(),
                    labels: lookup.labels.clone(),
                    indexed: lookup.indexed,
                    any_label: lookup.any_label,
                },
                site: *site,
            },
            Instr::Unit => Instr::Unit,
            Instr::HasLabel(labels) => Instr::HasLabel(labels.clone()),
            Instr::HasId(id, slot) => Instr::HasId(point_id(id, slot, binder)?, slot.clone()),
            Instr::HasIds(ids) => Instr::HasIds(ids.clone()),
            Instr::Has(key, predicate, slot) => {
                Instr::Has(key.clone(), pushed(predicate, slot, binder)?, slot.clone())
            }
            Instr::Filter {
                condition,
                site,
                subqueries,
            } => Instr::Filter {
                condition: expr(condition, binder)?,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::RowCheck(check, site) => Instr::RowCheck(expr(check, binder)?, *site),
            Instr::Label(id) => Instr::Label(*id),
            Instr::RowLabel(segment) => Instr::RowLabel(*segment),
            Instr::For {
                list,
                site,
                variable,
                ordinal,
                subqueries,
            } => Instr::For {
                list: expr(list, binder)?,
                site: *site,
                variable: variable.clone(),
                ordinal: ordinal.clone(),
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::Project {
                columns: projected,
                site,
                subqueries,
                returning,
            } => Instr::Project {
                columns: columns(projected, binder)?,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
                returning: *returning,
            },
            Instr::Aggregate {
                columns: aggregated,
                calls,
                site,
                subqueries,
                returning,
                counting,
            } => Instr::Aggregate {
                columns: aggregated
                    .iter()
                    .map(|column| {
                        Ok(GqlAggregateColumn {
                            name: column.name.clone(),
                            expr: expr(&column.expr, binder)?,
                            key: column.key,
                        })
                    })
                    .collect::<Result<_, _>>()?,
                calls: calls
                    .iter()
                    .map(|call| {
                        Ok(AggregateCall {
                            aggregate: call.aggregate,
                            distinct: call.distinct,
                            argument: call
                                .argument
                                .as_ref()
                                .map(|argument| argument.instantiate(binder))
                                .transpose()?,
                            percentile: call
                                .percentile
                                .as_ref()
                                .map(|percentile| percentile.instantiate(binder))
                                .transpose()?,
                            span: call.span,
                        })
                    })
                    .collect::<Result<_, _>>()?,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
                returning: *returning,
                counting: counting
                    .as_ref()
                    .map(|counting| columns(counting, binder))
                    .transpose()?,
            },
            Instr::Distinct => Instr::Distinct,
            Instr::Order {
                keys,
                columns,
                site,
                subqueries,
            } => Instr::Order {
                keys: keys
                    .iter()
                    .map(|key| {
                        Ok(GqlSortKey {
                            expr: expr(&key.expr, binder)?,
                            descending: key.descending,
                        })
                    })
                    .collect::<Result<_, _>>()?,
                columns: *columns,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::Skip(count) => Instr::Skip(*count),
            Instr::Limit(count) => Instr::Limit(*count),
            Instr::Hop(hop) => Instr::Hop(Hop {
                from: hop.from,
                direction: hop.direction,
                labels: hop.labels.clone(),
                steps: instrs(&hop.steps, binder)?,
                quantifier: hop.quantifier,
                inner: hop.inner,
                search: hop.search.clone(),
            }),
            Instr::Chain {
                hops,
                closed,
                original,
            } => Instr::Chain {
                hops: hops.clone(),
                closed: *closed,
                original: instrs(original, binder)?,
            },
            Instr::Repeat { body, quantifier } => Instr::Repeat {
                body: instrs(body, binder)?,
                quantifier: *quantifier,
            },
            Instr::Select(id) => Instr::Select(*id),
            Instr::Bind {
                id,
                site,
                name,
                kind,
                check,
            } => Instr::Bind {
                id: *id,
                site: *site,
                name: name.clone(),
                kind: *kind,
                check: check.clone(),
            },
            Instr::Same(id) => Instr::Same(*id),
            Instr::Differs(id) => Instr::Differs(*id),
            Instr::Trail(ids) => Instr::Trail(ids.clone()),
            Instr::PartLabel(segment) => Instr::PartLabel(*segment),
            Instr::Merge { direction, labels } => Instr::Merge {
                direction: *direction,
                labels: labels.clone(),
            },
            Instr::Optional(part) => Instr::Optional(instrs(part, binder)?),
            Instr::Union(operands) => Instr::Union(
                operands
                    .iter()
                    .map(|operand| instrs(operand, binder))
                    .collect::<Result<_, _>>()?,
            ),
            Instr::Call(body) => Instr::Call(instrs(body, binder)?),
            // A query calling a saved query is never prepared ahead (`cache` module docs).
            Instr::CallQuery(call) => {
                let _: &CallQuery<S> = call;
                return Err(Unbound);
            }
            Instr::Exists { negated, body } => Instr::Exists {
                negated: *negated,
                body: instrs(body, binder)?,
            },
            Instr::Value {
                expr: value,
                site,
                subqueries,
            } => Instr::Value {
                expr: expr(value, binder)?,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::Count => Instr::Count,
            Instr::CountRow {
                columns: counted,
                returning,
            } => Instr::CountRow {
                columns: columns(counted, binder)?,
                returning: *returning,
            },
            Instr::Collect(value) => Instr::Collect(expr(value, binder)?),
            Instr::InsertNode {
                labels,
                properties: values,
                site,
                subqueries,
            } => Instr::InsertNode {
                labels: labels.clone(),
                properties: properties(values, binder)?,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::InsertEdge {
                label,
                from,
                to,
                properties: values,
                site,
                subqueries,
            } => Instr::InsertEdge {
                label: label.clone(),
                from: from.clone(),
                to: to.clone(),
                properties: properties(values, binder)?,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::Set {
                items,
                targets,
                site,
                subqueries,
            } => Instr::Set {
                items: set_items(items, binder)?,
                targets: targets.clone(),
                site: *site,
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::Remove {
                items,
                targets,
                site,
            } => Instr::Remove {
                items: items.clone(),
                targets: targets.clone(),
                site: *site,
            },
            Instr::Delete {
                keyword,
                detach,
                targets,
                site,
                subqueries,
            } => Instr::Delete {
                keyword: *keyword,
                detach: *detach,
                targets: targets
                    .iter()
                    .map(|target| {
                        Ok(GqlDeleteTarget {
                            value: expr(&target.value, binder)?,
                            element: target.element,
                            labels: target.labels.clone(),
                        })
                    })
                    .collect::<Result<_, _>>()?,
                site: *site,
                subqueries: bodies(subqueries, binder)?,
            },
            Instr::Upsert(upsert) => Instr::Upsert(Box::new(Upsert {
                matcher: instrs(&upsert.matcher, binder)?,
                creator: instrs(&upsert.creator, binder)?,
                checks: properties(&upsert.checks, binder)?,
                site: upsert.site,
                on_create: set_items(&upsert.on_create, binder)?,
                on_create_targets: upsert.on_create_targets.clone(),
                on_match: set_items(&upsert.on_match, binder)?,
                on_match_targets: upsert.on_match_targets.clone(),
                record: upsert.record,
                subqueries: bodies(&upsert.subqueries, binder)?,
                pattern: upsert.pattern,
                create_labels: upsert.create_labels.clone(),
            })),
            Instr::Discard => Instr::Discard,
        })
    }
}
