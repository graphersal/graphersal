//! What a lowered query depends on beyond its plan: the parameter values the lowering read
//! (perf wave 3 E3, roadmap D.3).
//!
//! A query is lowered once per prepared plan as a *template* (`lower/template.rs`): every
//! `$name` the evaluator reads stays a slot ([`Node::Param`](super::eval) in a compiled
//! expression, a slot of a pushed `has()` or of a point lookup by id), filled with the values
//! of each call when the template is instantiated. Where the lowering looks at a value itself
//! (a constant folded into a list, a pattern compiled once, a condition that is always true, a
//! `LIMIT $n`), the template holds only for calls whose value passes the same test: the
//! lowering notes a [`Condition`] while it runs, on the thread's [`Recording`].
//!
//! Fail-safe by construction: the recording is a thread-local that every read of a slot's
//! value during the lowering goes through (`Compiled::as_const` and its twins, the evaluation
//! of a slot, `Lowering::param`), so a new place that looks at a value cannot forget to note
//! it.

use std::cell::RefCell;

use super::plan::PushOp;
use crate::{CompactString, ElementProperty};

/// The value of `$name` given in `params` (the last one when given twice), as the lowering
/// reads it.
pub(crate) fn parameter<'p>(
    params: &'p [(CompactString, ElementProperty)],
    name: &str,
) -> Option<&'p ElementProperty> {
    params
        .iter()
        .rev()
        .find(|(n, _)| n.as_str() == name)
        .map(|(_, value)| value)
}

/// A test the value of one parameter must pass for a template to hold.
#[derive(Debug, Clone)]
pub(crate) enum Test {
    /// The lowering used the value itself: only the same value ([`identical`]).
    Exact(ElementProperty),
    /// A pushed comparison (`has(key, P)`): the value fits the form (`fits`) or not, as when
    /// the template was lowered (a value that does not fit leaves the conjunct in
    /// `gql:filter`).
    Pushable { op: PushOp, fits: bool },
    /// The id of a point lookup by `element_id(n) = $id`: a string (the scan becomes `v(id)`)
    /// or not.
    IsString(bool),
}

/// One parameter's test.
#[derive(Debug, Clone)]
pub(crate) struct Condition {
    /// The parameter.
    pub(crate) name: CompactString,
    /// What its value must pass.
    pub(crate) test: Test,
}

impl Condition {
    /// Whether the call's `params` pass it (a missing value never does).
    pub(crate) fn holds(&self, params: &[(CompactString, ElementProperty)]) -> bool {
        let Some(value) = parameter(params, &self.name) else {
            return false;
        };
        match &self.test {
            Test::Exact(expected) => identical(expected, value),
            Test::Pushable { op, fits } => {
                super::lower::pushed_predicate(*op, value).is_some() == *fits
            }
            Test::IsString(string) => matches!(value, ElementProperty::String(_)) == *string,
        }
    }
}

/// The largest value (in [`weight`] units, about bytes) a template keeps for an exact test; a
/// lowering that depends on a larger value is not kept (it runs again on every call).
pub(crate) const MAX_EXACT_WEIGHT: usize = 4096;

/// What one template lowering noted.
#[derive(Debug, Default)]
pub(crate) struct Recording {
    /// The tests, each once.
    pub(crate) conditions: Vec<Condition>,
    /// A value too large to keep was read exactly ([`MAX_EXACT_WEIGHT`]): the template is not
    /// kept.
    pub(crate) oversized: bool,
}

thread_local! {
    /// The recording of the template lowering running on this thread, if one is.
    static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
}

/// Starts recording on this thread; the guard's [`Guard::finish`] hands the recording out
/// (dropping the guard without it discards it, also on an error or an unwind).
pub(crate) fn record() -> Guard {
    let previous = RECORDING.with(|r| r.borrow_mut().replace(Recording::default()));
    Guard {
        previous,
        finished: false,
    }
}

/// The running recording of this thread ([`record`]).
pub(crate) struct Guard {
    /// The recording this one interrupted (a nested template lowering, not made today).
    previous: Option<Recording>,
    finished: bool,
}

impl Guard {
    /// Ends the recording and returns it.
    pub(crate) fn finish(mut self) -> Recording {
        self.finished = true;
        let previous = self.previous.take();
        RECORDING
            .with(|r| std::mem::replace(&mut *r.borrow_mut(), previous))
            .unwrap_or_default()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.finished {
            let previous = self.previous.take();
            RECORDING.with(|r| *r.borrow_mut() = previous);
        }
    }
}

/// Whether a template lowering runs on this thread: `$name` then compiles to a slot.
pub(crate) fn recording() -> bool {
    RECORDING.with(|r| r.borrow().is_some())
}

