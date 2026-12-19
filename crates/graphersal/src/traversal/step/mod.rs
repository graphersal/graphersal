use core::fmt;

use crate::error::TraverserResult;
use crate::graph::{GraphNodeType, GraphStorage};
use crate::traversal::{
    AnonymousTraversal, ArgsModulation, By, ByModulation, Traverser, TraverserContext,
};

pub(crate) mod profile;
pub(crate) use profile::*;

pub mod append_steps;
pub mod barrier_steps;
pub mod filter_steps;
pub mod flatbarrier_steps;
pub mod flatmap_steps;
pub(crate) mod local_scope;
pub mod map_steps;
pub mod modulator_steps;
pub(crate) mod order_clauses;
pub(crate) mod path_window;
pub(crate) mod prop_path;
pub mod sideeffect_steps;
pub mod start_steps;
pub(crate) mod top_k;

pub use flatmap_steps::step_shortest_path::ShortestPathArg;
pub(crate) use flatmap_steps::step_shortest_path::shortest_path_reason;

/// What the plan as written states about the traversers reaching a step, for the requests of
/// a write of the received elements ([`GraphStep::for_each_access_in`]): their element kind
/// and labels when known. The default states nothing. Labels are stated only where they are
/// complete for each element: an edge's one label, the labels `add_v(labels)` gives a new
/// vertex ([`GraphStep::access_flow_after`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AccessFlow {
    /// The element kind, when known.
    pub(crate) element: Option<crate::graph::ElementKind>,
    /// Every label the elements can carry (an element carries no other); a write asks once per
    /// label. Empty when unknown.
    pub(crate) labels: Vec<String>,
}

