//! The query-statistics key of a GQL query kept with its lowered template (perf wave 3 E3,
//! roadmap D.4), so a run of a cached query does not render its plan's step names again.
//!
//! The key (`graph/workload/fingerprint.rs`) is the optimized plan's step names with their
//! literals replaced. The optimizer is a function of its input plan, the run's rule set
//! (`optimizer.disabled` / `optimizer.enabled`), the property indexes the storage serves (with
//! their statistics), whether index lookups are exact, and the diagnostics flag; the input plan
//! of an instantiated template differs from call to call only in the values of its slots. So
//! the key of one run holds for every later run of the same template whose [`PlanInputs`] are
//! the same and whose slot values are of the same [`ValueClass`]: what the optimizer and the
//! rendering read of a pushed value is its kind (a string, an integer, a boolean, a list and
//! its length), never the text or digits the fingerprint replaces by `?`. A slot value of any
//! other kind (a float, whose rendering may be one literal or two, a temporal, ..) keeps no
//! key. Debug builds render the key of every run that finds one and assert they agree.
//!
//! A [`WorkloadKey`] travels with the traversal the template was emitted onto and is dropped by
//! any step added after it ([`GraphTraversalSource::push_step`](crate::GraphTraversalSource))
//! and by the first run (a run again starts from the optimized plan).

use std::sync::{Arc, Mutex};

use crate::CompactString;
use crate::graph::PropertyIndexInfo;
use crate::traversal::context::ExecutionOptions;
use crate::value::predicate::{P, PValue};

/// How many keys one template keeps (for different run inputs or slot value kinds).
const KEYS_KEPT: usize = 4;

/// What the optimizer and the fingerprint read of one pushed slot value.
#[cfg_attr(
    not(feature = "gql"),
    allow(dead_code, reason = "made by GQL templates")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ValueClass {
    /// A string (rendered as one quoted literal).
    String,
    /// An integer (rendered as one number literal).
    Integer,
    /// A boolean (rendered as `true` / `false`, kept in the fingerprint).
    Bool(bool),
    /// A list (`P.within([..])`) of these items.
    List(Vec<ValueClass>),
}

#[cfg_attr(
    not(feature = "gql"),
    allow(dead_code, reason = "made by GQL templates")
)]
impl ValueClass {
    /// The class of a pushed value; `None` for a kind that keeps no key.
    fn of_value(value: &PValue) -> Option<ValueClass> {
        match value {
            PValue::String(_) => Some(ValueClass::String),
            PValue::Number(number) => number.as_i64().map(|_| ValueClass::Integer),
            PValue::Boolean(flag) => Some(ValueClass::Bool(*flag)),
            PValue::Uuid(_) | PValue::Temporal(_) | PValue::Vector(_) | PValue::Null => None,
        }
    }

    /// The class of the value(s) of a pushed predicate; `None` for a kind that keeps no key.
    pub(crate) fn of(predicate: &P<PValue>) -> Option<ValueClass> {
        match predicate {
            P::Eq(value)
            | P::Neq(value)
            | P::Lt(value)
            | P::Gt(value)
            | P::Lte(value)
            | P::Gte(value)
            | P::StartingWith(value)
            | P::NotStartingWith(value)
            | P::EndingWith(value)
            | P::NotEndingWith(value)
            | P::Containing(value)
            | P::NotContaining(value) => Self::of_value(value),
            P::WithIn(values) | P::WithOut(values) => values
                .iter()
                .map(Self::of_value)
                .collect::<Option<Vec<_>>>()
                .map(ValueClass::List),
            // The pattern is rendered as one string literal.
            P::Regex(_) | P::NotRegex(_) => Some(ValueClass::String),
            P::Inside(..)
            | P::Outside(..)
            | P::Between(..)
            | P::TypeOf(_)
            | P::And(..)
            | P::Or(..)
            | P::Not(_) => None,
        }
    }
}

/// What a run's optimizer reads besides its input plan.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlanInputs {
    indexes: Vec<PropertyIndexInfo>,
    exact_lookups: bool,
    disabled: Vec<String>,
    enabled: Vec<String>,
    diagnostics: bool,
    path_analysis: bool,
}

/// [`PlanInputs`] of a run, borrowed.
pub(crate) struct RunInputs<'a> {
    /// The property indexes the optimizer was given.
    pub(crate) indexes: &'a [PropertyIndexInfo],
    /// Whether index lookups were exact.
    pub(crate) exact_lookups: bool,
    /// The run's options (its rule set).
    pub(crate) options: &'a ExecutionOptions,
    /// Whether rewrites record their provenance.
    pub(crate) diagnostics: bool,
    /// Whether the path analysis runs.
    pub(crate) path_analysis: bool,
}

