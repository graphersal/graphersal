//! Instantiating a compiled expression of a template (perf wave 3 E3, [`crate::gql::template`]):
//! the same tree over another element type, each parameter slot filled with the call's value.

use super::{
    Case, Compiled, Comprehension, Form, Link, LinkOp, Node, ParamSlot, Projection, ProjectionPart,
    RegexCache, RegexLink, Value,
};
use crate::ElementProperty;
use crate::gql::template::{Binder, Unbound};

impl<E> ParamSlot<E> {
    /// The value the template was lowered with, noting that the lowering read it
    /// ([`crate::gql::template::exact`]).
    pub(super) fn noted(&self) -> &Value<E> {
        crate::gql::template::exact(&self.name, &self.given);
        &self.value
    }
}

/// `value` over the element type `F`: a constant of a compiled expression never holds an
/// element (literals and parameter values are properties), so one that does is [`Unbound`].
fn retype<E, F>(value: &Value<E>) -> Result<Value<F>, Unbound> {
    Ok(match value {
        Value::Null => Value::Null,
        Value::Scalar(scalar) => Value::Scalar(scalar.clone()),
        Value::List(items) => Value::List(items.iter().map(retype).collect::<Result<_, _>>()?),
        Value::Map(entries) => Value::Map(
            entries
                .iter()
                .map(|(key, value)| Ok((key.clone(), retype(value)?)))
                .collect::<Result<_, _>>()?,
        ),
        Value::Element(_) | Value::Path(_) => return Err(Unbound),
    })
}

fn each<E, F>(items: &[Compiled<E>], binder: &Binder<'_>) -> Result<Vec<Compiled<F>>, Unbound> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(item.instantiate(binder)?);
    }
    Ok(out)
}

fn maybe<E, F>(
    item: &Option<Compiled<E>>,
    binder: &Binder<'_>,
) -> Result<Option<Compiled<F>>, Unbound> {
    item.as_ref()
        .map(|item| item.instantiate(binder))
        .transpose()
}

fn boxed<E, F>(item: &Compiled<E>, binder: &Binder<'_>) -> Result<Box<Compiled<F>>, Unbound> {
    Ok(Box::new(item.instantiate(binder)?))
}

impl<E> Compiled<E> {
    /// This expression over the element type `F` with every parameter slot filled from
    /// `binder` (a [`Node::Const`] of the call's value), or, for [`Binder::empty`], kept as a
    /// slot holding `NULL` (the template as stored, without the values it was lowered with).
    /// Recursive like [`Self::variables`].
    pub(crate) fn instantiate<F>(&self, binder: &Binder<'_>) -> Result<Compiled<F>, Unbound> {
        let node = match &self.node {
            Node::Const(value) => Node::Const(retype(value)?),
            Node::Param(slot) if binder.is_empty() => Node::Param(Box::new(ParamSlot {
                name: slot.name.clone(),
                value: Value::Null,
                given: ElementProperty::Null,
            })),
            Node::Param(slot) => Node::Const(Value::from_property(binder.value(&slot.name)?)),
            Node::Variable(slot) => Node::Variable(*slot),
            Node::List(items) => Node::List(each(items, binder)?),
            Node::Map(entries) => Node::Map(
                entries
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), value.instantiate(binder)?)))
                    .collect::<Result<_, _>>()?,
            ),
            Node::Unary(op, operand) => Node::Unary(*op, boxed(operand, binder)?),
            Node::Chain(first, links) => Node::Chain(
                boxed(first, binder)?,
                links
                    .iter()
                    .map(|link| link.instantiate(binder))
                    .collect::<Result<_, _>>()?,
            ),
            Node::Case(case) => Node::Case(Box::new(Case {
                operand: maybe(&case.operand, binder)?,
                whens: case
                    .whens
                    .iter()
                    .map(|(when, then)| Ok((when.instantiate(binder)?, then.instantiate(binder)?)))
                    .collect::<Result<_, _>>()?,
                else_result: maybe(&case.else_result, binder)?,
            })),
            Node::Call(function, args) => Node::Call(*function, each(args, binder)?),
            Node::Cast(target, operand) => Node::Cast(*target, boxed(operand, binder)?),
            Node::Trim(side, character, source) => Node::Trim(
                *side,
                character
                    .as_ref()
                    .map(|character| boxed(character, binder))
                    .transpose()?,
                boxed(source, binder)?,
            ),
            Node::Aggregate(index) => Node::Aggregate(*index),
            Node::Subquery(index) => Node::Subquery(*index),
            Node::Local(index) => Node::Local(*index),
            Node::Projection(projection) => Node::Projection(Box::new(Projection {
                target: projection.target.instantiate(binder)?,
                items: projection
                    .items
                    .iter()
                    .map(|item| {
                        Ok(match item {
                            ProjectionPart::Property(key) => ProjectionPart::Property(key.clone()),
                            ProjectionPart::All => ProjectionPart::All,
                            ProjectionPart::Entry(key, value) => {
                                ProjectionPart::Entry(key.clone(), value.instantiate(binder)?)
                            }
                        })
                    })
                    .collect::<Result<_, _>>()?,
            })),
            Node::Comprehension(comprehension) => Node::Comprehension(Box::new(Comprehension {
                form: match &comprehension.form {
                    Form::List => Form::List,
                    Form::Predicate(predicate) => Form::Predicate(*predicate),
                    Form::Reduce(init) => Form::Reduce(boxed(init, binder)?),
                },
                index: comprehension.index,
                list: comprehension.list.instantiate(binder)?,
                filter: maybe(&comprehension.filter, binder)?,
                map: maybe(&comprehension.map, binder)?,
            })),
        };
        Ok(Compiled {
            node,
            span: self.span,
        })
    }
}

impl<E> Link<E> {
    fn instantiate<F>(&self, binder: &Binder<'_>) -> Result<Link<F>, Unbound> {
        let op = match &self.op {
            LinkOp::Binary(op, right) => LinkOp::Binary(*op, right.instantiate(binder)?),
            LinkOp::Property(key) => LinkOp::Property(key.clone()),
            LinkOp::IsNull(negated) => LinkOp::IsNull(*negated),
            LinkOp::IsLabeled(labels, negated) => LinkOp::IsLabeled(labels.clone(), *negated),
            LinkOp::IsEndpoint(end, negated, edge) => {
                LinkOp::IsEndpoint(*end, *negated, edge.instantiate(binder)?)
            }
            LinkOp::Index(index) => LinkOp::Index(index.instantiate(binder)?),
            LinkOp::Slice(bounds) => LinkOp::Slice(Box::new((
                maybe(&bounds.0, binder)?,
                maybe(&bounds.1, binder)?,
            ))),
            // A pattern compiled once was a constant the lowering read: the template holds
            // only for that value, so the compiled expression stays right.
            LinkOp::Regex(regex) => LinkOp::Regex(Box::new(RegexLink {
                pattern: regex.pattern.instantiate(binder)?,
                fixed: regex.fixed.clone(),
                last: RegexCache::default(),
            })),
        };
        Ok(Link {
            op,
            span: self.span,
        })
    }
}