pub(crate) enum GraphStep<'g, S: GraphStorage + 'g> {
    Init(&'static str, Box<dyn GraphStepInit<'g, S> + 'g>),
    Append(&'static str, Box<dyn GraphStepAppend<'g, S> + 'g>),
    Map(&'static str, Box<dyn GraphStepMap<'g, S> + 'g>),
    FlatMap(&'static str, Box<dyn GraphStepFlatMap<'g, S> + 'g>),
    Barrier(&'static str, Box<dyn GraphStepBarrier<'g, S> + 'g>),
    FlatBarrier(&'static str, Box<dyn GraphStepFlatBarrier<'g, S> + 'g>),
    Filter(&'static str, Box<dyn GraphStepFilter<'g, S> + 'g>),
    As(&'static str, Box<dyn GraphStepAs<'g, S> + 'g>),
    SideEffect(&'static str, Box<dyn GraphStepSideEffect<'g, S> + 'g>),
    SideEffectMut(&'static str, Box<dyn GraphStepSideEffectMut<'g, S> + 'g>),
    Modulator(&'static str, Box<dyn GraphStepModulator<'g, S> + 'g>),
    Count(&'static str, Box<dyn GraphStepCount<'g, S> + 'g>),
}

impl<'g, S: GraphStorage + 'g> Clone for GraphStep<'g, S> {
    fn clone(&self) -> Self {
        match self {
            GraphStep::Init(n, s) => GraphStep::Init(n, s.clone_box()),
            GraphStep::Append(n, s) => GraphStep::Append(n, s.clone_box()),
            GraphStep::Map(n, s) => GraphStep::Map(n, s.clone_box()),
            GraphStep::FlatMap(n, s) => GraphStep::FlatMap(n, s.clone_box()),
            GraphStep::Barrier(n, s) => GraphStep::Barrier(n, s.clone_box()),
            GraphStep::FlatBarrier(n, s) => GraphStep::FlatBarrier(n, s.clone_box()),
            GraphStep::Filter(n, s) => GraphStep::Filter(n, s.clone_box()),
            GraphStep::As(n, s) => GraphStep::As(n, s.clone_box()),
            GraphStep::SideEffect(n, s) => GraphStep::SideEffect(n, s.clone_box()),
            GraphStep::SideEffectMut(n, s) => GraphStep::SideEffectMut(n, s.clone_box()),
            GraphStep::Modulator(n, s) => GraphStep::Modulator(n, s.clone_box()),
            GraphStep::Count(n, s) => GraphStep::Count(n, s.clone_box()),
        }
    }
}

impl<'g, S: GraphStorage + 'g> GraphStep<'g, S> {
    /// The canonical rendering of this step: ONE text that reads like the DSL call building it,
    /// in snake_case (`has_label("person")`, `where(__.out())`, `order().by("age", Order.desc)`),
    /// fused and optimizer-inserted steps under the name the profile documents
    /// (`v(labels: ["person"]).count()`, `lazy_barrier()`). It is what `.profile()`, error step
    /// locations and the `help()` rewrites of the failing query show; the camelCase spelling is
    /// derived from it (`traversal::spelling::respell`). Never `Debug` (rule 14).
    pub fn get_name(&self) -> String {
        match self {
            GraphStep::Init(_, step) => step.get_name(),
            GraphStep::Append(_, step) => step.get_name(),
            GraphStep::Map(_, step) => step.get_name(),
            GraphStep::FlatMap(_, step) => step.get_name(),
            GraphStep::Barrier(_, step) => step.get_name(),
            GraphStep::FlatBarrier(_, step) => step.get_name(),
            GraphStep::Filter(_, step) => step.get_name(),
            GraphStep::As(_, step) => step.get_name(),
            GraphStep::SideEffect(_, step) => step.get_name(),
            GraphStep::SideEffectMut(_, step) => step.get_name(),
            GraphStep::Modulator(_, step) => step.to_string(),
            GraphStep::Count(_, step) => step.to_string(),
        }
    }

    /// The properties this step uses and how ([`GraphStepFilter::property_access`] and its
    /// twins in the other categories): `visit(key, access)` per use, `None` for every key.
    pub(crate) fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        match self {
            GraphStep::Init(_, step) => step.property_access(visit),
            GraphStep::Filter(_, step) => step.property_access(visit),
            GraphStep::FlatMap(_, step) => step.property_access(visit),
            GraphStep::Map(_, step) => step.property_access(visit),
            GraphStep::FlatBarrier(_, step) => step.property_access(visit),
            GraphStep::Barrier(_, step) => step.property_access(visit),
            GraphStep::SideEffectMut(_, step) => step.property_access(visit),
            GraphStep::Modulator(_, step) => step.property_access(visit),
            GraphStep::Append(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Count(_, _) => {}
        }
    }

    /// The child traversals this step holds, in their canonical order. This is the single
    /// definition of the child numbering behind step ids (`Metrics::id` of `.profile()` and the
    /// location of an execution error, `<step>.<child>.<step>...`): the step's own traversal
    /// arguments first, in argument order (`union()`/`coalesce()`/`and()`/`or()` branches, the
    /// `where()`/`not()`/`filter()`/`local()`/`optional()` body, the `repeat()` body, the
    /// `choose()` selector), then its modulator children in attachment order (`by()`,
    /// `option()` keys and branches, `until()`/`emit()`). The optimizer reaches every child
    /// through it too ([`Self::optimize_nested`]), so a child is never optimized but unnumbered.
    pub(crate) fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        match self {
            GraphStep::Init(_, step) => step.child_traversals_mut(),
            GraphStep::Append(_, step) => step.child_traversals_mut(),
            GraphStep::Map(_, step) => step.child_traversals_mut(),
            GraphStep::FlatMap(_, step) => step.child_traversals_mut(),
            GraphStep::Barrier(_, step) => step.child_traversals_mut(),
            GraphStep::FlatBarrier(_, step) => step.child_traversals_mut(),
            GraphStep::Filter(_, step) => step.child_traversals_mut(),
            GraphStep::As(_, step) => step.child_traversals_mut(),
            GraphStep::SideEffect(_, step) => step.child_traversals_mut(),
            GraphStep::SideEffectMut(_, step) => step.child_traversals_mut(),
            GraphStep::Modulator(_, step) => step.child_traversals_mut(),
            GraphStep::Count(_, step) => step.child_traversals_mut(),
        }
    }

    /// Optimizes every child traversal of this step (see [`Self::child_traversals_mut`]).
    pub(crate) fn optimize_nested(
        &mut self,
        optimizer: &crate::traversal::optimizer::TraversalOptimizer<'g, S>,
    ) {
        for child in self.child_traversals_mut() {
            child.optimize(optimizer);
        }
    }

    /// Stores in every child traversal of every step of `steps` (recursively) its position among
    /// the children of the step holding it, the `<child>` segment of a step id. Runs once per
    /// execution on the optimized plan, before any step executes.
    pub(crate) fn number_children(steps: &mut [GraphStep<'g, S>]) {
        for step in steps {
            for (index, child) in step.child_traversals_mut().into_iter().enumerate() {
                child.child_index = index;
                Self::number_children(&mut child.steps);
            }
        }
    }
}

impl<'g, S: GraphStorage + 'g> GraphStep<'g, S> {
    /// Hands `from()`/`to()` arguments to this step; see [`ArgsModulation`]. Categories without
    /// the hook never take one.
    pub(crate) fn push_modulator_args(
        &mut self,
        args: Vec<String>,
        modulator_name: &str,
    ) -> ArgsModulation {
        match self {
            GraphStep::Init(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::Map(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::FlatMap(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::Barrier(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::FlatBarrier(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::Filter(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::SideEffect(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::SideEffectMut(_, step) => step.push_modulator_args(args, modulator_name),
            GraphStep::Append(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => ArgsModulation::Unsupported,
        }
    }

    /// Hands a `from()`/`to()` argument list holding a vertex value (or a refused value such as
    /// an edge) to this step; see [`ArgsModulation`]. Only mutating steps (`add_e()`) take one;
    /// a list of names only goes to [`Self::push_modulator_args`].
    pub(crate) fn push_modulator_endpoints(
        &mut self,
        args: Vec<crate::value::EndpointArg>,
        modulator_name: &str,
    ) -> ArgsModulation {
        match self {
            GraphStep::SideEffectMut(_, step) => {
                step.push_modulator_endpoints(args, modulator_name)
            }
            _ => ArgsModulation::Unsupported,
        }
    }

    /// Hands a `from(__...)`/`to(__...)` child traversal to this step; see [`ArgsModulation`].
    /// Only mutating steps (`add_e()`) take one.
    pub(crate) fn push_modulator_traversal(
        &mut self,
        child: AnonymousTraversal<'g, S>,
        modulator_name: &str,
    ) -> ArgsModulation {
        match self {
            GraphStep::SideEffectMut(_, step) => {
                step.push_modulator_traversal(child, modulator_name)
            }
            _ => ArgsModulation::Unsupported,
        }
    }

    /// Fails when this is a rejected-modulator marker (`StepModulatorRejected`), a mutating
    /// step whose build-time problem `plan_check()` reports (an invalid constant `mergeV()` map),
    /// or a map step whose `plan_check()` reports one (a `math()` equation that does not parse);
    /// every other step is unaffected. Used by the plan-time validation pass
    /// (`optimizer::path_analysis::PathAnalysis`) to find such a problem before execution, even
    /// inside a child traversal that never runs.
    pub(crate) fn modulator_check(&self) -> TraverserResult<()> {
        match self {
            GraphStep::Modulator(_, step) => step.check(),
            GraphStep::SideEffectMut(_, step) => step.plan_check(),
            GraphStep::Map(_, step) => step.plan_check(),
            GraphStep::Filter(_, step) => step.plan_check(),
            GraphStep::Init(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::As(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::Count(_, _) => Ok(()),
        }
    }

    /// Hands a `by()` modulator to this step; see [`ByModulation`]. Categories without the hook
    /// never take one.
    pub(crate) fn push_modulator_by(
        &mut self,
        by: By<'g, S>,
        modulator_name: &str,
    ) -> ByModulation {
        match self {
            GraphStep::Init(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::Map(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::FlatMap(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::Barrier(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::FlatBarrier(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::Filter(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::SideEffect(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::SideEffectMut(_, step) => step.push_modulator_by(by, modulator_name),
            GraphStep::Append(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => ByModulation::Unsupported,
        }
    }

    /// Hands a step-level `with(WithOptions..)` option to this step: `None` when the step took
    /// it, otherwise the `InvalidModulator` reason. Only `valueMap()` and `index()` take one.
    pub(crate) fn push_with_option(
        &mut self,
        key: crate::value::WithOptions,
        value: Option<crate::value::WithOptions>,
    ) -> Option<String> {
        match self {
            GraphStep::Map(_, step) => step.push_with_option(key, value),
            GraphStep::Init(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::SideEffectMut(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => {
                Some(crate::traversal::with_reason::NOT_ACCEPTED.to_string())
            }
        }
    }

    /// Hands a step-level `with(ShortestPath..)` option to this step: `None` when the step took
    /// it, otherwise the `InvalidModulator` reason. Only `shortest_path()` takes one.
    pub(crate) fn push_shortest_path_option(
        &mut self,
        key: crate::value::ShortestPath,
        value: ShortestPathArg<'g, S>,
    ) -> Option<String> {
        match self {
            GraphStep::FlatMap(_, step) => step.push_shortest_path_option(key, value),
            GraphStep::Init(_, _)
            | GraphStep::Map(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::SideEffectMut(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => Some(shortest_path_reason::NOT_ACCEPTED.to_string()),
        }
    }

    /// What this step reads from the path of its incoming traversers.
    pub(crate) fn path_requirement(
        &self,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        match self {
            GraphStep::Init(_, step) => step.path_requirement(),
            GraphStep::Append(_, step) => step.path_requirement(),
            GraphStep::Map(_, step) => step.path_requirement(),
            GraphStep::FlatMap(_, step) => step.path_requirement(),
            GraphStep::Barrier(_, step) => step.path_requirement(),
            GraphStep::FlatBarrier(_, step) => step.path_requirement(),
            GraphStep::Filter(_, step) => step.path_requirement(),
            GraphStep::As(_, step) => step.path_requirement(),
            GraphStep::SideEffect(_, step) => step.path_requirement(),
            GraphStep::SideEffectMut(_, step) => step.path_requirement(),
            GraphStep::Modulator(_, step) => step.path_requirement(),
            GraphStep::Count(_, step) => step.path_requirement(),
        }
    }

    /// The step labels whose every occurrence this step reads; see
    /// [`GraphStepFilter::history_labels`]. Only internal GQL steps report any, so it exists only
    /// with the `gql` feature.
    #[cfg(feature = "gql")]
    pub(crate) fn history_labels(&self) -> &[compact_str::CompactString] {
        match self {
            GraphStep::Map(_, step) => step.history_labels(),
            GraphStep::FlatMap(_, step) => step.history_labels(),
            GraphStep::FlatBarrier(_, step) => step.history_labels(),
            GraphStep::Filter(_, step) => step.history_labels(),
            GraphStep::SideEffectMut(_, step) => step.history_labels(),
            GraphStep::Init(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::As(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => &[],
        }
    }

    /// The step labels this step sets on the positions it pushes, as `as()` does; see
    /// [`GraphStepFlatMap::produced_labels`]. Only `gql:shortest` reports any.
    #[cfg(feature = "gql")]
    pub(crate) fn produced_labels(&self) -> &[compact_str::CompactString] {
        match self {
            GraphStep::FlatMap(_, step) => step.produced_labels(),
            GraphStep::Map(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::SideEffectMut(_, _)
            | GraphStep::Init(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::As(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => &[],
        }
    }

    /// Labels this step requires to resolve, declared somewhere in the query, together with the
    /// step's own name for the diagnostic; see `GraphStepMap::required_labels`. Only `Map` steps
    /// (`select()`) report anything today.
    pub(crate) fn required_labels(
        &self,
    ) -> Option<(Vec<compact_str::CompactString>, &'static str)> {
        match self {
            GraphStep::Map(name, step) => step.required_labels().map(|labels| (labels, *name)),
            GraphStep::Init(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::As(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::SideEffectMut(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => None,
        }
    }

    /// The side-effect key this step declares (`aggregate`/`store`/`tree`), if any; see
    /// `GraphStepSideEffect::declares_side_effect_key`/`GraphStepBarrier::declares_side_effect_key`.
    pub(crate) fn declares_side_effect_key(&self) -> Option<&str> {
        match self {
            GraphStep::SideEffect(_, step) => step.declares_side_effect_key(),
            GraphStep::Barrier(_, step) => step.declares_side_effect_key(),
            GraphStep::FlatBarrier(_, step) => step.declares_side_effect_key(),
            GraphStep::Init(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::Map(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::As(_, _)
            | GraphStep::SideEffectMut(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => None,
        }
    }

    /// What running this step itself does besides reading the graph, its child traversals not
    /// included (see [`Self::has_effects`] for the whole subtree): it mutates the graph
    /// (`SideEffectMut`, `drop()`), or writes a side effect (`SideEffect` — `aggregate`, `store`,
    /// `subgraph`, `sideEffect(fn)`, `profile` — or a step declaring a side-effect key, such as
    /// `tree("x")`). The single classification behind both the path analysis' `PlanEffects` and
    /// the optimizer rules that must not move effectful steps.
    pub(crate) fn own_effects(&self) -> crate::traversal::optimizer::path_analysis::PlanEffects {
        let mut effects = crate::traversal::optimizer::path_analysis::PlanEffects::default();
        if self.mutates() {
            effects.mutates = true;
        } else if matches!(self, GraphStep::SideEffect(_, _))
            || self.declares_side_effect_key().is_some()
        {
            effects.writes_side_effects = true;
        }
        effects
    }

    /// Calls `visit` with every [`AccessRequest`](crate::graph::AccessRequest) running this
    /// step itself makes, its child traversals not included, and stops at the first error. The
    /// single step -> request mapping: the authorization check (`permission_check.rs`), the
    /// path analysis' `mutates` ([`Self::own_effects`], via [`Self::mutates`]) and the script
    /// DSL's `is_mutating()` all derive from it.
    ///
    /// - `add_v(labels)` / `add_e(label)`: `Create` on `Data { Vertex | Edge, label }`, one
    ///   request per statically known label (`None` when the label comes from a traversal or is
    ///   absent); the GQL `INSERT` steps `gql:insert_node(labels, ..)` /
    ///   `gql:insert_edge(label, ..)` ask exactly the same;
    /// - `merge_v`: `Read`, `Create` and `Update` on `Data { Vertex, None }` (it searches the
    ///   vertices before it writes); `merge_e`: `Read` on `Data { Edge, None }` and on
    ///   `Data { Vertex, None }` (it searches the edges and resolves its endpoint ids), then
    ///   `Create` and `Update` on `Data { Edge, None }`;
    /// - `property`, `property_json`, `remove_property`: `Update` on `Data` of the elements the
    ///   step receives as far as the plan states them (`flow`, [`AccessFlow`]): one request per
    ///   known label, `Data { None, None }` when nothing is known;
    /// - `add_label` / `drop_label`: `Update` on `Data { Vertex, label }`; `set_label`: `Update`
    ///   on `Data { Edge, label }`, the labels again from `flow`;
    /// - the GQL `SET` / `REMOVE` steps `gql:set` / `gql:remove`: `Update` per item on the data
    ///   of its target as the step's own static facts state it (`Data { Vertex, None }` for a
    ///   node, `Data { Edge, label }` per label the edge pattern states, `Data { None, None }`
    ///   when the kind is unknown), a label item `Update` on `Data { Vertex, None }` per label;
    ///   never from `flow` (the current object is not the target);
    /// - the GQL `MERGE` step `gql:merge`: `Create` per element its pattern can create
    ///   (`Data { Vertex, label }` per label, `Data { Vertex, None }` label-less,
    ///   `Data { Edge, label }`), then the `Update`s of its `ON CREATE` / `ON MATCH` items as
    ///   `gql:set` asks them; its match child's `Read`s come from the walk over its children;
    /// - `drop()`: `Delete` on `Data` of the elements it receives, like `property`;
    /// - the GQL `DELETE` step `gql:delete`: `Delete` per target as the step's own static facts
    ///   state it (`Data { Vertex, None }` for a node, `Data { Edge, label }` per label the edge
    ///   pattern states, `Data { None, None }` for a path, a list or an unknown kind), what
    ///   `drop()` asks on the same elements; `DETACH` asks nothing more;
    /// - `schema()`: `Read` on `Schema`;
    /// - `v()` / `e()`: `Read` on `Data { Vertex | Edge, None }`; `out`/`in`/`both` and
    ///   `shortest_path()`: `Read` on edges and on vertices; `out_e`/`in_e`/`both_e`: `Read` on edges;
    ///   `out_v`/`in_v`/`both_v`/`other_v`: `Read` on vertices; `gql:chain` (GQL hops walked
    ///   in one step) like `out`; `subgraph()`: `Read` on
    ///   vertices (it copies the endpoints of the edges it receives);
    /// - every other step: nothing. Only steps that reach graph data (sources, adjacency) ask
    ///   for a read; a value-only step (`has`, `values`, `limit`, `count`, `inject`, `math`,
    ///   modulators, ...) works on what earlier steps produced, so `g.inject(1, 2).sum()` needs
    ///   no permission. An element handle held from an earlier, allowed run is read without a
    ///   further request (`g.inject(v).values("name")`). The internal GQL steps (`gql:filter`,
    ///   `gql:project`, `gql:value`, `gql:order`, `gql:aggregate`, `gql:distinct`, `gql:bind`,
    ///   `gql:for`, `gql:trail`, `gql:not_self_loop`, the `gql:error` marker) are value-only too:
    ///   they read the
    ///   properties and labels of the elements the lowered `v()` / adjacency steps reached (and
    ///   asked `Read` for), like the `has()` / `values()` they stand for, so a GQL query asks
    ///   exactly what its Gremlin equivalent asks. `gql:lookup` reaches vertices of the graph
    ///   (a component found by id or index): `Read` on vertices, like the `v()` it replaces.
    ///   `gql:call_query` (a GQL `CALL` of a saved query, stage 3h) asks `Execute` on
    ///   `Definition { query, name }`, what `g.query(name)` asks first; the called query's
    ///   own reads and writes are its child traversal's, asked of the caller's authorizer.
    ///   A subquery (`EXISTS`, a pattern comprehension) a `gql:*` step evaluates is a child
    ///   traversal of that step, walked like any child (`child_traversals_mut`).
    ///
    /// Labels of reads are not reported (label-level read security is a later storage
    /// decorator, see `book/src/users_guide/permissions.md`).
    ///
    /// This form knows nothing about the step's input ([`AccessFlow::default`]); the
    /// authorization check walks a plan with [`Self::for_each_access_in`] and
    /// [`Self::access_flow_after`].
    pub(crate) fn for_each_access<E>(
        &self,
        visit: impl FnMut(crate::graph::AccessRequest<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.for_each_access_in(&AccessFlow::default(), visit)
    }

    /// [`Self::for_each_access`] for a step whose input the plan states as `flow` (the
    /// element kind and labels of the traversers reaching it): a write of the received
    /// elements (`property`, `drop()`, ...) names them.
    pub(crate) fn for_each_access_in<E>(
        &self,
        flow: &AccessFlow,
        mut visit: impl FnMut(crate::graph::AccessRequest<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        use crate::graph::{AccessRequest, Action, ElementKind, Resource};
        let vertex = Some(ElementKind::Vertex);
        let edge = Some(ElementKind::Edge);
        let read = |element| AccessRequest::new(Action::Read, Resource::data(element, None));
        // A write of the received elements (of the kind `element` when the step fixes it): one
        // request per label the flow knows.
        fn received<E>(
            flow: &AccessFlow,
            action: Action<'_>,
            element: Option<ElementKind>,
            visit: &mut impl FnMut(AccessRequest<'_>) -> Result<(), E>,
        ) -> Result<(), E> {
            let element = element.or(flow.element);
            if flow.labels.is_empty() || element != flow.element {
                return visit(AccessRequest::new(action, Resource::data(element, None)));
            }
            for label in &flow.labels {
                visit(AccessRequest::new(
                    action,
                    Resource::data(element, Some(label.as_str())),
                ))?;
            }
            Ok(())
        }
        match self {
            GraphStep::SideEffectMut(kind, step) => {
                let element = match *kind {
                    "add_v" | "merge_v" | "add_label" | "drop_label" | "gql:insert_node" => vertex,
                    "add_e" | "merge_e" | "set_label" | "gql:insert_edge" => edge,
                    _ => None,
                };
                match *kind {
                    // A GQL `INSERT` asks what its Gremlin twin `add_v(labels)` /
                    // `add_e(label)` asks, from the labels the pattern writes.
                    "add_v" | "add_e" | "gql:insert_node" | "gql:insert_edge" => {
                        let labels = step.static_labels();
                        if labels.is_empty() {
                            return visit(AccessRequest::new(
                                Action::Create,
                                Resource::data(element, None),
                            ));
                        }
                        for label in labels {
                            visit(AccessRequest::new(
                                Action::Create,
                                Resource::data(element, Some(label)),
                            ))?;
                        }
                        Ok(())
                    }
                    // A merge searches before it writes: `Read` on what it looks up (the
                    // vertices of `merge_v`; the edges of `merge_e` and the vertices its
                    // `Direction.out` / `Direction.in` ids name), so a policy denying reads
                    // cannot probe existence through a merge.
                    "merge_v" | "merge_e" => {
                        visit(read(element))?;
                        if element == edge {
                            visit(read(vertex))?;
                        }
                        visit(AccessRequest::new(
                            Action::Create,
                            Resource::data(element, None),
                        ))?;
                        visit(AccessRequest::new(
                            Action::Update,
                            Resource::data(element, None),
                        ))
                    }
                    // A GQL `SET` / `REMOVE` asks `Update` on the data of each item's target
                    // as its own static facts state it (the current object is not the target,
                    // so the flow says nothing about it): what `property()` /
                    // `remove_property()` / `add_label()` / `drop_label()` ask on the same
                    // elements.
                    #[cfg(feature = "gql")]
                    "gql:set" | "gql:remove" => {
                        let updates = step.gql_updates();
                        if updates.is_empty() {
                            return visit(AccessRequest::new(
                                Action::Update,
                                Resource::data(None, None),
                            ));
                        }
                        for (element, label) in updates {
                            visit(AccessRequest::new(
                                Action::Update,
                                Resource::data(element, label),
                            ))?;
                        }
                        Ok(())
                    }
                    // A GQL `MERGE` asks `Create` per element its pattern can create (as the
                    // INSERT of the same pattern) and the `Update`s of its `ON CREATE` /
                    // `ON MATCH` items (as `gql:set`); none without `ON` items, unlike
                    // `merge_v` (design C7 of stage 3e). The matcher's `Read`s and the
                    // creator's `Create`s are asked again by the walk over its children.
                    #[cfg(feature = "gql")]
                    "gql:merge" => {
                        for (element, label) in step.gql_creates() {
                            visit(AccessRequest::new(
                                Action::Create,
                                Resource::data(element, label),
                            ))?;
                        }
                        for (element, label) in step.gql_updates() {
                            visit(AccessRequest::new(
                                Action::Update,
                                Resource::data(element, label),
                            ))?;
                        }
                        Ok(())
                    }
                    _ => received(flow, Action::Update, element, &mut visit),
                }
            }
            GraphStep::Filter("drop", _) => received(flow, Action::Delete, None, &mut visit),
            // A GQL `DELETE` asks `Delete` on the data of each target as its own static facts
            // state it (the current object is not the target): what `drop()` asks on the same
            // elements. `DETACH` asks nothing more, like `drop()` of a vertex with its edges.
            #[cfg(feature = "gql")]
            GraphStep::FlatBarrier("gql:delete", step) => {
                let deletes = step.gql_deletes();
                if deletes.is_empty() {
                    return visit(AccessRequest::new(
                        Action::Delete,
                        Resource::data(None, None),
                    ));
                }
                for (element, label) in deletes {
                    visit(AccessRequest::new(
                        Action::Delete,
                        Resource::data(element, label),
                    ))?;
                }
                Ok(())
            }
            GraphStep::Barrier("infer_schema", _) => {
                visit(AccessRequest::new(Action::Read, Resource::Schema))
            }
            // A GQL call of a saved query (stage 3h) asks `Execute` on it, what `g.query(name)`
            // asks first; its body's requests are its child's, asked by the walk.
            #[cfg(feature = "gql")]
            GraphStep::FlatMap("gql:call_query", step) => match step.saved_query() {
                Some(name) => visit(AccessRequest::new(
                    Action::Execute,
                    Resource::definition(
                        Some(crate::graph::definition::DefinitionKind::QUERY),
                        Some(name),
                    ),
                )),
                None => Ok(()),
            },
            // `gql:lookup` (a GQL component started at the vertices one equality finds) reads
            // vertices like the `v()` it stands for.
            GraphStep::Init("v", _)
            | GraphStep::FlatMap("out_v" | "in_v" | "both_v" | "other_v" | "gql:lookup", _) => {
                visit(read(vertex))
            }
            GraphStep::Init("e", _) | GraphStep::FlatMap("out_e" | "in_e" | "both_e", _) => {
                visit(read(edge))
            }
            // `shortest_path()` walks edges to vertices like `both()` (its children's own
            // reads, the target scan's `v()` among them, come from the walk over children).
            // `gql:chain` (a run of GQL hops walked in one step, issue #38) reads what the
            // `out()` / `in()` steps it stands for read.
            GraphStep::FlatMap(
                "out" | "in" | "both" | "shortest_path" | "gql:chain" | "gql:shortest",
                _,
            ) => {
                visit(read(edge))?;
                visit(read(vertex))
            }
            GraphStep::SideEffect("subgraph", _) => visit(read(vertex)),
            // `embed` runs an embedder of the registry: `Execute` on it, for every embedder.
            GraphStep::Map("embed", step) => match step.embedder_name() {
                Some(name) => visit(AccessRequest::new(
                    Action::Execute,
                    Resource::Embedder { name },
                )),
                None => Ok(()),
            },
            // A text query embeds its text: `Execute` on each candidate embedder of its model.
            GraphStep::Map("similarity", step) => match step.text_query() {
                Some(query) => query.embedder_names().try_for_each(|name| {
                    visit(AccessRequest::new(
                        Action::Execute,
                        Resource::Embedder { name },
                    ))
                }),
                None => Ok(()),
            },
            GraphStep::FlatBarrier("nearest", step) => match step.text_query() {
                Some(query) => query.embedder_names().try_for_each(|name| {
                    visit(AccessRequest::new(
                        Action::Execute,
                        Resource::Embedder { name },
                    ))
                }),
                None => Ok(()),
            },
            // `inject(v)` of a vertex or edge value reaches the stored element of its id.
            GraphStep::Append(_, step) => {
                let (vertices, edges) = step.reads_elements();
                if vertices {
                    visit(read(vertex))?;
                }
                if edges {
                    visit(read(edge))?;
                }
                Ok(())
            }
            GraphStep::Init(_, _)
            | GraphStep::Map(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::As(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => Ok(()),
        }
    }

    /// What the plan states about the traversers leaving this step, given `flow` for the ones
    /// reaching it: the input of the next step for [`Self::for_each_access_in`].
    ///
    /// - `v()` / `merge_v()` and `out`/`in`/`both` and the endpoint steps yield vertices,
    ///   `add_v(labels)` and `gql:insert_node(labels, ..)` vertices with exactly these labels;
    ///   `gql:insert_edge(label, ..)` edges with the label; `e(labels)` / `add_e(label)` /
    ///   `merge_e()` / `out_e(labels)` / `in_e(labels)` / `both_e(labels)` yield edges (with
    ///   the labels when given);
    /// - `has_label(labels)` keeps the kind and, for edges, states the labels (an edge has
    ///   exactly one label, so a passing edge has one of them; a label set already stated
    ///   stays). A vertex has a label SET: `has_label("a")` says nothing about its other labels,
    ///   and a request naming only `a` would let a vertex labelled `{a, secret}` past a policy
    ///   that protects `secret`, so vertex labels are stated only where the plan gives all of
    ///   them (`add_v(labels)`);
    /// - every step that passes its input on unchanged keeps the flow: filters, side effects,
    ///   modulators, step labels, `identity()`, the ordering and windowing barriers
    ///   (`barrier`, `dedup`, `limit`, `order`, `range`, `sample`, `skip`, `tail`, the GQL
    ///   `gql:order`, `gql:distinct` and `gql:delete`; their
    ///   `Scope.local` forms are map steps) and the writes of the received
    ///   elements (`property`, ...); `add_label` / `drop_label` / `set_label` keep the kind but
    ///   forget the labels, and so do the GQL `gql:set` / `gql:remove` when an item changes
    ///   labels (otherwise they keep the flow);
    /// - every other step yields something the plan does not state ([`AccessFlow::default`]).
    ///
    /// A child traversal starts from [`AccessFlow::default`]: the check never assumes what a
    /// parent hands its children.
    pub(crate) fn access_flow_after(&self, flow: AccessFlow) -> AccessFlow {
        use crate::graph::ElementKind;
        let of = |element, labels: Option<&[String]>| AccessFlow {
            element: Some(element),
            labels: labels.unwrap_or_default().to_vec(),
        };
        match self {
            GraphStep::Init("v", _) => of(ElementKind::Vertex, None),
            GraphStep::Init("e", step) => of(ElementKind::Edge, step.labels()),
            GraphStep::FlatMap(
                "out" | "in" | "both" | "out_v" | "in_v" | "both_v" | "other_v" | "gql:lookup"
                | "gql:chain" | "gql:shortest",
                _,
            ) => of(ElementKind::Vertex, None),
            GraphStep::FlatMap("out_e" | "in_e" | "both_e", step) => {
                of(ElementKind::Edge, step.labels())
            }
            GraphStep::SideEffectMut("add_v" | "gql:insert_node", step) => AccessFlow {
                element: Some(ElementKind::Vertex),
                labels: step.static_labels().into_iter().map(String::from).collect(),
            },
            GraphStep::SideEffectMut("add_e" | "gql:insert_edge", step) => AccessFlow {
                element: Some(ElementKind::Edge),
                labels: step.static_labels().into_iter().map(String::from).collect(),
            },
            GraphStep::SideEffectMut("merge_v", _) => of(ElementKind::Vertex, None),
            GraphStep::SideEffectMut("merge_e", _) => of(ElementKind::Edge, None),
            GraphStep::SideEffectMut("add_label" | "drop_label" | "set_label", _) => AccessFlow {
                element: flow.element,
                labels: Vec::new(),
            },
            // A GQL `SET` / `REMOVE` passes its row on; a label item may change the labels of
            // the current object, so they are forgotten then (like `add_label`).
            #[cfg(feature = "gql")]
            GraphStep::SideEffectMut("gql:set" | "gql:remove", step) => {
                if step.gql_relabels() {
                    AccessFlow {
                        element: flow.element,
                        labels: Vec::new(),
                    }
                } else {
                    flow
                }
            }
            // A GQL `MERGE` yields its record (a row map, like a `CALL` record): the plan
            // states nothing about it.
            #[cfg(feature = "gql")]
            GraphStep::SideEffectMut("gql:merge", _) => AccessFlow::default(),
            GraphStep::Filter("has_label", step) => match step.labels() {
                Some(labels)
                    if flow.element == Some(ElementKind::Edge)
                        && flow.labels.is_empty()
                        && !labels.is_empty() =>
                {
                    AccessFlow {
                        element: flow.element,
                        labels: labels.to_vec(),
                    }
                }
                _ => flow,
            },
            GraphStep::Filter(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::SideEffectMut(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Map("identity", _)
            | GraphStep::FlatBarrier(
                "barrier" | "dedup" | "limit" | "order" | "range" | "sample" | "skip" | "tail"
                | "gql:order" | "gql:distinct",
                _,
            ) => flow,
            // A GQL `DELETE` passes its rows on unchanged (their current objects may be
            // removed, but the plan states the same kind and labels for them).
            #[cfg(feature = "gql")]
            GraphStep::FlatBarrier("gql:delete", _) => flow,
            // The GQL row of an aggregation, the element a variable holds and the items of a
            // `FOR` list: the plan states none of them. No GQL write reads this flow: the GQL
            // `INSERT` steps (`gql:insert_node`, `gql:insert_edge`) state the element they
            // create from the labels the pattern writes (above), and a GQL write of an element
            // a variable holds states its kind and labels from its own static data
            // (`gql:set` / `gql:remove`, `gql_updates`).
            GraphStep::FlatBarrier("gql:aggregate", _)
            | GraphStep::FlatMap("gql:bind" | "gql:for", _) => AccessFlow::default(),
            GraphStep::Init(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::Map(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Count(_, _) => AccessFlow::default(),
        }
    }

    /// Whether running this step itself changes the graph: one of its requests
    /// ([`Self::for_each_access`]) writes data or the schema.
    pub(crate) fn mutates(&self) -> bool {
        self.for_each_access(|request| {
            if request.writes_graph() {
                Err(())
            } else {
                Ok(())
            }
        })
        .is_err()
    }

    /// Whether any of `steps` or of their child traversals, at any depth, mutates the graph
    /// ([`Self::mutates`]): a plan that writes.
    pub(crate) fn any_mutates(steps: &mut [GraphStep<'g, S>]) -> bool {
        steps.iter_mut().any(|step| {
            step.mutates()
                || step
                    .child_traversals_mut()
                    .into_iter()
                    .any(|child| Self::any_mutates(&mut child.steps))
        })
    }

    /// Whether running this step can be observed other than through its output stream: the step
    /// itself or any child traversal it holds, at any depth, mutates the graph or writes a side
    /// effect ([`Self::own_effects`]). How often and in which order such a step runs is part of
    /// the query's result (`g.V().filter(__.aggregate("x")).hasLabel("software").cap("x")`), so
    /// an optimizer rule must never reorder other steps across it or move it.
    pub(crate) fn has_effects(&mut self) -> bool {
        let own = self.own_effects();
        own.mutates
            || own.writes_side_effects
            || self
                .child_traversals_mut()
                .into_iter()
                .any(|child| child.steps.iter_mut().any(GraphStep::has_effects))
    }

    /// The static, `&'static str` kind name behind this step's category constructor (e.g.
    /// `"values"`, `"select"`), without formatting (`get_name()` may `format!`). Used by the
    /// plan-time "undeclared label" check to recognize steps that can turn any incoming value
    /// into a map/object shape a later `select()` might legitimately read a key from.
    pub(crate) fn kind_name(&self) -> &'static str {
        match self {
            GraphStep::Init(n, _)
            | GraphStep::Append(n, _)
            | GraphStep::Map(n, _)
            | GraphStep::FlatMap(n, _)
            | GraphStep::Barrier(n, _)
            | GraphStep::FlatBarrier(n, _)
            | GraphStep::Filter(n, _)
            | GraphStep::SideEffect(n, _)
            | GraphStep::SideEffectMut(n, _)
            | GraphStep::Modulator(n, _)
            | GraphStep::Count(n, _) => n,
            GraphStep::As(_, _) => "as",
        }
    }

    /// Analyses the child traversals of this step; see `GraphStepMap::analyze_nested_paths`.
    pub(crate) fn analyze_nested_paths(
        &mut self,
        analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        match self {
            GraphStep::Init(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::Append(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::Map(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::FlatMap(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::Barrier(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::FlatBarrier(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::Filter(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::As(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::SideEffect(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::SideEffectMut(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::Modulator(_, step) => step.analyze_nested_paths(analysis, downstream),
            GraphStep::Count(_, step) => step.analyze_nested_paths(analysis, downstream),
        }
    }

    /// Whether the executor skips this step entirely when a fused `count()` follows it.
    pub(crate) fn skipped_before_count(&self) -> bool {
        match self {
            GraphStep::Map(_, step) => !step.may_filter(),
            GraphStep::Barrier(_, _) => true,
            _ => false,
        }
    }

    /// Whether this step starts new paths, so nothing upstream of it survives into its outputs.
    pub(crate) fn resets_path(&self) -> bool {
        matches!(
            self,
            GraphStep::Barrier(_, _)
                | GraphStep::Count(_, _)
                | GraphStep::FlatBarrier("gql:aggregate", _)
        )
    }

    /// Whether the step passes the values of its input stream through (filters, labels,
    /// side effects, modulators, `inject()` appending to the stream): the run's estimated memory
    /// (`traversal/run_memory.rs`) keeps the values charged before it. A step that replaces
    /// the values (`Map`, `FlatMap`, barriers, a mid-traversal `v()`, a fused count) releases
    /// them at its boundary. A static fact of the category, so no element is ever re-estimated
    /// (user decision Q2 of stage S3).
    pub(crate) fn keeps_values(&self) -> bool {
        match self {
            GraphStep::Init(_, _)
            | GraphStep::Map(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Count(_, _) => false,
            GraphStep::Append(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::As(_, _)
            | GraphStep::SideEffect(_, _)
            | GraphStep::SideEffectMut(_, _)
            | GraphStep::Modulator(_, _) => true,
        }
    }

    /// Whether what the step charges to the run's estimated memory is held until the run ends
    /// (side-effect steps keep their buckets for `cap()`/`select()`), rather than by the stream.
    pub(crate) fn holds_values_for_the_run(&self) -> bool {
        match self {
            GraphStep::SideEffect(_, _) | GraphStep::SideEffectMut(_, _) => true,
            GraphStep::Init(_, _)
            | GraphStep::Append(_, _)
            | GraphStep::Map(_, _)
            | GraphStep::FlatMap(_, _)
            | GraphStep::Barrier(_, _)
            | GraphStep::FlatBarrier(_, _)
            | GraphStep::Filter(_, _)
            | GraphStep::As(_, _)
            | GraphStep::Modulator(_, _)
            | GraphStep::Count(_, _) => false,
        }
    }

    /// Whether this step genuinely owns new heap data at the end of its execution — see
    /// `GraphStepMap::materializes` and its siblings. `Modulator` never materializes (it doesn't
    /// execute independently); `Count`'s fused output is a scalar, so it doesn't either.
    ///
    /// Only called from the `alloc-tracking`-off (estimation) path in `source.rs`'s
    /// `step_memory_metrics` — with the feature on, every step's real allocator delta is measured
    /// directly instead, so this and every trait-level `materializes()` override go unreferenced in
    /// that build; `cfg_attr` silences the resulting dead-code warning without deleting the method,
    /// which the estimation path (any consumer built without `alloc-tracking`) still needs.
    #[cfg_attr(feature = "alloc-tracking", allow(dead_code))]
    pub(crate) fn materializes(&self) -> bool {
        match self {
            GraphStep::Init(_, step) => step.materializes(),
            GraphStep::Append(_, step) => step.materializes(),
            GraphStep::Map(_, step) => step.materializes(),
            GraphStep::FlatMap(_, step) => step.materializes(),
            GraphStep::Barrier(_, step) => step.materializes(),
            GraphStep::FlatBarrier(_, step) => step.materializes(),
            GraphStep::Filter(_, step) => step.materializes(),
            GraphStep::As(_, step) => step.materializes(),
            GraphStep::SideEffect(_, step) => step.materializes(),
            GraphStep::SideEffectMut(_, step) => step.materializes(),
            GraphStep::Modulator(_, _) => false,
            GraphStep::Count(_, _) => false,
        }
    }
}

/// The canonical rendering (see [`GraphStep::get_name`]).
impl<'g, S: GraphStorage + 'g> fmt::Display for GraphStep<'g, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.get_name())
    }
}

/// For debugging only: the canonical rendering, so a `{:?}` of a plan stays readable.
impl<'g, S: GraphStorage + 'g> fmt::Debug for GraphStep<'g, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.get_name())
    }
}

pub(crate) trait GraphStepCount<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    fn clone_box(&self) -> Box<dyn GraphStepCount<'g, S> + 'g>;
}

pub(crate) trait GraphStepModulator<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    /// The argument list of a `from()`/`to()` modulator, taken once; `None` for every other
    /// modulator.
    fn get_args(&mut self) -> Option<Vec<crate::value::EndpointArg>> {
        None
    }
    fn get_by(&mut self) -> Option<By<'g, S>> {
        None
    }
    /// The option of a step-level `with(WithOptions..)` modulator, taken once like
    /// [`get_by`](Self::get_by); `None` for every other modulator.
    fn get_with_option(
        &mut self,
    ) -> Option<(crate::value::WithOptions, Option<crate::value::WithOptions>)> {
        None
    }
    /// The child traversal of a `from(__...)`/`to(__...)` modulator, taken once like
    /// [`get_args`](Self::get_args); `None` for every other modulator.
    fn get_traversal(&mut self) -> Option<AnonymousTraversal<'g, S>> {
        None
    }
    /// The option of a step-level `with(ShortestPath..)` modulator, taken once like
    /// [`get_by`](Self::get_by); `None` for every other modulator.
    fn get_shortest_path_option(
        &mut self,
    ) -> Option<(crate::value::ShortestPath, ShortestPathArg<'g, S>)> {
        None
    }
    /// Fails when the executor reaches this modulator; only the marker of a `by()` no step took
    /// (`StepByRejected`) overrides it.
    fn check(&self) -> TraverserResult<()> {
        Ok(())
    }
    /// Renames the empty traversal a rejected modulator with no step before it reports (`__`)
    /// to `root`; only that marker (`StepModulatorRejected`) overrides it. Used when the steps
    /// of a root traversal were built through the anonymous-traversal builders (the script DSL
    /// lowering, see `GraphTraversalSource::adopt_lowered`).
    fn rename_root(&mut self, _root: &'static str) {}
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    fn clone_box(&self) -> Box<dyn GraphStepModulator<'g, S> + 'g>;
}

pub(crate) trait GraphStepSideEffectMut<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    /// The labels of the element this step creates when the plan names them (`add_v("person")`),
    /// for its authorization requests ([`GraphStep::for_each_access`]); empty when there are
    /// none or they come from a traversal.
    fn static_labels(&self) -> Vec<&str> {
        Vec::new()
    }
    /// Pins the time `defaultFunction` `now`/`today` use for the elements this step creates
    /// (the script DSL's evaluation `now()`). The default ignores it: a step that creates no
    /// element.
    #[cfg_attr(not(feature = "script"), allow(dead_code))]
    fn set_create_time(&mut self, _now: crate::value::temporal::DateTime) {}
    /// The data a GQL `SET` / `REMOVE` step (`gql:set`, `gql:remove`) updates, from its own
    /// static target facts, never from the flow (the current object is not the target): one
    /// `(element kind, label)` per request, in item order ([`GraphStep::for_each_access_in`]).
    /// Empty by default; only with the `gql` feature.
    #[cfg(feature = "gql")]
    fn gql_updates(&self) -> Vec<(Option<crate::graph::ElementKind>, Option<&str>)> {
        Vec::new()
    }
    /// Whether a GQL `SET` / `REMOVE` step changes labels: the flow after it forgets its
    /// labels ([`GraphStep::access_flow_after`]). `false` by default; only with `gql`.
    #[cfg(feature = "gql")]
    fn gql_relabels(&self) -> bool {
        false
    }
    /// The elements a GQL `MERGE` step (`gql:merge`) can create, from its pattern: one
    /// `(element kind, label)` per `Create` request ([`GraphStep::for_each_access_in`]). Empty
    /// by default; only with the `gql` feature.
    #[cfg(feature = "gql")]
    fn gql_creates(&self) -> Vec<(Option<crate::graph::ElementKind>, Option<&str>)> {
        Vec::new()
    }
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Option<Traverser<S>>,
    ) -> TraverserResult<Vec<Traverser<S>>>;
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `from()`/`to()` argument list holding a vertex value (TinkerPop's
    /// `from(Vertex)`). The default rejects it; only `add_e()` takes one.
    fn push_modulator_endpoints(
        &mut self,
        _args: Vec<crate::value::EndpointArg>,
        _modulator_name: &str,
    ) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `from(__...)`/`to(__...)` child traversal. The default rejects it; only
    /// `add_e()` takes one (its endpoint is the traversal's first result).
    fn push_modulator_traversal(
        &mut self,
        _child: AnonymousTraversal<'g, S>,
        _modulator_name: &str,
    ) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The step labels whose every occurrence this step reads (a GQL write step whose values
    /// read a group variable); see [`GraphStepFilter::history_labels`]. Empty by default; only
    /// with the `gql` feature.
    #[cfg(feature = "gql")]
    fn history_labels(&self) -> &[compact_str::CompactString] {
        &[]
    }
    /// Whether each output object is a new path position. Steps that return their input element,
    /// such as `property()`, override it with `false`.
    fn extends_path(&self) -> bool {
        true
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// The element-creating step (`addV()`/`addE()`) behind this step, so a following
    /// `property(T.id|T.label, v)` can fold into it (TinkerPop folds `property()` calls that
    /// directly follow an add step into it). Every other step keeps the default `None`.
    fn as_add_element_mut(&mut self) -> Option<&mut dyn AddElementStep<'g, S>> {
        None
    }
    /// For a plain `property(name, constant)` step: the key and the constant value, so the
    /// `add_property_fold` optimizer rule can fold it into the preceding add step. Every other
    /// step, and every `property()` form whose semantics folding could not reproduce exactly
    /// (a traversal value, a `Cardinality`, a `jpath` key), keeps the default `None`.
    fn constant_property(&self) -> Option<(&compact_str::CompactString, &crate::ElementProperty)> {
        None
    }
    /// The merge step (`mergeV()`/`mergeE()`) behind this step, so a following
    /// `option(Merge.x, ..)` can attach to it. Every other step keeps the default `None`.
    fn as_merge_mut(&mut self) -> Option<&mut dyn sideeffect_steps::merge_map::MergeStep<'g, S>> {
        None
    }
    /// A problem found when the step was built (e.g. an invalid constant merge map), raised by
    /// the plan-time validation pass before execution, even when no traverser reaches the step.
    fn plan_check(&self) -> TraverserResult<()> {
        Ok(())
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    fn clone_box(&self) -> Box<dyn GraphStepSideEffectMut<'g, S> + 'g>;
}

/// The user-supplied id of the element an add step creates, from a folded `property(T.id, v)`:
/// a constant, or a child traversal run on the traverser reaching the add step (TinkerPop's
/// `AddVertexStep`/`AddEdgeStep` parameters are evaluated per traverser), whose first result
/// is converted like the constant (a string as-is, an integer as its decimal string).
pub(crate) enum AddElementId<'g, S: GraphStorage + 'g> {
    Constant(compact_str::CompactString),
    Traversal(AnonymousTraversal<'g, S>),
}

impl<'g, S: GraphStorage + 'g> Clone for AddElementId<'g, S> {
    fn clone(&self) -> Self {
        match self {
            AddElementId::Constant(id) => AddElementId::Constant(id.clone()),
            AddElementId::Traversal(traversal) => AddElementId::Traversal(traversal.clone()),
        }
    }
}

impl<'g, S: GraphStorage + 'g> fmt::Display for AddElementId<'g, S> {
    /// `.property(T.id, ..)` as written after the add step.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AddElementId::Constant(id) => write!(
                f,
                ".property(T.id, {})",
                crate::value::literal::rhai_string(id)
            ),
            AddElementId::Traversal(traversal) => write!(f, ".property(T.id, {traversal})"),
        }
    }
}

impl<'g, S: GraphStorage + 'g> AddElementId<'g, S> {
    /// The child traversal, if the id comes from one.
    pub(crate) fn child_mut(&mut self) -> Option<&mut AnonymousTraversal<'g, S>> {
        match self {
            AddElementId::Constant(_) => None,
            AddElementId::Traversal(traversal) => Some(traversal),
        }
    }

    /// The id for the element created for `parent`: the constant, or the first result of the
    /// traversal run on `parent`, which must be a string or an integer (no result or another
    /// value fails naming `property(T.id, ..)`).
    pub(crate) fn resolve(
        &self,
        context: &mut TraverserContext<'_, S>,
        parent: &Traverser<S>,
    ) -> TraverserResult<compact_str::CompactString> {
        let traversal = match self {
            AddElementId::Constant(id) => return Ok(id.clone()),
            AddElementId::Traversal(traversal) => traversal,
        };
        let failed = |found: String| {
            Box::new(crate::error::TraverserError::QueryExecution {
                query: TOKEN_ID_TRAVERSAL_QUERY.to_string(),
                reason: format!(
                    "the id traversal of property(T.id, {traversal}) returned {found}; an id is \
                     a string or an integer"
                ),
            })
        };
        let Some(found) = traversal.first(context, parent)? else {
            return Err(failed("no result".to_string()));
        };
        let value = found.value.to_stream_property(context.storage)?;
        match &value {
            crate::ElementProperty::String(text) => return Ok(text.clone()),
            crate::ElementProperty::Number(number) => {
                if let Some(int) = number.as_i64() {
                    return Ok(compact_str::format_compact!("{int}"));
                }
            }
            _ => {}
        }
        Err(failed(format!(
            "{} (a {})",
            crate::value::literal::rhai_literal(&value),
            crate::graph::schema::value_type_name(&value)
        )))
    }
}

/// The `query` of the [`crate::error::TraverserError::QueryExecution`] a failing
/// `property(T.id, traversal)` raises; its `help()` arm matches it.
pub(crate) const TOKEN_ID_TRAVERSAL_QUERY: &str = "property(T.id, traversal)";

/// An element-creating step that `property(T.id, v)` / `property(T.label, v)` can fold into.
pub(crate) trait AddElementStep<'g, S: GraphStorage + 'g> {
    /// Sets the user-supplied id of the element this step creates.
    fn set_id(&mut self, id: AddElementId<'g, S>);
    /// Replaces the label of the element this step creates; `false` when the step cannot take a
    /// label this way (`addE()`, whose label comes from `addE(label)`).
    fn set_label(&mut self, label: compact_str::CompactString) -> bool;
    /// For `property(T.label, traversal)`: the step that replaces this one, creating the same
    /// element with its label taken from `label` (`addV(traversal)`); `None` when the step
    /// cannot take a label this way (`addE()`, `addV(traversal)` itself).
    fn with_label_traversal(
        &mut self,
        label: AnonymousTraversal<'g, S>,
    ) -> Option<Box<dyn GraphStepSideEffectMut<'g, S> + 'g>> {
        let _ = label;
        None
    }
    /// Adds a property the element is created with (the `add_property_fold` rule). A key that
    /// is already present is overwritten, so the last `property()` of a key wins, exactly as the
    /// unfused sequence would leave it.
    fn fold_property(&mut self, key: compact_str::CompactString, value: crate::ElementProperty);
}

pub(crate) trait GraphStepSideEffect<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    /// Mutates `context.side_effect` (or runs some other non-transforming side operation);
    /// `source` continues downstream unchanged either way. Fallible because a `.by(...)`
    /// modulator (`aggregate()`/`store()`) resolves and materializes a value, which can fail the
    /// same way `group()`/`fold()`'s `.by()` resolution can.
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: &Traverser<S>,
    ) -> TraverserResult<()>;
    /// Called once after `process` has seen every traverser of one batch (one execution of the
    /// step; a `local()` child runs it once per traverser). The default does nothing;
    /// `aggregate()` folds the batch into a reduced side effect here.
    fn finish_batch(&self, _context: &mut TraverserContext<'_, S>) -> TraverserResult<()> {
        Ok(())
    }
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// The side-effect key this step populates (`aggregate("key")`/`store("key")`), if any — a
    /// second way, besides `as()`, that a label read by `select()`/`cap()`/
    /// `where(within(...))` can be declared somewhere in the query. `None` for every step that
    /// isn't a keyed side effect.
    fn declares_side_effect_key(&self) -> Option<&str> {
        None
    }
    /// Registers the (empty) bucket of [`Self::declares_side_effect_key`] before the step
    /// processes its first traverser, so `cap(key)` of a step that ran but collected nothing
    /// (an empty upstream, or a `by()` that resolved no value) reads the empty collection, as in
    /// TinkerPop. An existing bucket (a `withSideEffect` seed, a `Set`, an earlier fill) is never
    /// touched, and the common path only does a `contains_key`.
    fn declare_side_effect(
        &self,
        side_effect: &mut std::collections::HashMap<
            compact_str::CompactString,
            crate::traversal::side_effect::SideEffectValue<S>,
        >,
    ) {
        if let Some(key) = self.declares_side_effect_key()
            && !side_effect.contains_key(key)
        {
            side_effect.insert(
                compact_str::CompactString::new(key),
                crate::traversal::side_effect::SideEffectValue::list(Vec::new()),
            );
        }
    }
    fn clone_box(&self) -> Box<dyn GraphStepSideEffect<'g, S> + 'g>;
}

pub(crate) trait GraphStepAs<'g, S: GraphStorage + 'g>: Send + Sync + fmt::Display {
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: &mut Traverser<S>,
    ) -> TraverserResult<()>;
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The labels this step attaches to the current path position.
    fn step_labels(&self) -> Option<&std::sync::Arc<[compact_str::CompactString]>> {
        None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    fn clone_box(&self) -> Box<dyn GraphStepAs<'g, S> + 'g>;
}

/// One `limit(n)`, valid `range(low, high)` or `skip(n)` step, as the `source_filter_pushdown`
/// rule reads it to bound the scan of a leading `v()`/`e()` before it
/// ([`GraphStepFlatBarrier::source_window_part`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowPart {
    /// `limit(n)`.
    Limit(u64),
    /// `range(low, high)`; `high == None` is TinkerPop's `-1` (unbounded).
    Range(u64, Option<u64>),
    /// `skip(n)`.
    Skip(u64),
}

impl WindowPart {
    /// `(skip, take)` of the step on its own; `take == None` is unbounded.
    fn bounds(self) -> (u64, Option<u64>) {
        match self {
            WindowPart::Limit(n) => (0, Some(n)),
            WindowPart::Range(low, high) => (low, high.map(|high| high.saturating_sub(low))),
            WindowPart::Skip(n) => (n, None),
        }
    }
}

/// The bound of a sorting step that a run of `limit()`/`range()`/`skip()` steps directly follows
/// (the `top_k` optimizer rule, [`GraphStepFlatBarrier::set_top_k`]): the slice takes at most the
/// first `keep` units of the sorted stream (`skip + take`), so the sort keeps only those
/// ([`top_k::TopK`]). The slice steps stay in the plan and cut as before; rendered
/// `order().by("age", desc) [top 10]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopKBound {
    /// The units the sorting step keeps.
    pub(crate) keep: u64,
}

impl TopKBound {
    /// The bound of the slice `parts` (in plan order) take; `None` for an unbounded tail.
    pub(crate) fn of(parts: &[WindowPart]) -> Option<Self> {
        SourceWindow::of(parts).map(|window| Self {
            keep: window.stop_after,
        })
    }

    /// The sorting step's rendering suffix: ` [top 10]`.
    pub(crate) fn render(&self) -> String {
        format!(" [top {}]", self.keep)
    }
}

/// The scan bound of a leading `v()`/`e()` that a run of `limit()`/`range()`/`skip()` steps
/// directly follows (issue #39): those steps keep at most the first `stop_after` elements of the
/// source's stream, so the scan stops once it has produced that many, and its cost no longer
/// grows with the graph. The steps themselves stay in the plan and take their slice exactly as
/// before; the source emits traversers of bulk 1, so counting elements is counting units. A
/// source that receives traversers (mid-traversal) ignores the bound: the steps slice the cross
/// product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceWindow {
    /// The most elements the scan produces.
    pub(crate) stop_after: u64,
}

impl SourceWindow {
    /// The bound of the slice `parts` (in plan order) take; `None` when they keep an unbounded
    /// tail (only `skip()` / `range(low, -1)`), which no scan can stop early for.
    pub(crate) fn of(parts: &[WindowPart]) -> Option<Self> {
        let mut skip: u64 = 0;
        let mut take: Option<u64> = None;
        for part in parts {
            let (more_skip, more_take) = part.bounds();
            let remaining = take.map(|take| take.saturating_sub(more_skip));
            skip = skip.saturating_add(more_skip);
            take = match (remaining, more_take) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, b) => b,
            };
        }
        take.map(|take| Self {
            stop_after: skip.saturating_add(take),
        })
    }

    /// The source's rendering suffix: ` [stops after 10]`.
    pub(crate) fn render(&self) -> String {
        format!(" [stops after {}]", self.stop_after)
    }

    /// The most elements the scan can produce, capped at `n` (a reservation hint).
    pub(crate) fn cap(&self, n: usize) -> usize {
        n.min(usize::try_from(self.stop_after).unwrap_or(usize::MAX))
    }
}

/// The running count of a scan against its [`SourceWindow`].
///
/// The elements left to produce are a plain number, `u64::MAX` without a window (no scan
/// produces that many), so the per-element check of every scan loop is one comparison and one
/// subtraction, with no branch on whether a window exists.
pub(crate) struct WindowCursor {
    left: u64,
}

impl WindowCursor {
    /// A cursor at the start of `window`; no window admits everything.
    pub(crate) fn new(window: Option<&SourceWindow>) -> Self {
        Self {
            left: window.map_or(u64::MAX, |window| window.stop_after),
        }
    }

    /// Whether the scan has produced as many elements as the bound allows: it stops.
    #[inline(always)]
    pub(crate) fn done(&self) -> bool {
        self.left == 0
    }

    /// Counts one element the scan produces (only called while not [`Self::done`]).
    #[inline(always)]
    pub(crate) fn admit(&mut self) {
        self.left = self.left.saturating_sub(1);
    }
}

/// A `has(key, value)` condition folded into a `v()`/`e()` source step: the element must carry
/// the property `key` (a literal name, never a jpath) equal to `value`, with exactly the equality
/// of the `has` step ([`filter_steps::step_has::vertex_has`]/`edge_has`), so folding never changes
/// a result. Checked while the source scans, before a traverser exists, through the condition's
/// own key-position cache (perf wave 3 E6: every scan path reads it, so consecutive elements with
/// the same key layout skip the key scan; same answers, see `KeyPositionCache`).
///
/// Perf wave 3 E7: the pushed equality of a GQL node pattern (`MATCH (p:Person {id: $id})`, a
/// `has(key, P.eq(value))` step built by the GQL lowering) folds too, keeping the equality of
/// that step ([`Self::compared`]: `1` equals `1.0`); it renders as `.has("id", P.eq(1))`.
#[derive(Debug, Clone)]
pub(crate) struct PropertyFilter {
    pub(crate) key: String,
    pub(crate) value: crate::value::ElementProperty,
    /// `Some`: the equality of `has(key, P.eq(operand))` (`predicate::stored_equals`), folded
    /// from a GQL pushed comparison; `None`: the equality of `has(key, value)`.
    compared: Option<crate::value::PValue>,
    cache: crate::value::property_map::KeyPositionCache,
}

impl PropertyFilter {
    /// The condition `key == value`.
    pub(crate) fn new(key: String, value: crate::value::ElementProperty) -> Self {
        let cache = crate::value::property_map::KeyPositionCache::new(&key);
        Self {
            key,
            value,
            compared: None,
            cache,
        }
    }

    /// The condition of `has(key, P.eq(operand))` with its equality (`1` equals `1.0`); `value`
    /// is the operand as the stored value an index keys (`step_has_p::index_operand`). Only a
    /// string, a number (never `NaN`) or a boolean operand folds; `None` for any other.
    pub(crate) fn compared(
        key: String,
        value: crate::value::ElementProperty,
        operand: crate::value::PValue,
    ) -> Option<Self> {
        use crate::value::PValue;
        let foldable = match &operand {
            PValue::String(_) | PValue::Boolean(_) => true,
            PValue::Number(number) => !number.as_f64().is_some_and(f64::is_nan),
            PValue::Uuid(_) | PValue::Null | PValue::Temporal(_) | PValue::Vector(_) => false,
        };
        foldable.then(|| {
            let cache = crate::value::property_map::KeyPositionCache::new(&key);
            Self {
                key,
                value,
                compared: Some(operand),
                cache,
            }
        })
    }

    /// The operand of a condition with the equality of `P.eq` ([`Self::compared`]).
    pub(crate) fn compared_operand(&self) -> Option<&crate::value::PValue> {
        self.compared.as_ref()
    }

    /// Whether the property map `properties` satisfies the condition.
    #[inline(always)]
    fn holds(&self, properties: &crate::value::PropertyMap) -> bool {
        match &self.compared {
            None => properties
                .get_cached(&self.key, &self.cache)
                .is_some_and(|stored| stored.eq(&self.value)),
            Some(operand) => self.holds_compared(properties, operand),
        }
    }

    /// [`Self::holds`] of a condition with the equality of `P.eq` ([`Self::compared`]). Kept
    /// out of line: inlined into every scan of `execute_init_step` it changed that function's
    /// code enough to slow its unfiltered scans by 7 % (`v().aggregate("all").cap("all")`,
    /// perf wave 3 F).
    #[inline(never)]
    fn holds_compared(
        &self,
        properties: &crate::value::PropertyMap,
        operand: &crate::value::PValue,
    ) -> bool {
        properties
            .get_cached(&self.key, &self.cache)
            .is_some_and(|stored| crate::value::predicate::stored_equals(stored, operand))
    }

    /// Whether vertex `node` satisfies every condition of `filters` (stops at the first miss);
    /// the property map is read once.
    #[inline(always)]
    pub(crate) fn all_vertex<S: GraphStorage>(
        filters: &[PropertyFilter],
        storage: &S,
        node: S::VertexId,
    ) -> Result<bool, crate::error::GraphError> {
        if filters.is_empty() {
            return Ok(true);
        }
        let Some(properties) = storage.vertex_properties(node)? else {
            return Ok(false);
        };
        Ok(filters.iter().all(|filter| filter.holds(properties)))
    }

    /// Whether edge `edge` satisfies every condition of `filters` (stops at the first miss);
    /// the property map is read once.
    #[inline(always)]
    pub(crate) fn all_edge<S: GraphStorage>(
        filters: &[PropertyFilter],
        storage: &S,
        edge: S::EdgeId,
    ) -> Result<bool, crate::error::GraphError> {
        if filters.is_empty() {
            return Ok(true);
        }
        let Some(properties) = storage.edge_properties(edge)? else {
            return Ok(false);
        };
        Ok(filters.iter().all(|filter| filter.holds(properties)))
    }
}

/// The property index a `v()`/`e()` source reads instead of its label buckets (set by the
/// `property_index` rule, book page "Property Indexes"): the candidates are the elements of
/// each source label whose `key` lies in one of `ranges` (a superset), or with `label_less` the
/// elements of the label-less index on `key` (every element of the kind; the source then keeps
/// only those carrying one of its labels, if it has any). The source checks its folded
/// conditions on each candidate, and the condition the index serves stays in the plan when it
/// is a `has(key, P)` step, so the result never differs from the label scan; except the
/// condition the index answers EXACTLY ([`Self::answered`]), whose re-check the rule dropped.
#[derive(Debug, Clone)]
pub(crate) struct IndexAccess {
    /// The top-level property key of the index.
    pub(crate) key: String,
    /// The transform of the index (`None`: the plain index on the value).
    pub(crate) transform: Option<crate::graph::PropertyIndexTransform>,
    /// The slices of the index to read (several for `P.within` and `P.outside`).
    pub(crate) ranges: Vec<crate::graph::PropertyIndexRange>,
    /// Whether it reads the label-less index on `key` (design D1/D2) instead of one index per
    /// source label.
    pub(crate) label_less: bool,
    /// The condition the index answers exactly and no longer re-checked (`None`: every
    /// condition is re-checked on each candidate). Set only in a plan that does not write, on a
    /// storage claiming `StorageCapabilities::exact_property_index_lookups`, for a
    /// proven-exact shape (the `property_index` rule's `exact_shape`). The candidates then
    /// satisfy it by construction: `index_vertices`/`index_edges` (`traversal/source.rs`) fall
    /// back to a scan checking it ([`Self::holds`]) when the storage does not serve the index
    /// after all.
    pub(crate) answered: Option<Answered>,
    /// Whether the number of elements the source yields is the number of entries in the one
    /// slice of `ranges` (an answered condition, no other folded condition, and either a
    /// label-less index read by a source without labels or the index of the source's one
    /// label): `count_pushdown` may then fuse a `count()` that the storage answers from the
    /// postings ([`GraphStorage::count_by_property_index`]).
    ///
    /// [`GraphStorage::count_by_property_index`]: crate::graph::GraphStorage::count_by_property_index
    pub(crate) countable: bool,
}

/// What the storage declined at run time of what an [`IndexAccess`] planned, recorded once per
/// execution of the source step and shown only by `.profile()` ([`IndexAccess::declined_name`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct IndexDeclined {
    /// A lookup answered `None`: the source scanned its labels' elements (every element without
    /// labels) instead of reading the index.
    pub(crate) lookup: bool,
    /// The fused `count()` was not answered from the postings
    /// ([`GraphStorage::count_by_property_index`] answered `None`): the source counted its
    /// candidates.
    ///
    /// [`GraphStorage::count_by_property_index`]: crate::graph::GraphStorage::count_by_property_index
    pub(crate) count: bool,
}

/// Which condition an exact [`IndexAccess`] answers.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Answered {
    /// The folded `has(key, value)` of the source with the access's key and value: the source
    /// skips it on the index's candidates (it still shows it).
    Folded,
    /// A filter step removed from the plan, as it rendered (`has("tags",
    /// __.unfold().is("x"))`): the source shows it after its folded conditions.
    Step(String),
}

impl IndexAccess {
    /// `[index: vertex person.title, vertex employee.title]`: what `.profile()` shows; an index
    /// with a transform names it (`[index: vertex person.name to_lower]`); a label-less one is
    /// `[index: vertex name, any label]` (design D17), also when a labelled source reads it.
    /// An answered condition (no re-check) adds `, exact` inside the brackets; `count` (a fused
    /// `count()` answered from the postings) appends `[count from index]`. `declined` states
    /// what the storage declined at run time (`.profile()` only, [`Self::declined_name`]): a
    /// declined lookup adds `, declined, scanned` inside the brackets, a declined count turns
    /// the suffix into `[count from index declined]`.
    pub(crate) fn render(
        &self,
        element: &str,
        labels: Option<&[String]>,
        count: bool,
        declined: IndexDeclined,
    ) -> String {
        let suffix = match &self.transform {
            Some(transform) => format!(" {transform}"),
            None => String::new(),
        };
        let counted = match (count, declined.count) {
            (false, _) => "",
            (true, false) => " [count from index]",
            (true, true) => " [count from index declined]",
        };
        let exact = match (self.answered.is_some(), declined.lookup) {
            (false, false) => "",
            (true, false) => ", exact",
            (false, true) => ", declined, scanned",
            (true, true) => ", exact, declined, scanned",
        };
        if self.label_less {
            return format!(
                " [index: {element} {}{suffix}, any label{exact}]{counted}",
                self.key
            );
        }
        let names: Vec<String> = labels
            .unwrap_or_default()
            .iter()
            .map(|label| format!("{element} {label}.{}{suffix}", self.key))
            .collect();
        format!(" [index: {}{exact}]{counted}", names.join(", "))
    }

    /// The profile name of a source step whose storage declined (`declined`) what this access
    /// planned: `name` (the plan's rendering, which ends with [`Self::render`] of nothing
    /// declined) with that suffix rendered again with `declined`. `None` when nothing was
    /// declined or `name` does not end with the access's rendering (a source that shows no
    /// access).
    pub(crate) fn declined_name(
        &self,
        name: &str,
        element: &str,
        labels: Option<&[String]>,
        count: bool,
        declined: IndexDeclined,
    ) -> Option<String> {
        if !declined.lookup && !declined.count {
            return None;
        }
        let planned = self.render(element, labels, count, IndexDeclined::default());
        let head = name.strip_suffix(planned.as_str())?;
        Some(format!(
            "{head}{}",
            self.render(element, labels, count, declined)
        ))
    }

    /// The folded conditions the source checks on the index's candidates: `filters` without
    /// the one the access answers ([`Answered::Folded`]: the first with its key and value).
    pub(crate) fn remaining_filters<'f>(
        &self,
        filters: &'f [PropertyFilter],
    ) -> std::borrow::Cow<'f, [PropertyFilter]> {
        if self.answered != Some(Answered::Folded) {
            return std::borrow::Cow::Borrowed(filters);
        }
        let value = match self.ranges.as_slice() {
            [range] => match &range.lower {
                std::ops::Bound::Included(value) => Some(value),
                std::ops::Bound::Excluded(_) | std::ops::Bound::Unbounded => None,
            },
            _ => None,
        };
        let Some(position) = filters
            .iter()
            .position(|filter| filter.key == self.key && Some(&filter.value) == value)
        else {
            return std::borrow::Cow::Borrowed(filters);
        };
        let mut remaining = filters.to_vec();
        remaining.remove(position);
        std::borrow::Cow::Owned(remaining)
    }

    /// Whether a stored value (`None`: the element lacks the key) satisfies the answered
    /// condition: it lies in one of the slices as the index keys it. The check of the scan
    /// that replaces an index the storage does not serve.
    pub(crate) fn holds(&self, value: Option<&crate::ElementProperty>) -> bool {
        value.is_some_and(|value| {
            crate::graph::property_index::value_in_ranges(
                self.transform.as_ref(),
                value,
                &self.ranges,
            )
        })
    }
}

/// A `has(key, P)` condition as slices of an ordered property index
/// ([`GraphStepFilter::index_condition`]).
#[derive(Debug, Clone)]
pub(crate) struct IndexCondition<'a> {
    /// The top-level property key.
    pub(crate) key: &'a str,
    /// The transform the condition applies to the value before the predicate (`has(key,
    /// __.to_lower().is(P))`: `to_lower`), so only an index of that transform serves it.
    pub(crate) transform: Option<crate::graph::PropertyIndexTransform>,
    /// The slices holding every value the predicate accepts.
    pub(crate) ranges: Vec<crate::graph::PropertyIndexRange>,
}

pub(crate) trait GraphStepInit<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
    ) -> (GraphNodeType, &Option<Vec<String>>);
    fn labels(&self) -> Option<&[String]> {
        None
    }
    fn set_labels(&mut self, _labels: Vec<String>) {}
    fn ids(&self) -> Option<&[String]> {
        None
    }
    fn set_ids(&mut self, _ids: Vec<String>) {}
    /// The `has(key, value)` conditions folded into this source step; each element it finds
    /// must satisfy all of them. Default: none.
    fn property_filters(&self) -> &[PropertyFilter] {
        &[]
    }
    /// Folds one more `has(key, value)` condition into this source step. Returns `false` (and
    /// keeps nothing) for a step that cannot check properties while it scans (the default).
    fn push_property_filter(&mut self, _filter: PropertyFilter) -> bool {
        false
    }
    /// The property index this source reads (see [`IndexAccess`]). Default: none.
    fn index_access(&self) -> Option<&IndexAccess> {
        None
    }
    /// Sets (or with `None` clears) the property index this source reads. Returns `false` for
    /// a step that cannot read an index (the default).
    fn set_index_access(&mut self, _access: Option<IndexAccess>) -> bool {
        false
    }
    fn is_count_only(&self) -> bool {
        false
    }
    fn set_count_only(&mut self, _count_only: bool) {}
    fn is_group_count_by_label(&self) -> bool {
        false
    }
    fn set_group_count_by_label(&mut self, _group_count_by_label: bool) {}
    /// The scan bound the `limit()`/`range()`/`skip()` steps after this source set (see
    /// [`SourceWindow`]). Default: none.
    fn window(&self) -> Option<&SourceWindow> {
        None
    }
    /// Sets the scan bound. Returns `false` for a step that cannot stop its scan early (the
    /// default).
    fn set_window(&mut self, _window: SourceWindow) -> bool {
        false
    }
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    fn clone_box(&self) -> Box<dyn GraphStepInit<'g, S> + 'g>;
}

pub(crate) trait GraphStepAppend<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    fn process(&self, context: &mut TraverserContext<'_, S>) -> TraverserResult<Vec<Traverser<S>>>;
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// Which stored elements this step reaches by id (`(vertices, edges)`): `inject(v)` of a
    /// vertex or edge value emits the stored element of its id, so it reads graph data like
    /// `V()`/`E()` and asks the same Read request. Steps that emit only plain values keep the
    /// default.
    fn reads_elements(&self) -> (bool, bool) {
        (false, false)
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    fn clone_box(&self) -> Box<dyn GraphStepAppend<'g, S> + 'g>;
}

pub(crate) trait GraphStepMap<'g, S: GraphStorage + 'g>: Send + Sync + fmt::Display {
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
    ) -> TraverserResult<Traverser<S>>;
    /// The property index transform this step computes on a string, when it is exactly one
    /// (`to_lower()`: [`PropertyIndexTransform::ToLower`](crate::graph::PropertyIndexTransform)),
    /// so the `property_index` rule can serve `has(key, __.to_lower().is(P))` from an index of
    /// that transform. Default `None`.
    fn index_transform(&self) -> Option<crate::graph::PropertyIndexTransform> {
        None
    }
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Takes a step-level `with(WithOptions..)` option: `None` when accepted, otherwise the
    /// `InvalidModulator` reason. The default rejects every option.
    fn push_with_option(
        &mut self,
        _key: crate::value::WithOptions,
        _value: Option<crate::value::WithOptions>,
    ) -> Option<String> {
        Some(crate::traversal::with_reason::NOT_ACCEPTED.to_string())
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The step labels whose every occurrence on the path this step reads (the edges of a GQL
    /// quantified edge for its trail check or its group variable), besides the latest one a
    /// `select()` reads. The path analysis keeps such a label upstream of the `as()` that sets it
    /// again, so earlier occurrences survive (`PathAnalysis`'s history labels). Empty by default;
    /// only with the `gql` feature (no other step declares any).
    #[cfg(feature = "gql")]
    fn history_labels(&self) -> &[compact_str::CompactString] {
        &[]
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Whether the output object is a new path position (TinkerPop map semantics). A step that
    /// passes its input through unchanged, such as `identity()`, overrides it with `false`.
    fn extends_path(&self) -> bool {
        true
    }
    /// Whether [`process_filter`](Self::process_filter) can drop a traverser. A fused `count()`
    /// skips a map step only when it cannot.
    fn may_filter(&self) -> bool {
        false
    }
    /// How many traversers the executor hands to [`Self::process_batch`] at once; `1` (the
    /// default): the executor calls [`Self::process_filter`] per traverser. A step that calls
    /// an embedder returns the embedder's batch size, so one call covers many traversers.
    fn batch_size(&self) -> usize {
        1
    }
    /// Maps a batch of at most [`Self::batch_size`] traversers (each kept or dropped, in input
    /// order). Only called when `batch_size() > 1`; the default maps one by one.
    fn process_batch(
        &self,
        context: &mut TraverserContext<'_, S>,
        sources: Vec<Traverser<S>>,
    ) -> TraverserResult<Vec<Traverser<S>>> {
        let mut out = Vec::with_capacity(sources.len());
        for source in sources {
            if let Some(mapped) = self.process_filter(context, source)? {
                out.push(mapped);
            }
        }
        Ok(out)
    }
    /// `Some(name)` for a step that calls an embedder: the name it asks for (`None` inside:
    /// the registry's default). `run()` resolves it and calls [`Self::bind_embedder`] before the
    /// permission check.
    fn embedder_request(&self) -> Option<Option<compact_str::CompactString>> {
        None
    }
    /// Binds the embedder `run()` resolved for [`Self::embedder_request`].
    fn bind_embedder(&mut self, _embedder: std::sync::Arc<dyn crate::value::Embedder>) {}
    /// The registry name of the bound embedder, for the permission request.
    fn embedder_name(&self) -> Option<&str> {
        None
    }
    /// The text query of a step searching vectors by a text (`similarity("emb", "text")`)
    /// with the step's property key: `run()` binds its candidate embedders before the
    /// permission check.
    fn text_query_mut(
        &mut self,
    ) -> Option<(
        Option<&crate::PropKey>,
        &mut crate::traversal::step::map_steps::step_similarity::TextQuery,
    )> {
        None
    }
    /// The bound text query (the permission check asks `Execute` on its embedders).
    fn text_query(&self) -> Option<&crate::traversal::step::map_steps::step_similarity::TextQuery> {
        None
    }
    /// Maps one traverser, or drops it; the executor calls this rather than `process`.
    fn process_filter(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
    ) -> TraverserResult<Option<Traverser<S>>> {
        self.process(context, source).map(Some)
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// Labels this step needs to resolve, declared **somewhere** in the query (an `as()`, or a
    /// side-effect key from `aggregate()`/`store()`/`tree()`), for the plan-time "undeclared
    /// label" check. Narrower than [`path_requirement`](Self::path_requirement): a step overrides
    /// this only when failing to resolve one of its labels is itself a query-authoring mistake
    /// that this crate reports before execution (`select()`), never for a step that treats an
    /// unresolved label as a best-effort match and falls back to something else (`is()`/
    /// `where_p()` fall back to a literal-value comparison; see `value/predicate.rs`).
    fn required_labels(&self) -> Option<Vec<compact_str::CompactString>> {
        None
    }
    /// A problem found when the step was built (e.g. a `math()` equation that does not parse),
    /// raised by the plan-time validation pass before execution, even when no traverser reaches
    /// the step.
    fn plan_check(&self) -> TraverserResult<()> {
        Ok(())
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    fn clone_box(&self) -> Box<dyn GraphStepMap<'g, S> + 'g>;
}

pub(crate) trait GraphStepFlatMap<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    /// Expands one input traverser into zero or more output traversers, writing them into
    /// `output` rather than returning a freshly allocated `Vec`.
    ///
    /// Buffer-ownership contract: `output` is owned by the caller and may already contain items
    /// from earlier calls (e.g. earlier input traversers in the same step's execution). This
    /// method must only `push`/`extend` onto `output` — it must never call `output.clear()` or
    /// otherwise assume anything about its prior contents beyond "it's where this call's new
    /// items go." Callers rely on this to grow one shared, amortized-growth buffer across many
    /// `process()` calls instead of allocating a small `Vec` per call.
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()>;
    /// Expands the whole input stream at once. Only called by the executor for a step whose
    /// [`is_batch`](Self::is_batch) is true; the default loops over [`process`](Self::process).
    /// `union()`/`choose()`/`branch()` override it to feed every traverser routed to a stateful
    /// child (`limit`, `count`, `order`, `dedup`, ...) into one run of that child, as
    /// TinkerPop's `BranchStep` does.
    fn process_batch(
        &self,
        context: &mut TraverserContext<'_, S>,
        input: Vec<Traverser<S>>,
        output: &mut Vec<Traverser<S>>,
    ) -> TraverserResult<()> {
        for source in input {
            self.process(context, source, output)?;
        }
        Ok(())
    }
    /// Whether the executor must hand this step the whole input stream through
    /// [`process_batch`](Self::process_batch) instead of calling `process` per traverser. True
    /// for a branching step with a stateful child traversal. Default `false`.
    fn is_batch(&self) -> bool {
        false
    }
    /// Takes a step-level `with(ShortestPath..)` option: `None` when accepted, otherwise the
    /// `InvalidModulator` reason. The default rejects every option; only `shortest_path()`
    /// takes them.
    fn push_shortest_path_option(
        &mut self,
        _key: crate::value::ShortestPath,
        _value: ShortestPathArg<'g, S>,
    ) -> Option<String> {
        Some(shortest_path_reason::NOT_ACCEPTED.to_string())
    }
    fn count(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Traverser<S>,
    ) -> TraverserResult<u64> {
        let mut scratch = Vec::new();
        self.process(context, source, &mut scratch)?;
        // Outputs inherit the parent's bulk, so the logical count is the sum of their bulks.
        crate::traversal::bulk::total_bulk(context, &scratch, "count")
    }
    /// Whether this step walks the graph structure (`out`, `in`, `both`, their edge and
    /// endpoint forms). Two such steps in a row are where equal traversers pile up, so the
    /// `lazy_barrier` optimizer rule puts a merge point between them. Default `false`.
    fn is_adjacency(&self) -> bool {
        false
    }
    fn labels(&self) -> Option<&[String]> {
        None
    }
    fn set_labels(&mut self, _labels: Vec<String>) {}
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The step labels whose every occurrence on the path this step reads (the edges of a GQL
    /// quantified edge for its trail check or its group variable), besides the latest one a
    /// `select()` reads. The path analysis keeps such a label upstream of the `as()` that sets it
    /// again, so earlier occurrences survive (`PathAnalysis`'s history labels). Empty by default;
    /// only with the `gql` feature (no other step declares any).
    #[cfg(feature = "gql")]
    fn history_labels(&self) -> &[compact_str::CompactString] {
        &[]
    }
    /// The step labels this step puts on the positions it pushes onto the path, as `as()`
    /// does (`gql:shortest`: each edge and vertex of a selected trail, issue #41): the path
    /// analysis counts them as produced and needed only downstream. Empty by default; only
    /// with the `gql` feature.
    #[cfg(feature = "gql")]
    fn produced_labels(&self) -> &[compact_str::CompactString] {
        &[]
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The saved query this step runs (`gql:call_query`, stage 3h): `Execute` on it is the
    /// step's own request ([`GraphStep::for_each_access`]). `None` by default; only with the
    /// `gql` feature.
    #[cfg(feature = "gql")]
    fn saved_query(&self) -> Option<&str> {
        None
    }
    /// Whether each output object is a new path position. Branching steps (`union()`,
    /// `coalesce()`, `optional()`) override it with `false`: their children already extended it.
    fn extends_path(&self) -> bool {
        true
    }
    /// Whether this step may start a traversal (`g.union(...)`). As the first step of the root
    /// traversal it receives one seed traverser holding `null`, like TinkerPop's
    /// `GraphTraversalSource.union`. Default `false`; only `union()` overrides it.
    fn is_start(&self) -> bool {
        false
    }
    /// Called by the executor on a start step ([`is_start`](Self::is_start)) before it runs, so
    /// the step knows that its input is the seed, not a real traverser. Default: nothing.
    fn mark_start(&mut self) {}
    /// The step as a `choose()`/`branch()`, so a chained `.option(pick, traversal)` can attach to
    /// it in place (TinkerPop `GraphTraversal.option`), mirroring `GraphStepFlatBarrier::
    /// as_repeat_mut`'s postfix-attachment hook for `repeat()`'s `times()`/`until()`/`emit()`.
    /// Only `StepBranch` (shared by `choose()` and `branch()`) overrides it.
    fn as_branch_mut(
        &mut self,
    ) -> Option<&mut crate::traversal::step::flatmap_steps::step_choose::StepBranch<'g, S>> {
        None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    fn clone_box(&self) -> Box<dyn GraphStepFlatMap<'g, S> + 'g>;
}

pub(crate) trait GraphStepBarrier<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    /// Reduces the whole batch to at most one output traverser. `None` means the barrier emits
    /// nothing for this batch — TinkerPop's un-seeded reducing barriers (`sum()`/`mean()`/
    /// `min()`/`max()`/`median()`) on an empty (or all-null) numeric stream. A seeded barrier
    /// (`fold()`/`group()`/`groupCount()`/`tree()`/`cap()`, see [`always_emits`](Self::always_emits))
    /// never returns `None`.
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<Option<Traverser<S>>>;
    fn is_group_by_label_count(&self) -> bool {
        false
    }
    /// Whether this barrier always produces exactly one output traverser, independent of how
    /// many traversers reach it. TinkerPop's seeded reducing barriers (`fold()` → `[]`,
    /// `group()`/`groupCount()`/`tree()` → `{}`) and `cap()` (whose output depends only on side
    /// effects collected so far, never on the incoming stream's size) all set this to `true`.
    /// Default `false`: `sum()`/`mean()`/`min()`/`max()`/`median()` emit nothing on an empty
    /// stream, matching TinkerPop's un-seeded reducing barriers. Lets a fused `count()` learn the
    /// output count (always `1`) without materializing the barrier's actual value.
    fn always_emits(&self) -> bool {
        false
    }
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// The side-effect key this step populates (`tree("key")`), if any — a second way, besides
    /// `as()`, that a label read by `select()`/`cap()`/`where(within(...))` can be declared
    /// somewhere in the query. `None` for every step that isn't a keyed side effect.
    fn declares_side_effect_key(&self) -> Option<&str> {
        None
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    /// The same step fed in pieces, like [`GraphStepFlatBarrier::feed`]: `Some` for a reducer
    /// whose answer does not depend on how its input is cut, so the paged start of a plan
    /// hands it one page at a time and holds only its state. `finish` answers the one output
    /// traverser (or none) as a list of at most one row. `None` (the default): it needs the
    /// whole stream. The feed owns what it needs of the step (a clone): a barrier's state lives
    /// as long as the step's `'g`, not as long as one borrow of it.
    fn feed(&self) -> Option<Box<dyn BarrierFeed<'g, S> + 'g>> {
        None
    }
    fn clone_box(&self) -> Box<dyn GraphStepBarrier<'g, S> + 'g>;
}

/// A reducing barrier fed in pieces ([`GraphStepFlatBarrier::feed`]): [`Self::add`] per page of
/// input, then [`Self::finish`] once, which answers what `process` of the whole input answers.
pub(crate) trait BarrierFeed<'g, S: GraphStorage + 'g> {
    /// Adds one page of input.
    fn add(
        &mut self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<()>;
    /// The result of every page added.
    fn finish(
        self: Box<Self>,
        context: &mut TraverserContext<'_, S>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>>;
    /// About how many rows the pages will hold in all (an estimate, called before the first
    /// page): a capacity hint, never a bound (perf wave 3 E7). Default: ignored.
    fn expect(&mut self, _rows: u64) {}
    /// Whether nothing this feed keeps refers to the path records of the pages it was given
    /// (a number, a count: the paged start then drops each page's records, as it does for a
    /// `count()`). Default `false`: a feed keeping rows or values keeps their paths.
    fn drops_paths(&self) -> bool {
        false
    }
}

/// Charges the rows a feeding barrier holds until its `finish` (`rows` of `row` bytes) to the
/// run's memory, as far as they exceed what `charged` already holds, and checks the run's
/// budget (the per-query limit and the process ceiling) at this page boundary.
pub(crate) fn charge_held_rows<S: GraphStorage>(
    context: &mut TraverserContext<'_, S>,
    charged: &mut u64,
    rows: usize,
    row: usize,
) -> TraverserResult<()> {
    let held = (rows as u64).saturating_mul(row as u64);
    if held > *charged {
        context.memory.charge(held - *charged);
        *charged = held;
    }
    context.check_memory_boundary()
}

pub(crate) trait GraphStepFlatBarrier<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: Vec<Traverser<S>>,
    ) -> TraverserResult<Option<Vec<Traverser<S>>>>;
    /// The same step fed in pieces: `Some` for a barrier whose result does not
    /// depend on how its input is cut (`gql:aggregate`), so the paged start of a plan
    /// (`traversal/source/paged.rs`, issue #37) hands it one page of rows at a time and holds
    /// only its state (the groups), never every row. `None` (the default): it needs the whole
    /// stream.
    fn feed(&self) -> Option<Box<dyn BarrierFeed<'g, S> + '_>> {
        None
    }
    /// This step as a slice that bounds the scan of a leading `v()`/`e()` before it (`limit(n)`,
    /// a valid `range(low, high)`, `skip(n)`; read by the `source_filter_pushdown` rule, the step
    /// stays). Default: none.
    fn source_window_part(&self) -> Option<WindowPart> {
        None
    }
    /// Bounds this sorting step (`order()`, `gql:order`) by the slice after it (the `top_k`
    /// optimizer rule, [`TopKBound`]): it keeps only the first `bound.keep` units of its sorted
    /// output instead of sorting the whole stream, and gives exactly what the full sort gives
    /// the slice. Answers whether the bound changed the step; `false` (the default) for a step
    /// that does not sort by keys (`Order.shuffle` included).
    fn set_top_k(&mut self, _bound: TopKBound) -> bool {
        false
    }
    /// Whether [`Self::set_top_k`] with `bound` would change the step.
    fn accepts_top_k(&self, _bound: TopKBound) -> bool {
        false
    }
    /// Whether this step reads nothing of an incoming traverser but its path labels and its
    /// bulk, and treats a traverser of bulk `n` exactly as `n` equal traversers of bulk 1 (no
    /// limit that only a bulk above 1 triggers). The `degree_count` optimizer rule then hands
    /// it, instead of one traverser per edge of an adjacency step before it, the step's input
    /// traverser with the edge count as its bulk (`flatmap_steps/step_degree.rs`). `false` (the
    /// default); only `gql:aggregate` answers `true`, when its expressions read only path labels
    /// (no current object, no row column), hold no subquery and no bulk-repeating
    /// `collect_list`.
    fn ignores_current_object(&self) -> bool {
        false
    }
    /// The data a GQL `DELETE` step (`gql:delete`) removes, from its own static target facts,
    /// never from the flow (the current object is not the target): one `(element kind,
    /// label)` per request, in target order ([`GraphStep::for_each_access_in`]). Empty by
    /// default; only with the `gql` feature.
    #[cfg(feature = "gql")]
    fn gql_deletes(&self) -> Vec<(Option<crate::graph::ElementKind>, Option<&str>)> {
        Vec::new()
    }
    /// The text query of `nearest("emb", "text", k)` with its property key; see
    /// [`GraphStepMap::text_query_mut`].
    fn text_query_mut(
        &mut self,
    ) -> Option<(
        Option<&crate::PropKey>,
        &mut crate::traversal::step::map_steps::step_similarity::TextQuery,
    )> {
        None
    }
    /// The bound text query; see [`GraphStepMap::text_query`].
    fn text_query(&self) -> Option<&crate::traversal::step::map_steps::step_similarity::TextQuery> {
        None
    }
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The step labels whose every occurrence on the path this step reads (the edges of a GQL
    /// quantified edge for its trail check or its group variable), besides the latest one a
    /// `select()` reads. The path analysis keeps such a label upstream of the `as()` that sets it
    /// again, so earlier occurrences survive (`PathAnalysis`'s history labels). Empty by default;
    /// only with the `gql` feature (no other step declares any).
    #[cfg(feature = "gql")]
    fn history_labels(&self) -> &[compact_str::CompactString] {
        &[]
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Whether this step keeps state across the traversers it sees that a per-traverser run of
    /// its enclosing child would lose: a `repeat()` whose body holds a `dedup()` (the seen-set
    /// lives for the whole loop). `union()`/`choose()`/`branch()` then run such a child as one
    /// batch. Only `repeat()` overrides it.
    fn holds_loop_state(&self) -> bool {
        false
    }
    /// The step as a `repeat()`, so `times()`/`until()`/`emit()` can attach to it. Only
    /// `repeat()` overrides it.
    fn as_repeat_mut(
        &mut self,
    ) -> Option<&mut crate::traversal::step::flatbarrier_steps::step_repeat::StepRepeat<'g, S>>
    {
        None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// The side-effect key this step populates (`tree("key")`), if any; see
    /// [`GraphStepBarrier::declares_side_effect_key`].
    fn declares_side_effect_key(&self) -> Option<&str> {
        None
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    fn clone_box(&self) -> Box<dyn GraphStepFlatBarrier<'g, S> + 'g>;
}

pub(crate) trait GraphStepFilter<'g, S: GraphStorage + 'g>:
    Send + Sync + fmt::Display
{
    fn process(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: &Traverser<S>,
    ) -> TraverserResult<bool>;
    /// How much of `source`'s bulk survives this filter: all of it or none for a deterministic
    /// filter (the default), possibly a part of it for a filter that draws per unit of bulk
    /// (`coin()`). Only the executor calls it; a child traversal asks `process` with a bulk of 1.
    fn surviving_bulk(
        &self,
        context: &mut TraverserContext<'_, S>,
        source: &Traverser<S>,
    ) -> TraverserResult<u64> {
        Ok(if self.process(context, source)? {
            source.bulk
        } else {
            0
        })
    }
    fn labels(&self) -> Option<&[String]> {
        None
    }
    fn ids(&self) -> Option<&[String]> {
        None
    }
    #[allow(dead_code)]
    fn keys(&self) -> Option<&[String]> {
        None
    }
    /// The condition of a `has(key, value)` on a literal property name, which the
    /// `source_filter_pushdown` rule may fold into a `v()`/`e()` source step (see
    /// [`PropertyFilter`]). Default `None`: the step cannot be folded.
    fn property_equality(&self) -> Option<PropertyFilter> {
        None
    }
    /// The condition of a `has(key, P)` on a literal property name as the slices of an ordered
    /// property index that hold every value it can accept (book page "Property Indexes"):
    /// `(key, ranges)`. Default `None`: no index can serve it.
    fn index_condition(&self) -> Option<IndexCondition<'_>> {
        None
    }
    /// The predicate of an `is(P)` on the incoming value as the slices of an ordered property
    /// index that hold every value it can accept: read by the `property_index` rule for the
    /// child of `has(key, __.to_lower().is(P))`. Default `None`.
    fn value_index_ranges(&self) -> Option<Vec<crate::graph::PropertyIndexRange>> {
        None
    }
    fn as_where_traversal(&self) -> Option<&AnonymousTraversal<'g, S>> {
        None
    }
    /// Called once on the first step of a `where(traversal)` child: `and()`/`or()`/`not()` turn
    /// a leading/trailing `as()` of their own children into start/end labels (see
    /// `filter_steps/where_scope.rs`); every other step keeps the default no-op.
    fn configure_where_scope(&mut self) {}
    /// Whether this `where(traversal)` has a start or end label, so the optimizer must not
    /// flatten its child into the surrounding steps.
    fn has_scope_labels(&self) -> bool {
        false
    }
    /// A problem found when the step was built (an invalid start/end label of a `where()`
    /// child), raised by the plan-time validation pass before execution.
    fn plan_check(&self) -> TraverserResult<()> {
        Ok(())
    }
    fn into_inner_steps(self: Box<Self>) -> Option<Vec<GraphStep<'g, S>>> {
        None
    }
    /// Attaches a `from()`/`to()` modulator argument list. The default rejects it: only a
    /// step that overrides this and returns [`ArgsModulation::Accepted`] takes `from()`/
    /// `to()` (TinkerPop's `FromToModulating`: `add_e()` today), so a step can never swallow
    /// one silently.
    fn push_modulator_args(&mut self, _args: Vec<String>, _modulator_name: &str) -> ArgsModulation {
        ArgsModulation::Unsupported
    }
    /// Attaches a `by()` modulator. The default rejects it: only a step that overrides this and
    /// returns [`ByModulation::Accepted`] takes `by()`, so a step can never swallow one silently.
    fn push_modulator_by(&mut self, _args: By<'g, S>, _modulator_name: &str) -> ByModulation {
        ByModulation::Unsupported
    }
    fn get_name(&self) -> String {
        self.to_string()
    }
    /// The child traversals of this step in their canonical order; see
    /// [`GraphStep::child_traversals_mut`]. Steps without children keep the default.
    fn child_traversals_mut(&mut self) -> Vec<&mut AnonymousTraversal<'g, S>> {
        Vec::new()
    }
    /// What this step reads from the path of its incoming traversers. Steps that read
    /// `Traverser.path` must override it, so the path requirement analysis records it for them.
    fn path_requirement(&self) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// The step labels whose every occurrence on the path this step reads (the edges of a GQL
    /// quantified edge for its trail check or its group variable), besides the latest one a
    /// `select()` reads. The path analysis keeps such a label upstream of the `as()` that sets it
    /// again, so earlier occurrences survive (`PathAnalysis`'s history labels). Empty by default;
    /// only with the `gql` feature (no other step declares any).
    #[cfg(feature = "gql")]
    fn history_labels(&self) -> &[compact_str::CompactString] {
        &[]
    }
    /// Analyses the child traversals of this step, given what the steps after it read, and
    /// returns what the children read from the incoming path. Steps without children keep the
    /// default.
    fn analyze_nested_paths(
        &mut self,
        _analysis: &crate::traversal::optimizer::path_analysis::PathAnalysis,
        _downstream: &crate::traversal::optimizer::path_analysis::PathRequirement,
    ) -> crate::traversal::optimizer::path_analysis::PathRequirement {
        crate::traversal::optimizer::path_analysis::PathRequirement::None
    }
    /// Whether this step's `process()` genuinely owns new heap data at the end of execution
    /// (e.g. a terminal materialization, `group()`/`fold()`/`sum()`/`mean()`/`median()` building
    /// an aggregation buffer, `path()` building a `Path` object, `element_map()` constructing an
    /// owned map). Default `false`: most steps only pass lazy handles through
    /// (`GraphNodeIndex`/`GraphEdgeIndex`/`VertexProperty`/`EdgeProperty`), per rule 4's
    /// lazy-evaluation discipline. Used by `.profile()` (D3 of the memory-inspection spec) to
    /// decide, with no per-item work, whether a step's `bytes_materialized` figure is worth
    /// computing at all.
    fn materializes(&self) -> bool {
        false
    }
    /// The properties this step uses and how (the property statistics, book page "Workload
    /// Statistics"): `visit(key, access)` once per use, `None` for every key (a whole-map
    /// read). Default: none. A step taking property keys overrides it
    /// (`every_key_taking_step_declares_its_property_access` checks the known ones).
    fn property_access(
        &self,
        visit: &mut dyn FnMut(Option<&str>, crate::graph::workload::AccessKind),
    ) {
        let _ = visit;
    }
    fn clone_box(&self) -> Box<dyn GraphStepFilter<'g, S> + 'g>;
}

macro_rules! impl_box_clone {
    ($trait:ident) => {
        impl<'g, S: GraphStorage + 'g> Clone for Box<dyn $trait<'g, S> + 'g> {
            fn clone(&self) -> Self {
                self.clone_box()
            }
        }
    };
}

impl_box_clone!(GraphStepCount);
impl_box_clone!(GraphStepModulator);
impl_box_clone!(GraphStepSideEffectMut);
impl_box_clone!(GraphStepSideEffect);
impl_box_clone!(GraphStepAs);
impl_box_clone!(GraphStepInit);
impl_box_clone!(GraphStepAppend);
impl_box_clone!(GraphStepMap);
impl_box_clone!(GraphStepFlatMap);
impl_box_clone!(GraphStepBarrier);
impl_box_clone!(GraphStepFlatBarrier);
impl_box_clone!(GraphStepFilter);