/// Notes that the lowering used the value of `$name` itself (no-op outside a recording).
pub(crate) fn exact(name: &str, value: &ElementProperty) {
    RECORDING.with(|r| {
        if let Some(recording) = r.borrow_mut().as_mut() {
            if weight(value) > MAX_EXACT_WEIGHT {
                recording.oversized = true;
                return;
            }
            let known = recording.conditions.iter().any(|c| {
                c.name.as_str() == name && matches!(&c.test, Test::Exact(v) if identical(v, value))
            });
            if !known {
                recording.conditions.push(Condition {
                    name: CompactString::from(name),
                    test: Test::Exact(value.clone()),
                });
            }
        }
    });
}

/// Notes a test of `$name` other than [`Test::Exact`] (no-op outside a recording).
pub(crate) fn test(name: &str, test: Test) {
    RECORDING.with(|r| {
        if let Some(recording) = r.borrow_mut().as_mut() {
            recording.conditions.push(Condition {
                name: CompactString::from(name),
                test,
            });
        }
    });
}

/// Whether `a` and `b` are the same value for the lowering: the same variant all the way down,
/// the same number representation (`1` is not `1.0`, the bits of a float), maps in the same
/// order. Stricter than `==` (which compares numbers across representations and maps as sets),
/// so a template never holds for a value it was not lowered for. Vectors (`==` takes `-0.0`
/// for `0.0`) and element values (never a parameter in practice) are never identical.
pub(crate) fn identical(a: &ElementProperty, b: &ElementProperty) -> bool {
    use ElementProperty as E;
    match (a, b) {
        (E::Null, E::Null) => true,
        (E::String(a), E::String(b)) => a == b,
        (E::Number(a), E::Number(b)) => match (a.as_i64(), b.as_i64()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => match (a.as_f64(), b.as_f64()) {
                (Some(a), Some(b)) => a.to_bits() == b.to_bits(),
                _ => false,
            },
            _ => false,
        },
        (E::Boolean(a), E::Boolean(b)) => a == b,
        (E::Uuid(a), E::Uuid(b)) => a == b,
        (E::Temporal(a), E::Temporal(b)) => a == b,
        (E::Array(a), E::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| identical(a, b))
        }
        (E::Object(a), E::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|((ka, va), (kb, vb))| ka == kb && identical(va, vb))
        }
        (
            E::Null
            | E::String(_)
            | E::Number(_)
            | E::Boolean(_)
            | E::Uuid(_)
            | E::Temporal(_)
            | E::Vector(_)
            | E::Blob(_)
            | E::Object(_)
            | E::Array(_)
            // A stream value like an element: never identical.
            | E::Path(_)
            | E::Vertex(_)
            | E::Edge(_)
            | E::Map(_)
            | E::Compressed(_)
            | E::Deduped(_),
            _,
        ) => false,
    }
}

/// About the bytes `value` holds (a bound, not a measure): what a kept exact test costs.
fn weight(value: &ElementProperty) -> usize {
    use ElementProperty as E;
    match value {
        E::String(text) => 32 + text.len(),
        E::Array(_) | E::Path(_) => value
            .list_items()
            .iter()
            .fold(32, |sum, item| sum.saturating_add(weight(item))),
        E::Object(map) => map.iter().fold(32, |sum, (key, item)| {
            sum.saturating_add(32 + key.len())
                .saturating_add(weight(item))
        }),
        E::Null
        | E::Number(_)
        | E::Boolean(_)
        | E::Uuid(_)
        | E::Temporal(_)
        | E::Vector(_)
        | E::Blob(_)
        | E::Vertex(_)
        | E::Edge(_)
        | E::Map(_)
        | E::Compressed(_)
        | E::Deduped(_) => 32,
    }
}

/// Where an instantiated template takes the value of each `$name`: the call's parameters.
/// An instantiation that meets a slot it cannot fill fails with [`Unbound`] (the caller then
/// lowers the query as before).
#[derive(Clone, Copy)]
pub(crate) struct Binder<'a> {
    /// `None`: the empty binder.
    params: Option<&'a [(CompactString, ElementProperty)]>,
}

impl<'a> Binder<'a> {
    /// The binder of a call's `params`.
    pub(crate) fn new(params: &'a [(CompactString, ElementProperty)]) -> Self {
        Binder {
            params: Some(params),
        }
    }

    /// A binder with no values: every slot is `NULL` (the template as kept, without the values
    /// it was lowered with).
    pub(crate) fn empty() -> Binder<'static> {
        Binder { params: None }
    }

    /// The value of `$name`; `NULL` for the empty binder.
    pub(crate) fn value(&self, name: &str) -> Result<ElementProperty, Unbound> {
        match self.params {
            None => Ok(ElementProperty::Null),
            Some(params) => parameter(params, name).cloned().ok_or(Unbound),
        }
    }

    /// Whether this is the [`Binder::empty`] binder.
    pub(crate) fn is_empty(&self) -> bool {
        self.params.is_none()
    }
}

/// A template met something it cannot instantiate (a slot without a value, an element
/// constant); the caller lowers the query afresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unbound;