impl RunInputs<'_> {
    fn matches(&self, inputs: &PlanInputs) -> bool {
        self.indexes == inputs.indexes.as_slice()
            && self.exact_lookups == inputs.exact_lookups
            && self.diagnostics == inputs.diagnostics
            && self.path_analysis == inputs.path_analysis
            && self.options.optimizer_disabled.len() == inputs.disabled.len()
            && inputs
                .disabled
                .iter()
                .all(|rule| self.options.optimizer_disabled.contains(rule))
            && self.options.optimizer_enabled.len() == inputs.enabled.len()
            && inputs
                .enabled
                .iter()
                .all(|rule| self.options.optimizer_enabled.contains(rule))
    }

    fn to_owned(&self) -> PlanInputs {
        let sorted = |rules: &std::collections::HashSet<String>| {
            let mut rules: Vec<String> = rules.iter().cloned().collect();
            rules.sort_unstable();
            rules
        };
        PlanInputs {
            indexes: self.indexes.to_vec(),
            exact_lookups: self.exact_lookups,
            disabled: sorted(&self.options.optimizer_disabled),
            enabled: sorted(&self.options.optimizer_enabled),
            diagnostics: self.diagnostics,
            path_analysis: self.path_analysis,
        }
    }
}

/// One kept key.
struct Kept {
    values: Vec<ValueClass>,
    inputs: PlanInputs,
    key: CompactString,
}

/// The keys of one template's runs.
#[derive(Default)]
pub(crate) struct KeyMemo {
    kept: Mutex<Vec<Kept>>,
}

impl KeyMemo {
    /// The key kept for runs with `values` and `inputs`.
    fn find(&self, values: &[ValueClass], inputs: &RunInputs<'_>) -> Option<CompactString> {
        let kept = self.kept.lock().ok()?;
        kept.iter()
            .find(|k| k.values == values && inputs.matches(&k.inputs))
            .map(|k| k.key.clone())
    }

    /// Keeps `key` for runs with `values` and `inputs` (in place of the oldest one).
    fn keep(&self, values: Vec<ValueClass>, inputs: PlanInputs, key: CompactString) {
        if let Ok(mut kept) = self.kept.lock() {
            if kept.len() >= KEYS_KEPT {
                kept.remove(0);
            }
            kept.push(Kept {
                values,
                inputs,
                key,
            });
        }
    }
}

/// The key memo of the template a traversal was emitted from, with the kinds of the values of
/// its pushed slots.
#[derive(Clone)]
pub(crate) struct WorkloadKey {
    memo: Arc<KeyMemo>,
    values: Vec<ValueClass>,
}

impl WorkloadKey {
    /// The key of `memo` for a call whose pushed slots hold values of these kinds.
    #[cfg_attr(
        not(feature = "gql"),
        allow(dead_code, reason = "made by GQL templates")
    )]
    pub(crate) fn new(memo: Arc<KeyMemo>, values: Vec<ValueClass>) -> Self {
        WorkloadKey { memo, values }
    }

    /// What the run with `inputs` knows of its key.
    pub(crate) fn resolve(self, inputs: &RunInputs<'_>) -> PlanKey {
        match self.memo.find(&self.values, inputs) {
            Some(key) => {
                #[cfg(test)]
                KNOWN.with(|known| known.set(known.get() + 1));
                PlanKey::Known(key)
            }
            None => PlanKey::New(self, inputs.to_owned()),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many runs of this thread found their key kept (tests).
    static KNOWN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many runs of this thread found their key kept (tests).
#[cfg(test)]
pub(crate) fn known() -> u64 {
    KNOWN.with(std::cell::Cell::get)
}

/// What a run knows of its query-statistics key.
#[derive(Default)]
pub(crate) enum PlanKey {
    /// Nothing: the key is rendered from the plan.
    #[default]
    Unknown,
    /// The key a run of the same template with the same inputs had.
    Known(CompactString),
    /// No key yet for these inputs: rendered from the plan, then kept.
    New(WorkloadKey, PlanInputs),
}

impl PlanKey {
    /// The key: the known one, else `render()` (kept for the next run when new). Debug builds
    /// render a known key again and assert it is the same.
    pub(crate) fn key(self, render: impl FnOnce() -> CompactString) -> CompactString {
        match self {
            PlanKey::Unknown => render(),
            PlanKey::Known(key) => {
                #[cfg(debug_assertions)]
                {
                    let rendered = render();
                    debug_assert_eq!(
                        rendered, key,
                        "the kept query-statistics key differs from the plan's"
                    );
                }
                key
            }
            PlanKey::New(workload_key, inputs) => {
                let key = render();
                workload_key
                    .memo
                    .keep(workload_key.values, inputs, key.clone());
                key
            }
        }
    }
}
