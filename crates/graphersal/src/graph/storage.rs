use crate::graph::topology::Direction;
use compact_str::CompactString;
use std::sync::Arc;

use crate::error::GraphError;
use crate::graph::change::{ChangeSet, CommitMetadata};
use crate::graph::clock::CommitClock;
use crate::graph::definition::{Definition, DefinitionKind};
use crate::graph::hooks::{Mark, RollbackReason};
use crate::graph::layer_diff::{LayerDiff, LayerDiffRequest, LayerOrigin, LayerSummary};
use crate::graph::schema::defaults::CreateContext;
use crate::graph::schema::{GraphSchema, PropertySchema, SchemaInferer};
use crate::graph::undo::UndoEntry;
use crate::graph::{
    EdgeHandle, GraphNodeType, GraphStatistics, NodeIndex, TraversalGraph, VertexHandle,
};
use crate::graph::{IsolationLevel, StorageCapabilities};
use crate::value::{ElementProperty, PropertyMap};

use crate::graph::write_checks::{
    check_label, normalize_properties, normalize_property_value, normalize_vertex_labels,
    path_property_name, remove_path, single_segment_name, write_path, write_path_in,
};

/// The stored id of a vertex, as text.
///
/// Every vertex a [`TraversalGraph`] holds has an id (it assigns sequence ids on insert), so a
/// missing one means a handle to a removed vertex ([`GraphError::ElementRemoved`]) or a custom
/// storage without ids (an invalid element state), never a made-up id.
pub(crate) fn stored_vertex_id<S: GraphStorage>(
    storage: &S,
    vertex: S::VertexId,
) -> Result<&str, GraphError> {
    match storage.vertex_id(vertex)? {
        Some(id) => Ok(id),
        None if !storage.contains_vertex(vertex)? => Err(GraphError::vertex_removed()),
        None => Err(GraphError::InvalidElementState {
            reason: "vertex has no id".to_string(),
        }),
    }
}

/// The stored id of an edge, as text. See [`stored_vertex_id`].
pub(crate) fn stored_edge_id<S: GraphStorage>(
    storage: &S,
    edge: S::EdgeId,
) -> Result<&str, GraphError> {
    match storage.edge_id(edge)? {
        Some(id) => Ok(id),
        None if !storage.contains_edge(edge)? => Err(GraphError::edge_removed()),
        None => Err(GraphError::InvalidElementState {
            reason: "edge has no id".to_string(),
        }),
    }
}

/// [`stored_vertex_id`] for a filter (`hasId()`, `has(T.id, ..)`): `Ok(None)` for a removed
/// vertex, which the filter drops, as it drops any element whose data it cannot read.
pub(crate) fn filter_vertex_id<S: GraphStorage>(
    storage: &S,
    vertex: S::VertexId,
) -> Result<Option<&str>, GraphError> {
    match stored_vertex_id(storage, vertex) {
        Ok(id) => Ok(Some(id)),
        Err(GraphError::ElementRemoved { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// [`filter_vertex_id`] for edges.
pub(crate) fn filter_edge_id<S: GraphStorage>(
    storage: &S,
    edge: S::EdgeId,
) -> Result<Option<&str>, GraphError> {
    match stored_edge_id(storage, edge) {
        Ok(id) => Ok(Some(id)),
        Err(GraphError::ElementRemoved { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// The primary label of a vertex for `label()` and materialization: `Ok(None)` for an unlabeled
/// vertex, [`GraphError::ElementRemoved`] for a removed one. The liveness check runs only when
/// there is no label, so a labeled vertex costs nothing extra.
pub(crate) fn stored_vertex_label<S: GraphStorage>(
    storage: &S,
    vertex: S::VertexId,
) -> Result<Option<&str>, GraphError> {
    match storage.vertex_label(vertex)? {
        Some(label) => Ok(Some(label)),
        None if !storage.contains_vertex(vertex)? => Err(GraphError::vertex_removed()),
        None => Ok(None),
    }
}

/// Whether `vertex` carries one of `labels` (stops at the first found).
#[inline]
pub(crate) fn vertex_has_any_label<S: GraphStorage + ?Sized, L: AsRef<str>>(
    storage: &S,
    vertex: S::VertexId,
    labels: &[L],
) -> Result<bool, GraphError> {
    for label in labels {
        if storage.vertex_has_label(vertex, label.as_ref())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The label set of a vertex for `labels()`; see [`stored_vertex_label`].
pub(crate) fn stored_vertex_labels<S: GraphStorage>(
    storage: &S,
    vertex: S::VertexId,
) -> Result<&[CompactString], GraphError> {
    let labels = storage.vertex_labels(vertex)?;
    if labels.is_empty() && !storage.contains_vertex(vertex)? {
        return Err(GraphError::vertex_removed());
    }
    Ok(labels)
}

/// The label of an edge for `label()` and materialization; see [`stored_vertex_label`].
pub(crate) fn stored_edge_label<S: GraphStorage>(
    storage: &S,
    edge: S::EdgeId,
) -> Result<Option<&str>, GraphError> {
    match storage.edge_label(edge)? {
        Some(label) => Ok(Some(label)),
        None if !storage.contains_edge(edge)? => Err(GraphError::edge_removed()),
        None => Ok(None),
    }
}

/// Storage-agnostic backend the traversal pipeline runs against: implemented for
/// [`TraversalGraph`], its `&mut`/`Box`/`Arc` wrappers, `MockStorage` for tests, and as a
/// blanket for every storage `G` by `&G`, its read-only view (reads forwarded, writes rejected,
/// no capabilities, hooks refused), so a host storage gets the view the read terminals use
/// without writing it.
///
/// **Not covered by the compatibility policy:** methods and associated types may change in any release
/// (`book/src/users_guide/transactions.md`: a layered storage and borrow-free read methods
/// are still to come). The crate `graphersal-storage-tests` (published, not covered by the compatibility policy like this
/// trait) holds the conformance suite an implementation should pass:
/// `graphersal_storage_tests::conformance!(name, base = MyStorage::new() => base)`. Its
/// capability-conditional items run only for what [`Self::capabilities`] claims.
///
/// A host storage plugs into every front end that is generic over the storage: the engine
/// directly, the Rhai DSL and saved queries through [`Graph`](crate::graph::Graph) and
/// [`AnyGraph`](crate::graph::AnyGraph) (it must also be `Default + Send + Sync + 'static`), the
/// session of `graphersal-session`, and the Store when it is a `PersistentStorage` (feature
/// `persist`). What it implements, how it plugs in and what stays `TraversalGraph`-only:
/// the book page `for_developers/custom_storage.md`.
///
/// # A guide for storage implementers
///
/// Only the read methods, the element-inserting and element-removing methods and the property
/// writes are required. Everything else has a default that is correct for a simple,
/// non-transactional storage, so a new storage starts small and opts into more by overriding.
///
/// ## Inserting vs. adding
///
/// A storage implements the primitive [`Self::insert_vertex`] / [`Self::insert_edge`]: store
/// exactly this element (coerced and validated against the stored schema, nothing added).
/// Imports, change sets, replay and recovery, subgraph copies and loads call it, so they
/// reproduce stored data and never generate a value. The provided [`Self::add_vertex`] /
/// [`Self::add_edge`] (same arguments) create an element the way a query does, like SQL's
/// `INSERT`: they fill the schema's create-time defaults (`default`, `defaultFunction`) first
/// and then call the primitive; [`Self::add_vertex_with`] / [`Self::add_edge_with`] take an
/// explicit [`CreateContext`] (the time `now`/`today` store) and are the one override point per
/// kind (e.g. to borrow the schema instead of copying it through [`Self::get_schema`]).
///
/// ## Handles
///
/// [`Self::VertexId`] / [`Self::EdgeId`] are opaque, storage-local handles; the pipeline never
/// looks inside. A handle to a removed element must **never alias** another element, also not
/// one the storage later puts in the same place (slot reuse): reads through such a stale handle
/// behave as "removed" ([`Self::contains_vertex`] / [`Self::contains_edge`] are `Ok(false)`,
/// ids, labels and properties are `Ok(None)`, adjacency is empty), writes fail with
/// [`GraphError::ElementRemoved`], and a second drop is a no-op. [`TraversalGraph`] meets this
/// with generational handles ([`VertexHandle`] / [`EdgeHandle`]: slot plus generation). Override
/// `contains_*` when the default (`vertex_properties` / `edge_endpoints` is `Ok(Some)`) is not cheap
/// or not exact for your storage. Checked by `stale_handle_never_aliases`.
///
/// ## Write checks and errors
///
/// Every write refuses a property value holding a vertex, an edge or a map with a non-string key
/// ([`GraphError::InvalidPropertyValue`]), and `insert_vertex`/`add_vertex_label` a label with
/// `"::"` ([`GraphError::InvalidLabel`], duplicates in `insert_vertex` collapse). The path writes
/// follow the JSONPath write rules and fail with [`GraphError::InvalidPropertyPath`]. These are
/// public helpers in [`crate::storage`] (`check_property_value`, `check_properties`, their
/// forms `normalize_property_value`/`normalize_properties` that also store a path value as the
/// plain list of its objects, `check_label`, `normalize_vertex_labels`, `path_property_name`, `write_path`,
/// `write_path_in`, `remove_path`, `remove_path_in`), the same functions [`TraversalGraph`] and
/// the defaults here call; they are the minimum the contract requires, and a storage may refuse
/// more with its own errors. Every error a storage returns has a constructor on [`GraphError`]
/// (`unsupported`, `element_removed`, `invalid_property_value`, `invalid_property_path`, ...).
///
/// ## Units of atomicity
///
/// The executor wraps every traversal in a *unit*: [`Self::begin_unit`] returns a [`UnitMark`],
/// and [`Self::commit_unit`] or [`Self::rollback_unit`] closes it, innermost first. Units nest:
/// an inner unit is a savepoint (an explicit transaction, a whole-script Rhai unit and a dry run
/// are outer units whose traversals are savepoints). The defaults do nothing, which makes a
/// **non-atomic** storage: a failing traversal keeps what it changed before the error. An
/// **atomic** storage
///
/// - undoes everything since a mark on `rollback_unit`: data, labels, properties, the schema,
///   and every index, count and id lookup derived from them (handles taken inside the unit stay
///   stale afterwards; automatic ids are not handed out again);
/// - answers [`Self::unit_changes`] exactly (part of the `atomic` contract: it makes
///   [`Execution::mutated`](crate::Execution::mutated) right for traversals nested in an outer
///   unit);
/// - counts its committed units in [`Self::last_commit_seq`] (only an outermost commit that
///   changed something advances it);
/// - reports `atomic: true` in [`Self::capabilities`].
///
/// **Outside a unit** a mutating method records nothing: no commit hook is called and
/// [`Self::last_commit_seq`] does not move (a builder, a loader and a generic replay rely on
/// it; checked by `mutation_outside_unit_records_nothing`). [`Self::set_schema`] and a catalog
/// change outside a unit are a unit of their own on [`TraversalGraph`].
///
/// Explicit transactions and dry runs are the blanket extension trait
/// [`Transactional`](crate::graph::Transactional) (`transaction`, `transaction_with`,
/// `dry_run`), available for every storage and built on three more unit methods:
///
/// - [`Self::set_unit_metadata`] hands the [`CommitMetadata`] of `transaction_with` to the open
///   unit right before its commit (the outer unit's wins); default: ignored.
/// - [`Self::discard_unit`] closes a unit by undoing it WITHOUT hooks and returns what it
///   changed as a never-committed [`ChangeSet`] (`commit_seq` 0); the data, schema and catalog
///   are as before [`Self::begin_unit`], the id sequences keep their progress. It requires
///   `change_capture`; the default rolls back and returns [`GraphError::Unsupported`], so
///   `dry_run` is unsupported on such a storage. Checked by
///   `discard_unit_restores_state_keeps_sequences`.
/// - [`Self::mark`] has the storage's journal record a named [`Mark`] (Rhai `g.mark`); default:
///   [`GraphError::MarkUnavailable`] (no journal).
///
/// A wrapper forwards all three, like [`Self::begin_unit`].
///
/// A storage with a unit clock ([`Self::unit_started_at`], the time of `defaultFunction`
/// `now`/`today` and of the GQL clocks) also implements [`Self::next_unit_started_at`] and
/// [`Self::begin_unit_at`]: a [`Graph`](crate::graph::Graph) pins a held unit's time when the
/// unit opens and opens the storage's unit lazily at its first write with that time, so one
/// unit reads one clock value. A wrapper forwards both.
///
/// ## Capabilities
///
/// [`Self::capabilities`] states facts, not permissions ([`StorageCapabilities`]: `atomic`,
/// `change_capture`, `isolation`, `concurrent_writers`, `durability`, `writable`, `immutable`).
/// The default claims nothing. A claim must be consistent
/// ([`StorageCapabilities::is_consistent`]), and in particular **`change_capture` requires
/// `atomic`**: change capture exists for [commit hooks](crate::graph::CommitHook), whose
/// `before_commit` may veto a commit, and a veto is honoured by rolling the unit back. A storage
/// that cannot roll back would have to report a vetoed change as both "rejected" and "applied",
/// so there is no notification contract for it: it reports `change_capture: false` and keeps the
/// default [`Self::register_commit_hook`], which returns [`GraphError::Unsupported`]. A
/// wrapper forwards what it can actually guarantee (a shared `Arc` or the read-only `&G` view of
/// any storage claims nothing).
///
/// ## Property indexes
///
/// [`StorageCapabilities::property_indexes`] is the switch: a storage that claims it serves the
/// indexes of its catalog through [`Self::property_indexes`] and the lookups below it. When it
/// serves a UNIQUE index ([`PropertyIndexInfo::unique`](crate::graph::PropertyIndexInfo::unique))
/// it enforces it at every write, before anything changes, with
/// [`GraphError::UniqueViolation`]; an index it stored over repeated values is neither served
/// nor enforced and is reported by [`Self::unique_index_duplicates`] (the contract is there).
/// A storage without the capability keeps index definitions in its catalog and enforces
/// nothing. The lookups may return a superset (the engine re-checks every condition on each
/// candidate), unless the storage also claims
/// [`StorageCapabilities::exact_property_index_lookups`]: then a lookup of a point of a string,
/// boolean, uuid or temporal value returns exactly the matching elements, and the engine drops
/// the re-check of such a condition in a plan that does not write (book page "Property Indexes",
/// section "Kept exact"; the conformance item `exact_property_index_lookups_return_exactly`).
///
/// ## Change capture and hooks
///
/// With hooks registered, an atomic storage builds a [`ChangeSet`] at the outermost commit of
/// every unit that changed something (mutations in execution order with before and after
/// values, the commit sequence number, [`CommitMetadata`](crate::graph::CommitMetadata)) and
/// runs `before_commit` (veto: roll back, [`GraphError::CommitRejected`]), then `after_commit`;
/// a rolled-back outermost unit that had changed something reports `after_rollback`. The
/// [`changes`](crate::changes) module describes the events and a write-ahead-log pattern. A
/// storage builds its change sets with [`ChangeSet::builder`] and the
/// [`Mutation`](crate::graph::Mutation) constructors (there is no reusable undo log or capture
/// component: the storage derives what a unit changed itself) and embeds a
/// [`CommitHooks`](crate::graph::CommitHooks), which runs the hooks in the required order (user
/// hooks, then the journal slot) and whose documentation says when to call each event. It
/// times its commits with [`CommitHooks::commit_time`](crate::graph::CommitHooks::commit_time)
/// (the instance clock, shared with marks and the system journal) and hands that clock out
/// through [`Self::commit_clock`]. A
/// storage that must also be persisted implements `PersistentStorage` (feature `persist`).
///
/// ## Applying change sets
///
/// [`Self::apply_change_set`] has a default over the trait's own mutating methods inside one
/// unit (ids preserved, the schema enforced), so it is atomic exactly when the storage is; it
/// ends by raising the auto-id sequences to the change set's through
/// [`Self::raise_id_sequences`], which a storage with numeric auto ids overrides (on
/// [`TraversalGraph`] a real raise makes the unit a commit even when every mutation was
/// compacted away: a sequence-only commit, so the raise reaches the hooks and the journal). To
/// rebuild a graph nobody sees yet use [`TraversalGraph::replay`], which runs outside units and
/// fires no hooks.
///
/// ## Statistics, schema and diagnostics
///
/// [`Self::statistics`] (default `Ok(None)`: the executor scans instead; `Err`: the query
/// fails) must, when reported, equal what [`GraphStatistics::from_storage`] computes, after
/// every mutation and every rollback.
/// [`Self::set_schema`] (default: unsupported), [`Self::get_schema`] and
/// [`Self::declared_property_schema`] default to "no schema"; [`Self::memory_usage`] and
/// [`Self::execution_policy`] are optional diagnostics and host policy.
///
/// ## Layers
///
/// [`Self::vertex_layer`] / [`Self::edge_layer`] (where an element comes from,
/// [`LayerOrigin`]) and [`Self::layer_diff`] (what a layer changed against its base,
/// [`LayerDiff`]) default to "no layer": every live element is [`LayerOrigin::Base`] and the
/// diff is empty, so a storage without layers needs nothing and queries asking for them stay
/// portable. A storage made of a base and a layer
/// ([`LayeredGraph`](crate::graph::LayeredGraph)) overrides all three; a wrapper forwards
/// them. The origin is asked per traverser, so it must stay cheap for an untouched element;
/// the diff is a diagnostic read once per call.
///
/// ## The catalog of definitions
///
/// [`Self::definitions`] / [`Self::definition`] default to "none stored",
/// [`Self::set_definition`] / [`Self::remove_definition`] to [`GraphError::Unsupported`]. A
/// storage with a catalog validates every definition ([`Definition::validate`]) and, when
/// atomic, treats a catalog change like a schema change: recorded, rolled back, reported as
/// [`UnitChanges::definitions`] and captured as a
/// [`Mutation::SetDefinition`](crate::graph::Mutation::SetDefinition).
///
/// ## Errors of the storage methods
///
/// Every method that reads or changes the storage's state returns a `Result`, so a storage
/// whose state lives behind a backend (a remote service, a file, a lock of its own) can report a
/// failure instead of answering with an empty or made-up value. Return
/// [`GraphError::storage_failed`] for such a backend error, never an empty answer. The defaults
/// return `Ok` of what a storage without the feature reports.
///
/// - **Element reads** (the counts, [`Self::vertices`] / [`Self::edges`], the label scans, the
///   id lookups, [`Self::out_edges`] / [`Self::in_edges`], ids, labels, properties, endpoints,
///   `contains_*`, the layer origins, [`Self::unit_started_at`]): a single lookup answers `Ok(None)` (or
///   `Ok(false)`, an empty label set) for what does not exist, `Err` only when the backend
///   cannot answer. An iterating method returns `Result<impl Iterator>`: the `Result` covers
///   starting the iteration, once per call, never one per item (an item the backend cannot
///   deliver mid-iteration has no error channel: such a storage collects first, as the defaults
///   of [`Self::vertices_by_label`] / [`Self::edges_by_label`] do). The engine fails the query
///   that read with the error, located at the step that read; the [`Graph`](crate::graph::Graph)
///   unit rolls back as for any failing query.
/// - **State beyond single elements** (the unit methods, [`Self::capabilities`],
///   [`Self::last_commit_seq`], [`Self::statistics`], the schema, catalog, compression, property
///   index and memory methods, [`Self::shrink_to_fit`], [`Self::execution_policy`],
///   [`Self::layer_diff`]): the engine
///   reads these once per query or unit (never per traverser) and fails the query, import or
///   transaction with the error; a failed [`Self::rollback_unit`] still closes the unit and
///   poisons a [`Graph`](crate::graph::Graph) holding the storage (see
///   there).
///
/// [`TraversalGraph`] never fails an element read; its methods are `#[inline]`, so the `Result`
/// costs a generic caller nothing once inlined.
pub trait GraphStorage: Send + Sync {
    /// Opaque, storage-local vertex handle.
    ///
    /// **Contract:** a handle to a removed vertex must never resolve to another vertex, also not
    /// to one that a backend stores in the same place later (slot reuse). Reads through such a
    /// *stale* handle behave as "removed": [`Self::contains_vertex`] is `Ok(false)`, `vertex_id`,
    /// `vertex_label` and `vertex_properties` are `Ok(None)`, `vertex_labels` is empty, adjacency
    /// is empty; writes fail with [`GraphError::ElementRemoved`] and `drop_vertex` is a no-op.
    /// [`TraversalGraph`] meets this with generational handles
    /// ([`VertexHandle`]). Checked by `stale_handle_never_aliases` in
    /// `graphersal-storage-tests`.
    type VertexId: Eq + std::hash::Hash + Clone + Copy + Send + Sync + std::fmt::Debug;
    /// Opaque, storage-local edge handle. The contract of [`Self::VertexId`] applies: a handle
    /// to a removed edge never resolves to another edge.
    type EdgeId: Eq + std::hash::Hash + Clone + Copy + Send + Sync + std::fmt::Debug;

    /// The number of vertices currently stored.
    ///
    /// `Err` when the backend cannot answer now ([`GraphError::StorageFailed`]); see "Errors of
    /// the storage methods" on the trait.
    fn vertex_count(&self) -> Result<usize, GraphError>;
    /// The number of edges currently stored. `Err` as for [`Self::vertex_count`].
    fn edge_count(&self) -> Result<usize, GraphError>;

    /// Iterates every vertex handle. The `Result` covers starting the scan (once per call, never
    /// per item); `Err` as for [`Self::vertex_count`].
    fn vertices(&self) -> Result<impl Iterator<Item = Self::VertexId> + '_, GraphError>;
    /// Iterates every edge handle. `Err` as for [`Self::vertices`].
    fn edges(&self) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError>;

    /// Looks up a vertex handle by its stored string id: `Ok(None)` when no vertex has it, `Err`
    /// when the backend cannot answer.
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<Self::VertexId>, GraphError>;
    /// Looks up an edge handle by its stored string id; see [`Self::get_vertex_by_id`].
    fn get_edge_by_id(&self, id: &str) -> Result<Option<Self::EdgeId>, GraphError>;

    /// Iterates the outgoing edges of `node` (empty for a stale handle). The `Result` covers
    /// starting the iteration, once per vertex; `Err` when the backend cannot answer.
    fn out_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError>;
    /// Iterates the incoming edges of `node`; see [`Self::out_edges`].
    fn in_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError>;

    /// The stored string id of a vertex, `Ok(None)` for a stale handle, `Err` when the backend
    /// cannot answer.
    fn vertex_id(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError>;
    /// The stored string id of an edge; see [`Self::vertex_id`].
    fn edge_id(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError>;

    /// Returns the vertex's *primary* label — the first label ever assigned, or `None` for an
    /// unlabeled vertex. TinkerPop's single-valued `label()`/`elementMap()` contract is built on
    /// this; a vertex that carries more than one label (see [`Self::vertex_labels`]) still returns
    /// exactly one value here. `Err` when the backend cannot answer.
    fn vertex_label(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError>;
    /// The edge's label, or `None` for an unlabeled edge; `Err` as for [`Self::vertex_label`].
    fn edge_label(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError>;

    /// Returns the vertex's full ordered, deduplicated label set. Empty means no labels (or a
    /// stale handle); a non-empty set's first entry is the vertex's primary label, the one
    /// [`Self::vertex_label`] returns. This is the storage-level primitive behind the `labels()`
    /// step and GQL's `(n:A:B)` pattern. `Err` when the backend cannot answer.
    fn vertex_labels(&self, node: Self::VertexId) -> Result<&[CompactString], GraphError>;

    /// Returns `true` iff `label` is one of the vertex's labels (see [`Self::vertex_labels`]).
    #[inline]
    fn vertex_has_label(&self, node: Self::VertexId, label: &str) -> Result<bool, GraphError> {
        Ok(self
            .vertex_labels(node)?
            .iter()
            .any(|l| l.as_str() == label))
    }

    /// The vertex's property map, `Ok(None)` for a stale handle, `Err` when the backend cannot
    /// answer.
    fn vertex_properties(&self, node: Self::VertexId) -> Result<Option<&PropertyMap>, GraphError>;
    /// The edge's property map; see [`Self::vertex_properties`].
    fn edge_properties(&self, edge: Self::EdgeId) -> Result<Option<&PropertyMap>, GraphError>;

    /// The `(source, target)` vertex handles of an edge, `Ok(None)` for a stale handle, `Err`
    /// when the backend cannot answer.
    #[allow(clippy::type_complexity)]
    fn edge_endpoints(
        &self,
        edge: Self::EdgeId,
    ) -> Result<Option<(Self::VertexId, Self::VertexId)>, GraphError>;

    /// `true` iff `node` refers to a vertex that still exists (see [`Self::VertexId`]). Lets the
    /// pipeline tell a removed vertex from a live one without an id or label (`id()`/`label()` of
    /// a removed vertex fail with [`GraphError::ElementRemoved`]). `Err` when the backend cannot
    /// answer.
    ///
    /// Default: [`Self::vertex_properties`] is `Some`, which every live vertex has.
    #[inline]
    fn contains_vertex(&self, node: Self::VertexId) -> Result<bool, GraphError> {
        Ok(self.vertex_properties(node)?.is_some())
    }

    /// `true` iff `edge` refers to an edge that still exists; see [`Self::contains_vertex`].
    ///
    /// Default: [`Self::edge_endpoints`] is `Some`, which every live edge has.
    #[inline]
    fn contains_edge(&self, edge: Self::EdgeId) -> Result<bool, GraphError> {
        Ok(self.edge_endpoints(edge)?.is_some())
    }

    /// Vertices whose label set contains `label` — under multi-label this is set membership, not
    /// primary-label equality, so a vertex tagged with `label` alongside others is still returned.
    /// `Err` when the backend cannot answer.
    ///
    /// Default: [`Self::vertices`] filtered by [`Self::vertex_has_label`], collected first so that
    /// a failing label read is this call's `Err` (an iterator has no per-item error channel). A
    /// storage with a label index, or one that wants the scan lazy, overrides it.
    fn vertices_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = Self::VertexId> + 'a>, GraphError> {
        let mut found = Vec::new();
        for node in self.vertices()? {
            if self.vertex_has_label(node, label)? {
                found.push(node);
            }
        }
        Ok(Box::new(found.into_iter()))
    }

    /// Edges whose label equals `label`. `Err` when the backend cannot answer.
    ///
    /// Default: [`Self::edges`] filtered by [`Self::edge_label`], collected first like
    /// [`Self::vertices_by_label`].
    fn edges_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = Self::EdgeId> + 'a>, GraphError> {
        let mut found = Vec::new();
        for edge in self.edges()? {
            if self.edge_label(edge)? == Some(label) {
                found.push(edge);
            }
        }
        Ok(Box::new(found.into_iter()))
    }

    /// One page of a vertex scan: appends at most `max` vertex handles to `out`, continuing the
    /// scan at `cursor` (`0` starts it), and answers the cursor of the next page, `None` when
    /// the scan is done. Without `label` the pages together hold every vertex of
    /// [`Self::vertices`], with it every vertex of [`Self::vertices_by_label`], each exactly
    /// once, as long as the storage does not change between the calls (a cursor means nothing
    /// to a changed storage). The cursor is the storage's own number (a position, a slot);
    /// only the storage reads it.
    ///
    /// The engine pages the source scan of a reading traversal through it, so a filter or an
    /// expansion followed by a count or a GQL aggregation holds one page at a time instead of
    /// every scanned element (issue #37). `Err` when the backend cannot answer.
    ///
    /// Default: `Err(`[`GraphError::Unsupported`]`)`: the engine then scans with
    /// [`Self::vertices`] / [`Self::vertices_by_label`] at once, as without paging. A storage
    /// that can resume a scan cheaply overrides it.
    fn vertex_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::VertexId>,
    ) -> Result<Option<usize>, GraphError> {
        let _ = (label, cursor, max, out);
        Err(GraphError::unsupported("vertex_scan_page"))
    }

    /// One page of an edge scan: the edges of [`Self::edges`] (without `label`) or of
    /// [`Self::edges_by_label`] (with it); see [`Self::vertex_scan_page`].
    ///
    /// Default: `Err(`[`GraphError::Unsupported`]`)`, as [`Self::vertex_scan_page`].
    fn edge_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::EdgeId>,
    ) -> Result<Option<usize>, GraphError> {
        let _ = (label, cursor, max, out);
        Err(GraphError::unsupported("edge_scan_page"))
    }

    /// Where the vertex `node` comes from in a layered storage ([`LayerOrigin`]: `Base`,
    /// `Added`, `Modified`); `Ok(None)` for a removed vertex (a stale handle), as the other
    /// element reads answer. `Err` when the backend cannot answer.
    ///
    /// Default: [`LayerOrigin::Base`] for every live vertex ([`Self::contains_vertex`]): a
    /// storage without layers has nothing else, so a query asking for the origin stays
    /// portable. A layered storage overrides it and keeps it cheap for an untouched element
    /// (`LayeredGraph`: one bit test); the engine asks it per traverser.
    fn vertex_layer(&self, node: Self::VertexId) -> Result<Option<LayerOrigin>, GraphError> {
        Ok(self.contains_vertex(node)?.then_some(LayerOrigin::Base))
    }

    /// The edge counterpart of [`Self::vertex_layer`]. Default: [`LayerOrigin::Base`] for every
    /// live edge ([`Self::contains_edge`]).
    fn edge_layer(&self, edge: Self::EdgeId) -> Result<Option<LayerOrigin>, GraphError> {
        Ok(self.contains_edge(edge)?.then_some(LayerOrigin::Base))
    }

    /// What a layered storage changed against its base: the added, removed and modified
    /// elements the `request` selects, in the order [`LayerDiff`] documents (removed elements
    /// with their base values: they cannot be traversed). `Err` when the backend cannot answer.
    ///
    /// Default: an empty diff ([`LayerDiff::default`]), the answer of a storage without layers.
    /// A layered storage walks only what its layer holds, never every base element.
    fn layer_diff(&self, request: &LayerDiffRequest) -> Result<LayerDiff, GraphError> {
        let _ = request;
        Ok(LayerDiff::default())
    }

    /// A layered storage at a glance ([`LayerSummary`]: the base's name and identity, the
    /// counts of added, modified and removed vertices and edges, its own bytes beside the
    /// shared base's), for front ends that show whether a graph is a layer. `Err` when the
    /// backend cannot answer.
    ///
    /// Default: `None`, the answer of a storage without layers. A layered storage answers from
    /// its own bookkeeping (counters, cached footprints), never from a diff walk.
    fn layer_summary(&self) -> Result<Option<LayerSummary>, GraphError> {
        Ok(None)
    }

    /// The element counts this storage keeps up to date (see [`GraphStatistics`]), or `None` if
    /// it keeps none. Default: `None`. The executor reads label counts only through this: with
    /// `None`, a fused count per label (`group_count_pushdown`) scans the elements instead, with the
    /// same result. A storage that reports statistics must report exactly what
    /// [`GraphStatistics::from_storage`] computes from its data.
    ///
    /// `Err` when the storage cannot read its statistics now (a backend error,
    /// [`GraphError::StorageFailed`]); the query that asked fails with it.
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        Ok(None)
    }

    /// Infers the schema the currently stored vertices and edges satisfy (see
    /// [`SchemaInferer`]). Never stores anything. `Err` when the storage cannot read its data
    /// (a backend error).
    fn infer_schema(&self) -> Result<GraphSchema, GraphError>
    where
        Self: Sized,
    {
        SchemaInferer::infer_from_storage(self)
    }

    /// Replaces the stored schema. In mode `Open`/`Closed` an implementation validates ALL
    /// existing data first (one pass) and, if anything violates it, leaves the graph and its
    /// current schema unchanged and returns
    /// [`SchemaError::ExistingDataViolatesSchema`](crate::error::SchemaError) (inside
    /// [`GraphError::Schema`]); mode `None` applies without validation. Storing the empty schema
    /// ([`GraphSchema::is_empty`]) removes the schema.
    ///
    /// **Contract: the stored data always satisfies a stored schema of mode `Open`/`Closed`.** A
    /// storage with schemas rejects (or never stores) every write that violates the schema in
    /// force: `insert_*`, property, label and removal writes check it as `TraversalGraph`'s do
    /// (`SchemaValidator`, through the public write-check helpers). The engine relies on it: a
    /// schema change that keeps the mode `Open`/`Closed` checks only the elements of the labels
    /// whose declaration was added, changed or removed (`TraversalGraph`'s implementation, and
    /// the preview of [`validate_schema`](crate::GraphTraversalSource::validate_schema) on any
    /// storage), never the other labels; a change of the mode checks everything.
    ///
    /// Default: [`GraphError::Unsupported`]; a backend with schemas overrides this together with
    /// [`Self::get_schema`].
    fn set_schema(&mut self, schema: GraphSchema) -> Result<(), GraphError> {
        let _ = schema;
        Err(GraphError::Unsupported {
            operation: "schemas",
        })
    }

    /// The schema this graph *stores* (set by [`Self::set_schema`]), never an inferred one:
    /// `None` when no schema is stored. A snapshot (`subgraph()`) copies only what is stored.
    /// Default: `Ok(None)`. `Err` when the storage cannot read its schema now (a backend
    /// error).
    fn get_schema(&self) -> Result<Option<GraphSchema>, GraphError> {
        Ok(None)
    }

    /// The schema declared for the top-level property `key` on an element with these `labels`
    /// in the graph's *stored* schema, independent of its
    /// [`SchemaMode`](crate::graph::schema::SchemaMode). Uses the first label (in order) whose
    /// schema declares `key`. Default: `Ok(None)`, no declarations; `Err` when the storage
    /// cannot read its schema now (a backend error).
    ///
    /// This never consults an inferred schema: importers use it to restore logical types only
    /// from what the consumer explicitly declared.
    fn declared_property_schema(
        &self,
        kind: GraphNodeType,
        labels: &[CompactString],
        key: &str,
    ) -> Result<Option<PropertySchema>, GraphError> {
        let _ = (kind, labels, key);
        Ok(None)
    }

    /// Every stored [definition](crate::catalog) (saved queries, ...), by kind code
    /// and then by name (byte order). Default: none. `Err` when the storage cannot read its
    /// catalog now (a backend error).
    fn definitions(&self) -> Result<impl Iterator<Item = &Definition> + '_, GraphError> {
        Ok(std::iter::empty())
    }

    /// The stored definition of `kind` named `name`. Default: `Ok(None)`. `Err` when the
    /// storage cannot read its catalog now (a backend error).
    fn definition(
        &self,
        kind: DefinitionKind,
        name: &str,
    ) -> Result<Option<&Definition>, GraphError> {
        let _ = (kind, name);
        Ok(None)
    }

    /// Stores `definition`, replacing the one of the same kind and name. It is
    /// [validated](Definition::validate) first; a refused definition is
    /// [`GraphError::Definition`] and changes nothing. Storing an equal definition again is
    /// not a change.
    ///
    /// A catalog change is a database change like a schema change: an atomic storage records
    /// it in the open unit (rolled back with it, reported by [`Self::unit_changes`] as
    /// `definitions`) and captures it as a [`Mutation::SetDefinition`](crate::graph::Mutation)
    /// for the commit hooks; [`TraversalGraph`] makes a call outside any unit a unit of its own
    /// and holds at most [`MAX_DEFINITIONS`](crate::graph::definition::MAX_DEFINITIONS).
    ///
    /// Default: [`GraphError::Unsupported`]; a backend with a catalog overrides this together
    /// with [`Self::definitions`], [`Self::definition`] and [`Self::remove_definition`].
    fn set_definition(&mut self, definition: Definition) -> Result<(), GraphError> {
        let _ = definition;
        Err(GraphError::Unsupported {
            operation: "definitions",
        })
    }

    /// Stores every definition of `definitions`, in order, each like [`Self::set_definition`]
    /// (validated and checked against the catalog with the ones before it stored; a list may
    /// name a definition twice, the last one wins). A refused definition returns its error with
    /// the ones before it stored: run it inside a unit ([`Transactional::transaction`]) so
    /// that the unit's rollback takes them back (all or nothing).
    ///
    /// The batch entry of a bulk catalog change (several compression rules, several advisor
    /// recommendations): [`TraversalGraph`] applies the explicit pass of every compression
    /// rule among them in ONE walk over the elements of their labels instead of one walk per
    /// rule, and, outside any unit, makes the whole list one unit of its own (one commit).
    ///
    /// Default: [`Self::set_definition`] for each definition in turn (an override must keep
    /// the same result).
    ///
    /// [`Transactional::transaction`]: crate::graph::Transactional::transaction
    fn set_definitions(&mut self, definitions: Vec<Definition>) -> Result<(), GraphError> {
        for definition in definitions {
            self.set_definition(definition)?;
        }
        Ok(())
    }

    /// Removes the definition of `kind` named `name`; `false` when there is none (nothing
    /// changes). Recorded, captured and a unit of its own like [`Self::set_definition`].
    /// Default: [`GraphError::Unsupported`].
    fn remove_definition(&mut self, kind: DefinitionKind, name: &str) -> Result<bool, GraphError> {
        let _ = (kind, name);
        Err(GraphError::Unsupported {
            operation: "definitions",
        })
    }

    /// Removes every definition of `definitions` (kind and name), in order, each like
    /// [`Self::remove_definition`]; a name that is not stored is skipped. Answers how many
    /// were removed.
    ///
    /// The batch entry of a bulk catalog removal: [`TraversalGraph`] runs the explicit pass of
    /// every compression rule among them in ONE walk over the elements of their labels instead
    /// of one walk per rule, and, outside any unit, makes the whole list one unit of its own
    /// (one commit).
    ///
    /// Default: [`Self::remove_definition`] for each definition in turn (an override must keep
    /// the same result).
    fn remove_definitions(
        &mut self,
        definitions: &[(DefinitionKind, &str)],
    ) -> Result<usize, GraphError> {
        let mut removed = 0;
        for (kind, name) in definitions {
            removed += usize::from(self.remove_definition(*kind, name)?);
        }
        Ok(removed)
    }

    /// Re-runs the explicit pass of the compression rule `name` (book page "Compressed
    /// Properties"): rebuilds its dictionary from the current values and re-encodes the values
    /// at its path. Changes no logical data, records and captures nothing. `Ok(false)`: no such
    /// rule. Default: [`GraphError::Unsupported`] (a storage without compressed properties keeps
    /// compression rules in its catalog like any other definition, but never applies them).
    fn recompress(&mut self, name: &str) -> Result<bool, GraphError> {
        let _ = name;
        Err(GraphError::unsupported("compressed properties"))
    }

    /// What the compression rule `name` holds right now: the compressed values at its path,
    /// their plain and stored sizes, its dictionary size. `Ok(None)`: no such rule, or a storage
    /// without compressed properties (the default). `Err`: a backend error.
    fn compression_stats(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::CompressionStats>, GraphError> {
        let _ = name;
        Ok(None)
    }

    /// Estimates compression rules for one `(element, label, path)` without changing anything
    /// (book page "Compressed Properties", section "Estimating the gain"): what each candidate
    /// of `request` would hold over the current values. Reads only: no unit, no commit, no
    /// catalog change. A storage should stop early, with `cancelled` set, when
    /// [`CompressionEstimateRequest::cancel_token`](crate::graph::CompressionEstimateRequest::cancel_token)
    /// is cancelled. Default: [`GraphError::Unsupported`] (a storage without compressed
    /// properties).
    fn estimate_compression(
        &self,
        request: &crate::graph::CompressionEstimateRequest,
    ) -> Result<crate::graph::CompressionEstimate, GraphError> {
        let _ = request;
        Err(GraphError::unsupported("compressed properties"))
    }

    /// The property indexes this storage maintains and serves (book page "Property Indexes"),
    /// with their current stats: one entry per index the lookups below answer. The optimizer
    /// reads it once per run to pick an index, so it must be cheap (no walk over the data).
    /// Default: none (a storage without property indexes keeps index definitions in its catalog
    /// like any other definition, but never serves them). `Err` when the storage cannot read
    /// them now (a backend error): the query being planned fails with it.
    fn property_indexes(&self) -> Result<Vec<crate::graph::PropertyIndexInfo>, GraphError> {
        Ok(Vec::new())
    }

    /// The vertices labelled `label` whose top-level property `key` lies in `range`, read from
    /// the property index on `(vertex, label, key)`; `Ok(None)` when there is no such index
    /// (the default). The result may hold MORE vertices than the range does (the caller
    /// re-checks every condition), never fewer, each vertex once; the order is unspecified. A
    /// storage claiming [`StorageCapabilities::exact_property_index_lookups`] returns EXACTLY
    /// the vertices whose value equals the point for an equality slice
    /// ([`PropertyIndexRange::equal`](crate::graph::PropertyIndexRange::equal)) of a string,
    /// boolean, uuid or temporal value: the caller then does not re-check that condition.
    /// `Err` when the index cannot be read now (a backend error): the step that asked fails
    /// with it, it never falls back to a scan.
    fn vertices_by_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'a>>, GraphError> {
        let _ = (label, key, range);
        Ok(None)
    }

    /// The edge counterpart of [`Self::vertices_by_property_index`].
    fn edges_by_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'a>>, GraphError> {
        let _ = (label, key, range);
        Ok(None)
    }

    /// The vertices labelled `label` whose top-level property `key`, transformed by
    /// `transform` (`to_lower`: the lowered text of a string value), lies in `range`, read from
    /// the property index on `(vertex, label, key, transform)` (book page "Property Indexes",
    /// section "Case-insensitive search"); `None` when there is no such index (the default).
    /// The same contract as [`Self::vertices_by_property_index`]: a superset, each vertex once;
    /// with [`StorageCapabilities::exact_property_index_lookups`], an `each` lookup of such a
    /// point returns exactly the vertices whose value is it or an array holding it, a
    /// `to_lower` (`["each", "to_lower"]`) lookup exactly those whose string value (string
    /// array element) lowers to it.
    /// A storage serving such an index must report its
    /// [`skipped`](crate::graph::PropertyIndexStats::skipped) count in
    /// [`Self::property_indexes`].
    fn vertices_by_transformed_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'a>>, GraphError> {
        let _ = (label, key, transform, range);
        Ok(None)
    }

    /// The edge counterpart of [`Self::vertices_by_transformed_property_index`].
    fn edges_by_transformed_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'a>>, GraphError> {
        let _ = (label, key, transform, range);
        Ok(None)
    }

    /// The EXACT number of elements of kind `element` whose top-level property `key`
    /// (transformed by `transform`, if any) lies in `range`, read from the property index on
    /// `(element, label, key, transform)` (`label` `None`: the label-less index) without
    /// visiting the elements (book page "Property Indexes", section "Counting from an index");
    /// `Ok(None)` when the storage cannot count that slice exactly (the default) or has no such
    /// index: the caller then counts the candidates of the lookup methods above, re-checking
    /// each. Unlike a lookup, the count must never include an element outside the slice. The
    /// engine asks only for slices whose every element matches the condition (an equality on
    /// a string, boolean, uuid or temporal value, with a known transform or none), and only of a
    /// storage claiming [`StorageCapabilities::exact_property_index_lookups`].
    fn count_by_property_index(
        &self,
        element: crate::graph::ElementKind,
        label: Option<&str>,
        key: &str,
        transform: Option<&crate::graph::PropertyIndexTransform>,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<u64>, GraphError> {
        let _ = (element, label, key, transform, range);
        Ok(None)
    }

    /// The repeated values that keep the UNIQUE property index `name` from being served
    /// (book page "Property Indexes", section "Unique indexes"); `Ok(None)` when the index is
    /// served, is not unique, does not exist, or the storage serves no property indexes (the
    /// default).
    ///
    /// The contract of a storage that serves a unique index
    /// ([`PropertyIndexDefinition::is_unique`](crate::graph::PropertyIndexDefinition::is_unique),
    /// listed with [`PropertyIndexInfo::unique`](crate::graph::PropertyIndexInfo::unique) in
    /// [`Self::property_indexes`]):
    ///
    /// - every write that would give an element of the index a key another element of the
    ///   index already holds ([`Self::insert_vertex`], [`Self::insert_edge`], the property
    ///   writes, [`Self::add_vertex_label`], [`Self::set_edge_label`], ...) fails with
    ///   [`GraphError::UniqueViolation`] (built with [`GraphError::unique_violation`]) and
    ///   changes nothing; the check is immediate, at each write, never deferred to the commit;
    /// - keys compare as `has()` does (with the index's transform: `to_lower` compares the
    ///   lowered text); `null` and values the index does not hold are never part of
    ///   uniqueness;
    /// - an index stored over data that holds a key more than once (a load, a replay, a
    ///   [`Self::set_definition`]: stores never check the data) is neither served nor
    ///   enforced, and this method returns the report (up to
    ///   [`UniqueIndexDuplicates::MAX_VALUES`](crate::graph::UniqueIndexDuplicates::MAX_VALUES)
    ///   values with their counts and up to
    ///   [`UniqueIndexDuplicates::MAX_EXAMPLES`](crate::graph::UniqueIndexDuplicates::MAX_EXAMPLES)
    ///   example ids each); the front ends that create an index refuse such data with
    ///   [`DefinitionError::UniqueIndexDuplicates`](crate::error::DefinitionError::UniqueIndexDuplicates)
    ///   through it.
    fn unique_index_duplicates(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::UniqueIndexDuplicates>, GraphError> {
        let _ = name;
        Ok(None)
    }

    // Mutation methods required for side-effect steps
    /// Stores a new vertex exactly as given: the storage primitive every storage implements
    /// (the heap level under SQL's `INSERT`). It applies no schema defaults; it coerces and
    /// validates against the stored schema as every write does. Imports, change sets
    /// ([`Self::apply_change_set`]), replay and recovery, subgraph copies and loads call it, so
    /// they reproduce stored data and never generate a value. Creating an element the way a
    /// query does (with the schema's `default`/`defaultFunction`) is [`Self::add_vertex`].
    ///
    /// `labels` is the vertex's initial label set, in insertion order; an empty
    /// vec means no labels. A duplicate label in `labels` is deduplicated, not an error — labels
    /// are a set, not a multiset. Rejects a label containing the literal substring `"::"` (D9):
    /// the GraphSON and GraphML vertex-side multi-label encoding joins labels with `"::"`, so such a label would
    /// be ambiguous with the delimiter on export.
    fn insert_vertex(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<Self::VertexId, GraphError>;

    /// Adds a single label to an existing vertex. Returns `Ok(true)` if the label set actually
    /// changed, `Ok(false)` if the vertex already carried this label (a no-op, not an error), and
    /// `Err` for an invalid vertex handle or when the vertex would violate the schema under the
    /// new label set. Behind the `add_label()` step (a Graphersal extension, TinkerPop has none)
    /// and GQL's `SET n:Admin`.
    fn add_vertex_label(
        &mut self,
        node: Self::VertexId,
        label: CompactString,
    ) -> Result<bool, GraphError>;

    /// Removes a single label from an existing vertex. Returns `Ok(true)` if the label was present
    /// and is now removed, `Ok(false)` if the vertex never carried it, and `Err` for an invalid
    /// vertex handle or when the vertex would violate the schema under the remaining labels.
    /// Behind the `drop_label()` step and GQL's `REMOVE n:Admin`, mirroring
    /// [`Self::add_vertex_label`].
    fn remove_vertex_label(
        &mut self,
        node: Self::VertexId,
        label: &str,
    ) -> Result<bool, GraphError>;

    /// Changes the label of an existing edge (edges stay single-labeled; an unlabeled edge
    /// gets `label`). Returns `Ok(true)` if the label changed, `Ok(false)` if the edge already
    /// carried `label` (a no-op, not an error), and `Err` for an invalid edge handle or when the
    /// edge would violate the schema under the new label. The use case is fixing unlabeled or
    /// mislabeled edges, e.g. before freezing a schema as `closed`; the `set_label()` step calls it.
    ///
    /// A schema-enforcing implementation checks the edge as it is stored against the new label
    /// (`Closed`: the label is declared and the endpoints match a declared connection; `Open`
    /// and `Closed`: the new label's `required` keys are present and the stored values have the
    /// declared types) and changes nothing on a violation. Stored values are not coerced (reads
    /// never coerce): later writes coerce by the new label's declarations.
    ///
    /// Default: [`GraphError::Unsupported`].
    fn set_edge_label(
        &mut self,
        edge: Self::EdgeId,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        let _ = (edge, label);
        Err(GraphError::Unsupported {
            operation: "changing an edge label",
        })
    }

    /// Stores a new directed edge between two vertices exactly as given: the edge counterpart
    /// of [`Self::insert_vertex`] (the required primitive; no schema defaults). Creating an edge
    /// the way a query does is [`Self::add_edge`].
    fn insert_edge(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: Self::VertexId,
        to: Self::VertexId,
        properties: PropertyMap,
    ) -> Result<Self::EdgeId, GraphError>;

    /// Stores a STUB vertex: a vertex known only by its id, without labels or properties, that
    /// a later [`Self::complete_vertex_stub`] fills. The file importers (GraphSON, GraphML) call
    /// it for an edge endpoint whose own record comes later in the file, so they can store
    /// every edge as soon as they read it instead of buffering the edges until every vertex is
    /// known. A stub never outlives the import that made it: the importer completes every stub
    /// or fails (and a failed live import rolls its unit back).
    ///
    /// A stub is not checked against the schema (it has no labels yet), and an edge with a stub
    /// endpoint is stored without the schema's connection check (the endpoint's labels are not
    /// known yet); [`Self::complete_vertex_stub`] runs both checks. The id must be free
    /// (`GraphError::VertexIdUniqueConstraint`). Inside a unit, change capture reports a stub
    /// completed in the same unit as ONE `AddVertex` with its completed state.
    ///
    /// Default: [`Self::insert_vertex`] with no labels and no properties: right on a graph
    /// without a schema, refused by a schema that requires labels or properties.
    fn insert_vertex_stub(&mut self, id: CompactString) -> Result<Self::VertexId, GraphError> {
        self.insert_vertex(Some(id), Vec::new(), PropertyMap::default())
    }

    /// Completes a stub made by [`Self::insert_vertex_stub`] with its labels and properties: the
    /// vertex then holds exactly what [`Self::insert_vertex`] would have stored, checked the
    /// same way, and the schema's connection check runs for every edge it already has (an
    /// edge whose other endpoint is still a stub is checked when that one is completed). On an
    /// error nothing is changed.
    ///
    /// A vertex that is not a stub is refused with `GraphError::Unsupported`.
    ///
    /// Default: every label with [`Self::add_vertex_label`], then every property with
    /// [`Self::set_vertex_property`], so a storage without its own stubs gets the same data
    /// (checked write by write; it cannot tell a stub from an empty vertex).
    fn complete_vertex_stub(
        &mut self,
        vertex: Self::VertexId,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<(), GraphError> {
        for label in labels {
            self.add_vertex_label(vertex, label)?;
        }
        for (key, value) in properties {
            self.set_vertex_property(vertex, key, value)?;
        }
        Ok(())
    }

    /// Creates a vertex the way a query does (SQL's `INSERT`): the stored schema's create-time
    /// defaults first, then [`Self::insert_vertex`]. The same as [`Self::add_vertex_with`] with
    /// [`CreateContext::for_storage`] (`now`/`today` = the start of the outermost open unit,
    /// else the system clock). Same arguments as [`Self::insert_vertex`]; on a graph whose
    /// schema declares no defaults both store the same.
    ///
    /// Do not override it: a storage that wants its own create path overrides
    /// [`Self::add_vertex_with`], which this calls.
    fn add_vertex(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<Self::VertexId, GraphError> {
        let context = CreateContext::for_storage(self)?;
        self.add_vertex_with(id, labels, properties, &context)
    }

    /// Creates an edge the way a query does: the edge counterpart of [`Self::add_vertex`]
    /// ([`Self::add_edge_with`] with [`CreateContext::for_storage`]).
    fn add_edge(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: Self::VertexId,
        to: Self::VertexId,
        properties: PropertyMap,
    ) -> Result<Self::EdgeId, GraphError> {
        let context = CreateContext::for_storage(self)?;
        self.add_edge_with(id, label, from, to, properties, &context)
    }

    /// Creates a vertex the way a query does (`add_v`, `mergeV` on create) at the time
    /// `context` carries: first adds the stored schema's create-time defaults
    /// (`default`/`defaultFunction` of every top-level property the labels declare and
    /// `properties` lacks, in mode `open` and `closed`; see
    /// [`Annotations`](crate::graph::schema::Annotations)), then calls [`Self::insert_vertex`],
    /// which coerces and validates as always. [`Self::insert_vertex`] itself stores exactly what
    /// it is given: imports, change sets and replay use it, so they never apply defaults.
    ///
    /// `context` carries the time `defaultFunction` `now`/`today` store
    /// ([`CreateContext::now`]): a query passes one per execution (pinned by the script DSL's
    /// evaluation `now()` or [`GraphTraversalSource::with_now`](crate::GraphTraversalSource::with_now),
    /// else the unit's start, [`Self::unit_started_at`]); [`Self::add_vertex`] builds one with
    /// [`CreateContext::for_storage`], [`CreateContext::at`] pins a time. The stored value is a
    /// plain value, recorded as such in the change set and the journal, so replay is
    /// deterministic.
    ///
    /// This is the one override point of the create path for vertices: the default
    /// implementation reads the schema through [`Self::get_schema`]; a storage that can borrow
    /// its schema overrides it to save that copy (and still ends in [`Self::insert_vertex`]).
    fn add_vertex_with(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        mut properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<Self::VertexId, GraphError> {
        if let Some(schema) = self.get_schema()? {
            // A repeated label changes nothing: the first label declaring a key decides.
            crate::graph::schema::defaults::fill_defaults(
                &schema,
                GraphNodeType::Vertex,
                &labels,
                &mut properties,
                context,
            );
        }
        self.insert_vertex(id, labels, properties)
    }

    /// Creates an edge the way a query does (`add_e`, `mergeE` on create) at the time `context`
    /// carries: the edge counterpart of [`Self::add_vertex_with`] (the label's create-time
    /// defaults, then [`Self::insert_edge`]) and the one override point of the edge create path.
    fn add_edge_with(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: Self::VertexId,
        to: Self::VertexId,
        mut properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<Self::EdgeId, GraphError> {
        if let Some(schema) = self.get_schema()? {
            crate::graph::schema::defaults::fill_defaults(
                &schema,
                GraphNodeType::Edge,
                label.as_slice(),
                &mut properties,
                context,
            );
        }
        self.insert_edge(id, label, from, to, properties)
    }

    /// Sets (inserts or overwrites) one property on a vertex.
    fn set_vertex_property(
        &mut self,
        node: Self::VertexId,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError>;

    /// Sets (inserts or overwrites) one property on an edge.
    fn set_edge_property(
        &mut self,
        edge: Self::EdgeId,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError>;

    /// Sets the value at a JSONPath below a vertex property (`property(jpath(..), value)`): the
    /// first path segment names the stored property, the rest descends into its value. See
    /// [`crate::JsonPath`] for the write rules (missing keys are created, `[len]` appends, any
    /// mismatch is an error).
    ///
    /// The default reads the top-level property, applies the write to a copy and stores the
    /// whole result through [`Self::set_vertex_property`], so schema enforcement sees the
    /// complete resulting value; a backend may override it to mutate in place.
    fn set_vertex_property_path(
        &mut self,
        node: Self::VertexId,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        let name = path_property_name(path)?;
        let existing = self
            .vertex_properties(node)?
            .and_then(|props| props.get(name.as_str()));
        let (key, resulting) = write_path(existing, path, value)?;
        self.set_vertex_property(node, key, resulting)
    }

    /// Edge counterpart of [`Self::set_vertex_property_path`].
    fn set_edge_property_path(
        &mut self,
        edge: Self::EdgeId,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        let name = path_property_name(path)?;
        let existing = self
            .edge_properties(edge)?
            .and_then(|props| props.get(name.as_str()));
        let (key, resulting) = write_path(existing, path, value)?;
        self.set_edge_property(edge, key, resulting)
    }

    /// Removes the value at a JSONPath below a vertex property (`remove_property(jpath(..))`):
    /// the first segment names the stored property, the rest descends into its value; a
    /// one-segment path is a plain [`Self::drop_vertex_property`]. An object key is removed
    /// (an emptied parent stays), an array element is removed with shift (`[-k]` counts from the
    /// end). A missing path, an out-of-range index or a type mismatch on the way is NOT an
    /// error: nothing changes. See [`crate::JsonPath`].
    ///
    /// The default computes the whole resulting property on a copy and stores it through
    /// [`Self::set_vertex_property`], so schema enforcement sees the complete value; a backend
    /// may override it to mutate in place.
    fn remove_vertex_property_path(
        &mut self,
        node: Self::VertexId,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        if let Some(name) = single_segment_name(path) {
            return self.drop_vertex_property(name, node);
        }
        let Some(props) = self.vertex_properties(node)? else {
            return Err(GraphError::vertex_removed());
        };
        let existing = match path.segments().first() {
            Some(crate::value::json_path::JsonPathSegment::Key(name)) => props.get(name.as_str()),
            _ => None,
        };
        match remove_path(existing, path) {
            Some((key, resulting)) => self.set_vertex_property(node, key, resulting),
            None => Ok(()),
        }
    }

    /// Edge counterpart of [`Self::remove_vertex_property_path`].
    fn remove_edge_property_path(
        &mut self,
        edge: Self::EdgeId,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        if let Some(name) = single_segment_name(path) {
            return self.drop_edge_property(name, edge);
        }
        let existing = match path.segments().first() {
            Some(crate::value::json_path::JsonPathSegment::Key(name)) => self
                .edge_properties(edge)?
                .and_then(|props| props.get(name.as_str())),
            _ => None,
        };
        match remove_path(existing, path) {
            Some((key, resulting)) => self.set_edge_property(edge, key, resulting),
            None => Ok(()),
        }
    }

    /// Removes a vertex and its incident edges.
    fn drop_vertex(&mut self, node: Self::VertexId) -> Result<(), GraphError>;

    /// Removes one property from a vertex.
    fn drop_vertex_property(&mut self, prop: &str, node: Self::VertexId) -> Result<(), GraphError>;

    /// Removes an edge.
    fn drop_edge(&mut self, edge: Self::EdgeId) -> Result<(), GraphError>;

    /// Removes one property from an edge.
    fn drop_edge_property(&mut self, prop: &str, edge: Self::EdgeId) -> Result<(), GraphError>;

    /// Shrinks the capacity of internal indices as much as possible. Default: a no-op
    /// (`Ok(())`). `Err`: the storage could not compact (a backend error); its data is
    /// unchanged either way.
    fn shrink_to_fit(&mut self) -> Result<(), GraphError> {
        Ok(())
    }

    /// An approximate memory-footprint snapshot, broken down by subsystem, or `Ok(None)` if this
    /// storage backend does not support introspection. Default: `Ok(None)` — a backend opts in
    /// by overriding this; callers must not assume `Some` just because the trait method exists.
    /// `Err`: the storage cannot measure itself now (a backend error).
    ///
    /// Placed on the trait, not as a `TraversalGraph`-only inherent method, so the pipeline's
    /// storage-backend-agnostic design isn't broken by this diagnostic: a future storage backend
    /// can be substituted without losing (or having to fake) this capability.
    fn memory_usage(&self) -> Result<Option<crate::graph::MemoryStats>, GraphError> {
        Ok(None)
    }

    /// What only the storage can tell about its memory for the memory report
    /// ([`MemoryReport::structure`](crate::graph::MemoryReport::structure)): the totals of
    /// [`Self::memory_usage`], the vertex and edge slots (live, tombstoned, spare), the id and
    /// label index bytes and the shape table, or `None` (the default) when the storage does not
    /// report them. The rest of the memory report (per label and per property, indexes, rules) is
    /// computed for any storage through the read methods; a storage needs nothing for it.
    /// `Err`: a backend error (the memory report fails with it).
    fn memory_structure(&self) -> Result<Option<crate::graph::StructureMemory>, GraphError> {
        Ok(None)
    }

    /// The total of [`Self::memory_usage`] ([`MemoryStats::total_bytes`]), or `None` without
    /// introspection: the figure the estimated memory budget (`memory.limit` without a tracking
    /// allocator) starts every run from. A storage may cache it by its commit position
    /// ([`Self::last_commit_seq`]) so that a run on an unchanged graph does not walk it again;
    /// `TraversalGraph` does (also keyed by its element counts). While an open unit holds
    /// uncommitted changes `TraversalGraph` never walks: it answers its last walk extrapolated
    /// by the element counts (a walk there could not be cached, so every traversal of the unit
    /// would pay one). That figure is an estimate and can be off after large changes inside
    /// the unit; install the tracking allocator for exact figures, or ask
    /// [`Self::memory_usage`], which always walks. Default: [`Self::memory_usage`]'s total,
    /// uncached. `Err`: a backend error; a run under an estimated memory budget fails with it.
    ///
    /// [`MemoryStats::total_bytes`]: crate::graph::MemoryStats::total_bytes
    fn memory_footprint_bytes(&self) -> Result<Option<u64>, GraphError> {
        Ok(self.memory_usage()?.map(|stats| stats.total_bytes()))
    }

    /// A cheap, possibly stale estimate of [`Self::memory_footprint_bytes`] that never walks the
    /// graph, or `None` when the storage has none (the default). The process memory ceiling is
    /// on by default, so every run in the estimated mode (no tracking allocator) takes a starting
    /// footprint: it takes this hint while the hint is below half of the ceiling, and the exact
    /// figure only above (or without a hint). `TraversalGraph` answers the total of its last
    /// walk adjusted by the elements added or removed since, at the average element size of that
    /// walk (`None` before its first walk and, outside an open unit with changes, once its
    /// element count doubled or halved since the walk, so that the caller walks again and the
    /// walk is cached). `Err`: a backend error; a run fails with it.
    fn memory_footprint_hint(&self) -> Result<Option<u64>, GraphError> {
        Ok(None)
    }

    /// The host-set ceiling this storage instance's queries execute under: which `g.with()`
    /// options are locked, and their defaults when a query's own options don't set them. Default:
    /// [`crate::graph::ExecutionPolicy::permissive`] — nothing locked, no defaults overridden,
    /// identical to this crate's pre-policy behavior.
    ///
    /// Placed on the trait, not as a `TraversalGraph`-only inherent method, for the same reason
    /// [`Self::memory_usage`] is: a future storage backend can be substituted without losing this
    /// capability. Returned by value (matching `memory_usage()`'s `Option<MemoryStats>` shape)
    /// rather than by reference, since `ExecutionPolicy` is small and this sidesteps any
    /// lifetime/static-storage question for a default implementation.
    ///
    /// `Err` when the storage cannot read its policy now (a host that keeps it in a backend):
    /// the run that asked fails with it before it executes anything; the engine never falls
    /// back to the permissive policy.
    fn execution_policy(&self) -> Result<crate::graph::ExecutionPolicy, GraphError> {
        Ok(crate::graph::ExecutionPolicy::permissive())
    }

    /// Opens a unit of atomicity and returns its mark.
    ///
    /// The executor opens one unit around every traversal it runs (implicit auto-commit) and
    /// closes it with [`Self::commit_unit`] when the traversal succeeded or
    /// [`Self::rollback_unit`] when it failed, so a failing traversal leaves nothing behind.
    /// Units nest: an inner unit is a savepoint, and rolling it back undoes only what happened
    /// since its mark. Every `begin_unit` is closed by exactly one `commit_unit` or
    /// `rollback_unit` with its own mark, innermost first.
    ///
    /// Default: a non-atomic storage. The mark carries nothing, commit and rollback do nothing,
    /// and a failing traversal keeps the changes it made before the error. [`TraversalGraph`]
    /// implements units with an internal undo log.
    ///
    /// # A unit behind a `Graph` lives inside one guard
    ///
    /// A unit opened on a storage that sits behind a [`Graph`](crate::graph::Graph) through a
    /// write guard (`graph.write().begin_unit()`) must be committed or rolled back under that
    /// SAME guard. Once the guard is dropped with the unit still open, every other thread's
    /// `graph.read()` sees the unit's uncommitted changes, and a Store checkpoint may write them
    /// to disk. To keep one unit over several locks, open it on the graph instead:
    /// [`Graph::begin_unit`](crate::graph::Graph::begin_unit) ...
    /// [`Graph::commit_unit`](crate::graph::Graph::commit_unit) (or `rollback_unit`) on one
    /// thread; the graph holds the lock for the unit and opens the storage's unit at the unit's
    /// first write ([`Self::begin_unit_at`]).
    ///
    /// ```
    /// use graphersal::prelude::*;
    ///
    /// let graph = Graph::new(TraversalGraph::tinkerpop_modern());
    /// // Wrong: `let mark = graph.write().begin_unit();` and closing it under a later guard.
    /// // Right: one unit over several locks, closed on the thread that opened it.
    /// let mark = graph.begin_unit().unwrap();
    /// GraphTraversalSource::new(&mut *graph.write()).add_v("person").iterate().unwrap();
    /// assert_eq!(graph.read().vertex_count(), 7);
    /// graph.commit_unit(mark).unwrap();
    /// ```
    ///
    /// # Errors
    ///
    /// `Err` when the storage cannot open a unit (a backend error,
    /// [`GraphError::StorageFailed`]): then no unit is open and the caller must not close one.
    /// The engine fails the traversal, import or transaction that asked, before it changes
    /// anything.
    fn begin_unit(&mut self) -> Result<UnitMark, GraphError> {
        Ok(UnitMark::default())
    }

    /// [`Self::begin_unit`] with the unit's start time given: when it opens the outermost unit,
    /// [`Self::unit_started_at`] reports `started_at` until the unit closes.
    ///
    /// [`Graph`](crate::graph::Graph) calls it for a unit a thread holds across locks
    /// ([`Graph::begin_unit`](crate::graph::Graph::begin_unit)): the graph takes the unit's
    /// time when the unit opens (from [`Self::next_unit_started_at`], under a lock that keeps
    /// every writer out, so nothing moves the storage's clock in between) but opens the
    /// storage's unit only at the unit's first write, and passes the time here, so reads
    /// before and after the first write see ONE clock value. `started_at` is never earlier than
    /// what [`Self::next_unit_started_at`] returned at the graph's begin; an implementation may
    /// still raise it to keep its own monotonic rule. Inside an open unit it opens a nested unit
    /// and ignores `started_at`.
    ///
    /// Default: [`Self::begin_unit`] (a storage without a unit clock, or one that takes its own
    /// time). A storage that overrides [`Self::unit_started_at`] overrides this and
    /// [`Self::next_unit_started_at`] too; a wrapper forwards both, like `begin_unit`.
    /// Errors as [`Self::begin_unit`]: a held unit's first write fails with it.
    fn begin_unit_at(&mut self, started_at: i128) -> Result<UnitMark, GraphError> {
        let _ = started_at;
        self.begin_unit()
    }

    /// The start time, in nanoseconds since the Unix epoch, the outermost unit would get if it
    /// opened now ([`Self::unit_started_at`]'s value for it): the system clock, never earlier
    /// than the storage's monotonic floor (the previous unit's start, the last commit time).
    /// [`Graph::begin_unit`](crate::graph::Graph::begin_unit) reads it once per held unit and
    /// hands it to [`Self::begin_unit_at`] when the storage's unit opens. Changes nothing.
    ///
    /// Default: `None` (a storage without a unit clock; [`Self::unit_started_at`] stays
    /// `None` too, and the graph pins no time). [`TraversalGraph`] returns its clock. `Err`: the
    /// storage cannot read its clock floor now (a backend error); `Graph::begin_unit` fails
    /// with it and opens nothing.
    fn next_unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        Ok(None)
    }

    /// Closes the innermost unit `mark` and keeps its changes. When it is the outermost unit,
    /// the changes become final.
    ///
    /// On a storage with [commit hooks](crate::graph::CommitHook) the outermost commit of a
    /// unit that changed something runs every `before_commit` first; a veto rolls the whole
    /// unit back (every hook gets `after_rollback`) and is returned as
    /// [`GraphError::CommitRejected`]. The unit is closed either way. Default: a no-op returning
    /// `Ok(())`; see [`Self::begin_unit`]. Behind a [`Graph`](crate::graph::Graph), a unit opened
    /// through a write guard is committed under that same guard ([`Self::begin_unit`], "A unit
    /// behind a `Graph` lives inside one guard").
    fn commit_unit(&mut self, mark: UnitMark) -> Result<(), GraphError> {
        let _ = mark;
        Ok(())
    }

    /// Closes the innermost unit `mark` and undoes every change made since it was opened,
    /// including schema changes; the indexes, counts and id lookups are restored with the data.
    /// Handles taken inside the unit are stale afterwards. `reason` is what the
    /// [commit hooks](crate::graph::CommitHook) receive in `after_rollback` when this is the
    /// outermost unit and it had changed something. Default: a no-op (nothing is undone); see
    /// [`Self::begin_unit`]. Behind a [`Graph`](crate::graph::Graph), a unit opened through a
    /// write guard is rolled back under that same guard.
    ///
    /// # Errors
    ///
    /// `Err` when the storage could not undo the unit (a backend error,
    /// [`GraphError::StorageFailed`]). **The unit counts as closed either way**: the caller
    /// never retries the rollback nor closes the mark again. **A storage that returns `Err`
    /// here is treated as being in an unknown state**: it must either have fully undone the
    /// unit anyway (then it should return `Ok`) or consider itself failed (a durable backend
    /// refuses further work until it has been reopened or recovered). The engine closes the
    /// unit and reports the failure to the caller of the traversal, import or transaction: as
    /// [`GraphError::RollbackFailed`] carrying the error that caused the rollback, or as the
    /// storage's error itself when nothing else had failed (a dry run, an explicit
    /// `rollback_unit`). A rollback during a panic's unwinding cannot report anything: the
    /// engine logs it (`tracing::error!`) and resumes the panic. Behind a
    /// [`Graph`](crate::graph::Graph), every such failure of a rollback the engine runs (also
    /// [`Self::discard_unit`] failing other than with the `Unsupported` of a storage without
    /// change capture, and the unwinding case) **poisons the graph**: it refuses every further
    /// read and write with [`GraphError::Poisoned`] until the host drops it and reopens the
    /// storage ([`Graph::is_poisoned`](crate::graph::Graph::is_poisoned)). On a bare storage (a
    /// `&mut S` with [`Transactional`](crate::graph::Transactional)) there is no graph to
    /// poison: the error is all the caller gets.
    fn rollback_unit(&mut self, mark: UnitMark, reason: &RollbackReason) -> Result<(), GraphError> {
        let _ = (mark, reason);
        Ok(())
    }

    /// What the open unit `mark` currently holds: whether data and whether the schema changed
    /// since it was opened and the change is still in effect (a nested unit that was rolled
    /// back does not count). Asked before the unit is closed; it tells whether a traversal or a
    /// script nested in an enclosing unit (an explicit transaction, a whole-script unit) changed
    /// something, which the commit sequence number cannot tell because only the outermost commit
    /// advances it ([`Execution::mutated`](crate::Execution::mutated),
    /// [`Execution::changes`](crate::Execution::changes)).
    ///
    /// **Part of the `atomic` contract:** a storage whose
    /// [`capabilities`](Self::capabilities) report [`atomic`](crate::graph::StorageCapabilities::atomic)
    /// must implement it; keeping the default (nothing) there makes `Execution::mutated` wrong
    /// for every traversal inside an explicit transaction or a whole-script unit, and the
    /// conformance suite (`graphersal-storage-tests`,
    /// `unit_changes_never_claims_an_undone_change`) fails.
    ///
    /// Default: [`UnitChanges::NONE`] (a non-atomic storage does not track units). `Err`: the
    /// storage cannot tell now (a backend error); the run that asked fails with it.
    fn unit_changes(&self, mark: UnitMark) -> Result<UnitChanges, GraphError> {
        let _ = mark;
        Ok(UnitChanges::NONE)
    }

    /// How many data mutations the open unit `mark` holds that are still in effect
    /// ([`MutationCounts`]: created and dropped vertices and edges, property writes, label
    /// changes; a nested unit that was rolled back counts nothing). Asked right before the
    /// unit commits, it gives a write answer its `counters` (the HTTP API of
    /// `graphersal-serve`). A storage derives them from what it keeps for the rollback anyway
    /// (`TraversalGraph` and `LayeredGraph` walk their undo log once), so a write pays nothing
    /// for them.
    ///
    /// Optional: `Ok(None)` says the storage does not count; the answer then carries no
    /// counters. Called without an open unit `mark`, an implementation answers
    /// `Some(MutationCounts::NONE)`.
    ///
    /// Default: `Ok(None)`. `Err`: the storage cannot tell now (a backend error).
    fn unit_mutation_counts(&self, mark: UnitMark) -> Result<Option<MutationCounts>, GraphError> {
        let _ = mark;
        Ok(None)
    }

    /// Attaches [`CommitMetadata`] (a principal, free attributes) to the open unit, so that the
    /// [`ChangeSet`] of the outermost commit carries it to the
    /// [commit hooks](crate::graph::CommitHook).
    ///
    /// [`Transactional::transaction_with`](crate::graph::Transactional::transaction_with) calls
    /// it right before it commits its unit, innermost unit first. The rule an implementation
    /// keeps: the metadata given for an outer unit wins over the one given for a unit nested
    /// in it (a principal only when none is set yet, attributes only for keys not set yet), and
    /// only the outermost unit's commit reports it; when the outermost unit closes, the
    /// metadata is reset. [`TraversalGraph`] does exactly this: a call while the outermost unit
    /// is the only one open takes precedence over what nested units left, a call inside a
    /// nested unit only adds what is missing. Without an open unit the call is ignored.
    ///
    /// Default: ignores the metadata (a storage without change capture has nobody to report it
    /// to). `Err`: the storage could not attach it (a backend error); the transaction then
    /// does not commit: it rolls its unit back and fails with the error.
    fn set_unit_metadata(&mut self, metadata: CommitMetadata) -> Result<(), GraphError> {
        let _ = metadata;
        Ok(())
    }

    /// Closes the innermost unit `mark` by undoing everything since it was opened WITHOUT
    /// telling the [commit hooks](crate::graph::CommitHook), and returns what it had changed:
    /// "roll back without hooks, tell me what it changed", the end of a
    /// [dry run](crate::graph::Transactional::dry_run).
    ///
    /// The returned [`ChangeSet`] lists the unit's changes in execution order, exactly as a
    /// commit hook would have received them, with [`ChangeSet::commit_seq`] and
    /// [`ChangeSet::committed_at`] `0` (never committed) and empty metadata; its
    /// [`ChangeSet::node_sequence`] / [`ChangeSet::edge_sequence`] are the auto-id sequences
    /// after the unit, which keep their progress (an id once handed out is never reused). The
    /// data, the schema and the catalog are as before [`Self::begin_unit`];
    /// [`Self::last_commit_seq`] does not move.
    ///
    /// Requires [`StorageCapabilities::change_capture`]: only a storage that captures changes
    /// can describe them. Overriding it without claiming `change_capture` trips a debug
    /// assertion in `Transactional::dry_run`.
    ///
    /// Default: closes the unit with [`Self::rollback_unit`] (which tells the hooks, if any)
    /// and returns [`GraphError::Unsupported`].
    fn discard_unit(&mut self, mark: UnitMark) -> Result<ChangeSet, GraphError> {
        let error = GraphError::Unsupported {
            operation: DRY_RUN_OPERATION,
        };
        self.rollback_unit(mark, &RollbackReason::failed(&error))
            .map_err(|rollback| GraphError::rollback_failed(&error, rollback))?;
        Err(error)
    }

    /// Sets a [`Mark`] named `name` at the current position (right after the last commit) and
    /// has the storage's journal record it, so a recovery can later stop exactly there
    /// (`persist::RecoveryTarget::Mark`, feature `persist`). Marks are journal records: a
    /// storage without a journal cannot set one. Rhai `g.mark(name)` calls it.
    ///
    /// [`TraversalGraph`] fails with [`GraphError::MarkUnavailable`] when no journal is
    /// registered, the name is empty or longer than 255 bytes, or a unit is open (a mark names
    /// a committed state), and with [`GraphError::MarkRejected`] when the journal refuses it (a
    /// name it has already recorded, a failed write).
    ///
    /// Default: [`GraphError::MarkUnavailable`] (no journal).
    fn mark(&mut self, name: &str) -> Result<Mark, GraphError> {
        let _ = name;
        Err(GraphError::mark_unavailable(
            "this storage keeps no journal",
        ))
    }

    /// What this storage guarantees: atomic units, change capture, isolation, durability,
    /// writability. Storage facts, not permissions; the conformance suite runs its
    /// capability-conditional items only for a storage that claims them.
    ///
    /// Default: [`StorageCapabilities::none`]. An implementation must keep its claims
    /// consistent ([`StorageCapabilities::is_consistent`]): `change_capture` requires `atomic`.
    /// `Err`: the storage cannot state them now (a backend it has to ask); the caller fails
    /// with it and never assumes a capability.
    fn capabilities(&self) -> Result<StorageCapabilities, GraphError> {
        Ok(StorageCapabilities::none())
    }

    /// Registers a [commit hook](crate::graph::CommitHook); hooks run in registration order
    /// (see the [`changes`](crate::changes) module for the events and the veto rules).
    /// While at least one hook is registered the storage captures a
    /// [`ChangeSet`] per committed unit. Hooks cannot be removed.
    ///
    /// Only a storage with [`StorageCapabilities::change_capture`] (which requires `atomic`)
    /// supports hooks: a storage that cannot roll back cannot honour a veto. Default: rejects
    /// the hook with [`GraphError::Unsupported`].
    fn register_commit_hook(
        &mut self,
        hook: Box<dyn crate::graph::CommitHook>,
    ) -> Result<(), GraphError> {
        let _ = hook;
        Err(GraphError::Unsupported {
            operation: "commit hooks",
        })
    }

    /// The instance clock this storage times its commits with ([`CommitClock`], microseconds
    /// since the Unix epoch, never going back), so a [`Graph`](crate::graph::Graph) and the
    /// system journal share it: a record about a commit is never earlier than the commit.
    /// A storage that embeds [`CommitHooks`](crate::graph::CommitHooks) returns
    /// `Some(hooks.clock())` and times its commits with
    /// [`CommitHooks::commit_time`](crate::graph::CommitHooks::commit_time); a wrapper forwards.
    ///
    /// Default: `Ok(None)` (the storage times its commits itself; a `Graph` over it keeps a
    /// clock of its own for its other times). `Err`: the storage cannot answer now.
    fn commit_clock(&self) -> Result<Option<CommitClock>, GraphError> {
        Ok(None)
    }

    /// The commit sequence number of the last committed unit that changed something (`0`: none
    /// yet). A storage that does not count commits (no `atomic` capability) stays at `0`.
    ///
    /// Together with a full export taken under the same read access (for example GraphML
    /// through a read lock of [`Graph`](crate::graph::Graph)) it is a snapshot with position: a
    /// server checkpoints the export and may truncate its write-ahead log up to this number.
    /// Default: `Ok(0)`. `Err`: the storage cannot read its position now (a backend error).
    fn last_commit_seq(&self) -> Result<u64, GraphError> {
        Ok(0)
    }

    /// Which storage this is, for telling which [`Graph`](crate::graph::Graph) holds it: a
    /// failed [`Self::rollback_unit`] or [`Self::discard_unit`] the engine runs poisons exactly
    /// the graph whose storage has this identity (or lies inside its memory), never another one,
    /// and nothing when no graph holds the storage; a held unit's pinned clock
    /// ([`Self::unit_started_at`] of [`TraversalGraph`] before the unit's first write) is found
    /// the same way. Read once per write view or unit and when a rollback fails, never per
    /// element.
    ///
    /// Default: [`StorageIdentity::of`]`(self)`, which is right for every storage that owns its
    /// state. A wrapper that forwards to a storage it borrows or owns elsewhere (as the shipped
    /// `&G`, `&mut G`, `Box<G>` and `Arc<TraversalGraph>` impls do) returns the identity of that
    /// storage, so a temporary wrapper over a graph's storage is attributed to that graph. Never
    /// return any other identity: one inside another graph's storage would poison that graph.
    fn storage_identity(&self) -> StorageIdentity {
        StorageIdentity::of(self)
    }

    /// The start of the outermost open unit, in nanoseconds since the Unix epoch (UTC, the unit
    /// of [`DateTime::from_nanos`](crate::temporal::DateTime::from_nanos)): the time
    /// `defaultFunction` `now`/`today` store for the elements a query creates in it
    /// ([`CreateContext::for_storage`]) and the GQL clocks read, one value for the whole unit
    /// (PostgreSQL `now()`). `None` outside a unit. A value outside the years -9999 to 9999
    /// reads as the epoch.
    ///
    /// [`TraversalGraph`] takes it once when the outermost unit opens from the system clock
    /// (with the digits the platform gives: see the book page "Dates and Times", "Clock
    /// precision"), never earlier than the previous unit's start or the last commit time (so
    /// later units never get an earlier time). Default: `Ok(None)` (the caller then reads the
    /// system clock). `Err` when the backend cannot answer; the element write that asked fails.
    fn unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        Ok(None)
    }

    /// Raises the vertex and edge auto-id sequences to at least `node_sequence` and
    /// `edge_sequence` (`max`, never lowered), so an auto id handed out later is above both:
    /// an id the source of a [`ChangeSet`] handed out (also to an element it dropped or rolled
    /// back since) is never handed out again here. Sequences are not part of the undo log: a
    /// raise inside a unit stays when the unit rolls back (ids are never reused, gaps are fine).
    ///
    /// [`Self::apply_change_set`] calls it inside its unit with the change set's own
    /// [`ChangeSet::node_sequence`] and [`ChangeSet::edge_sequence`], as
    /// [`TraversalGraph::replay`] does for an unpublished graph. Default: nothing (a storage
    /// without numeric auto-id sequences).
    fn raise_id_sequences(
        &mut self,
        node_sequence: u64,
        edge_sequence: u64,
    ) -> Result<(), GraphError> {
        let _ = (node_sequence, edge_sequence);
        Ok(())
    }

    /// Applies a [`ChangeSet`] (a journal, a replica's feed, a migration) as ONE live unit:
    /// every mutation in order, through the storage's own mutating methods, ids preserved (an
    /// explicit numeric id raises the auto-id sequence), the schema enforced. Only the
    /// after-values are used.
    ///
    /// On an atomic storage it is all-or-nothing, and its commit is an ordinary commit: it gets
    /// its own commit sequence number, is captured and runs the commit hooks (which may veto
    /// it). A missing element is [`GraphError::VertexNotFound`] / [`GraphError::EdgeNotFound`].
    /// On a non-atomic storage a failure keeps the mutations applied before it.
    ///
    /// Afterwards the auto-id sequences are at least the change set's own
    /// ([`ChangeSet::node_sequence`], [`ChangeSet::edge_sequence`]; [`Self::raise_id_sequences`]
    /// inside the unit), exactly as [`TraversalGraph::replay`] raises them: an id the source
    /// handed out to an element whose add and drop were compacted away, or in a unit it rolled
    /// back, is never handed out again by a later auto id here. A change set that changes
    /// nothing here but raises a sequence is still committed (a sequence-only commit: a
    /// [`ChangeSet`] without mutations reaches the hooks and a journal, so the raise survives a
    /// reopen).
    ///
    /// Under the process memory ceiling (`memory.limit`, [`crate::exec::memory_limit`], on by
    /// default) the apply checks it every 4096 mutations and at its end; a change set that
    /// grows the memory in use over it is rolled back and fails with
    /// [`GraphError::ResourceLimitExceeded`] (operation `"change set apply"`). Without a
    /// ceiling (`none`) nothing is checked.
    ///
    /// To rebuild a graph nobody sees yet (recovery from a snapshot plus the write-ahead log),
    /// use [`TraversalGraph::replay`] instead: it runs outside units and fires no hooks.
    fn apply_change_set(&mut self, changes: &ChangeSet) -> Result<(), GraphError> {
        apply_change_set_with(self, changes, &mut crate::graph::replay::clone_map)
    }
}

/// The body of [`GraphStorage::apply_change_set`]: one unit applying every mutation, added
/// elements inserted with `copy`'s map (see `graph::replay::apply_mutations`).
pub(crate) fn apply_change_set_with<S: GraphStorage + ?Sized>(
    storage: &mut S,
    changes: &ChangeSet,
    copy: &mut impl FnMut(&mut S, &PropertyMap) -> PropertyMap,
) -> Result<(), GraphError> {
    let mut budget =
        crate::traversal::memory_budget::UnitBudget::start(&*storage, CHANGE_SET_OPERATION)?;
    let mark = storage.begin_unit()?;
    let applied = close_on_unwind(
        storage,
        |this| {
            crate::graph::replay::apply_mutations(this, changes, &mut budget, copy)?;
            crate::traversal::memory_budget::check(&budget, &*this)?;
            this.raise_id_sequences(changes.node_sequence(), changes.edge_sequence())
        },
        |this| rollback_unwound(this, mark),
    );
    match applied {
        Ok(()) => storage.commit_unit(mark),
        Err(err) => Err(rollback_failed_unit(storage, mark, err)),
    }
}

/// The operation [`GraphError::Unsupported`] names for [`GraphStorage::discard_unit`] on a storage
/// without change capture.
pub(crate) const DRY_RUN_OPERATION: &str = "dry runs (discarding a unit with its changes)";

/// The operation [`GraphError::Unsupported`] names for [`GraphStorage::mark`] on the read-only
/// `&G` view.
const READ_ONLY_MARK: &str = "marks on a read-only view";

/// The operation [`GraphError::ResourceLimitExceeded`] names for
/// [`GraphStorage::apply_change_set`].
pub(crate) const CHANGE_SET_OPERATION: &str = "change set apply";

/// The [`RollbackReason`] message of a unit that a panic unwound through ([`close_on_unwind`]).
pub(crate) const UNWOUND: &str =
    "a panic unwound through the unit (an engine bug); its changes were rolled back";

/// Which storage a value is, for telling which [`Graph`](crate::graph::Graph) holds it
/// ([`GraphStorage::storage_identity`]): opaque, compared only for equality (the address it
/// stands for is not public). Two live storages never have the same identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct StorageIdentity(usize);

impl StorageIdentity {
    /// The identity of `storage` (its address): what [`GraphStorage::storage_identity`] returns
    /// by default, and what a forwarding wrapper returns for the storage it forwards to.
    pub fn of<T: ?Sized>(storage: &T) -> Self {
        Self((storage as *const T).cast::<()>() as usize)
    }

    /// The address it stands for, for the engine's containment check (`graph::shared`).
    pub(crate) fn address(self) -> usize {
        self.0
    }
}

impl std::fmt::Debug for StorageIdentity {
    /// Opaque: the address is not shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StorageIdentity(..)")
    }
}

/// Rolls back the unit `mark` that `cause` made fail and returns the error to report: `cause`
/// itself, or, when the rollback fails too, [`GraphError::RollbackFailed`] naming both (the
/// unit counts as closed either way, see [`GraphStorage::rollback_unit`]) and the failure is
/// noted for the [`Graph`](crate::graph::Graph) that holds `storage`, which is poisoned
/// (`graph::shared::note_failed_rollback`; nothing for a bare storage).
pub(crate) fn rollback_failed_unit<S, E>(storage: &mut S, mark: UnitMark, cause: E) -> E
where
    S: GraphStorage + ?Sized,
    E: std::fmt::Display + From<GraphError>,
{
    match storage.rollback_unit(mark, &RollbackReason::failed(&cause)) {
        Ok(()) => cause,
        Err(rollback) => {
            let failed = GraphError::rollback_failed(&cause, rollback);
            crate::graph::shared::note_failed_rollback(storage.storage_identity(), &failed);
            E::from(failed)
        }
    }
}

/// Rolls back the unit `mark` a panic unwinds through ([`close_on_unwind`]'s `on_unwind`): a
/// failing rollback cannot be reported there, so it is logged, noted for the
/// [`Graph`](crate::graph::Graph) that holds `storage` (poisoned when its view drops during the
/// unwinding), and the panic resumes.
pub(crate) fn rollback_unwound<S: GraphStorage + ?Sized>(storage: &mut S, mark: UnitMark) {
    if let Err(err) = storage.rollback_unit(mark, &RollbackReason::failed(&UNWOUND)) {
        tracing::error!("rolling back a unit a panic unwound through failed: {err}");
        crate::graph::shared::note_failed_rollback(
            storage.storage_identity(),
            &GraphError::rollback_failed(&UNWOUND, err),
        );
    }
}

/// Runs `body` on `target`; when it unwinds, `on_unwind` closes the open unit (rolls it back)
/// before the panic continues to the caller.
///
/// A panic in the engine is a bug (CLAUDE.md rule 1: user input maps to errors), so this is
/// defence in depth: a host that catches the panic must not keep serving a half-applied unit,
/// and every unit (a traversal run, a terminal, an explicit transaction or dry run, a
/// whole-script unit, a change-set apply, an import, a schema change) closes this way. The
/// success path costs only the landing pad of `catch_unwind`: no allocation, no clock, no
/// atomic operation. Inner units close first, because the unwinding passes them first.
#[inline]
pub(crate) fn close_on_unwind<X: ?Sized, T>(
    target: &mut X,
    body: impl FnOnce(&mut X) -> T,
    on_unwind: impl FnOnce(&mut X),
) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&mut *target))) {
        Ok(value) => value,
        Err(payload) => {
            on_unwind(target);
            std::panic::resume_unwind(payload)
        }
    }
}

/// What a unit changed: the data (vertices, edges, labels, properties), the schema and/or the
/// catalog of definitions ([`GraphStorage::unit_changes`], [`Execution::changes`](crate::Execution::changes)). A
/// schema change is a database change like any other (it advances the commit sequence number
/// and makes a run `mutated`); this tells a front end which views to refresh.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct UnitChanges {
    /// Vertices, edges, labels or properties changed.
    pub data: bool,
    /// The stored schema changed.
    pub schema: bool,
    /// The catalog of definitions (saved queries, ...) changed.
    pub definitions: bool,
}

impl UnitChanges {
    /// Nothing changed.
    pub const NONE: UnitChanges = UnitChanges {
        data: false,
        schema: false,
        definitions: false,
    };

    /// The changes `data` and `schema` (the catalog unchanged; see
    /// [`Self::with_definitions`]).
    pub const fn new(data: bool, schema: bool) -> Self {
        UnitChanges {
            data,
            schema,
            definitions: false,
        }
    }

    /// The same changes with `definitions` set to `changed`.
    pub const fn with_definitions(mut self, changed: bool) -> Self {
        self.definitions = changed;
        self
    }

    /// Whether anything changed.
    pub const fn any(&self) -> bool {
        self.data || self.schema || self.definitions
    }

    /// Both changes together.
    pub const fn union(self, other: UnitChanges) -> UnitChanges {
        UnitChanges {
            data: self.data || other.data,
            schema: self.schema || other.schema,
            definitions: self.definitions || other.definitions,
        }
    }
}

/// How many data mutations an open unit holds that are still in effect
/// ([`GraphStorage::unit_mutation_counts`]): what a write answer of the HTTP API reports as its
/// `counters`.
///
/// The counts are counts of operations, not net deltas: a vertex created and dropped in the
/// same unit counts once in `vertices_created` and once in `vertices_deleted`. A vertex drop
/// counts its cascaded edges in `edges_deleted`. `properties_set` counts every write or removal
/// of a top-level property after the element was created (properties given at creation are part
/// of the creation and not counted; a write of a JSON path counts as a write of its top-level
/// property). A nested unit that was rolled back (a savepoint) counts nothing. Schema and
/// catalog changes are not data mutations.
///
/// A storage outside the crate builds one with [`MutationCounts::default`] and sets the fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct MutationCounts {
    /// Vertices created.
    pub vertices_created: u64,
    /// Vertices dropped.
    pub vertices_deleted: u64,
    /// Edges created.
    pub edges_created: u64,
    /// Edges dropped, those a vertex drop cascaded included.
    pub edges_deleted: u64,
    /// Top-level property writes and removals of existing elements.
    pub properties_set: u64,
    /// Label changes: a vertex's label set or an edge's label replaced.
    pub labels_changed: u64,
}

impl MutationCounts {
    /// No mutation.
    pub const NONE: MutationCounts = MutationCounts {
        vertices_created: 0,
        vertices_deleted: 0,
        edges_created: 0,
        edges_deleted: 0,
        properties_set: 0,
        labels_changed: 0,
    };

    /// Whether any count is above zero.
    pub const fn any(&self) -> bool {
        self.vertices_created != 0
            || self.vertices_deleted != 0
            || self.edges_created != 0
            || self.edges_deleted != 0
            || self.properties_set != 0
            || self.labels_changed != 0
    }
}

/// The mark of an open unit of atomicity, returned by [`GraphStorage::begin_unit`] and handed
/// back to [`GraphStorage::commit_unit`] / [`GraphStorage::rollback_unit`].
///
/// Opaque to the caller: what the raw value means is up to the storage that returned it
/// ([`TraversalGraph`] stores the position in its undo log). A storage implementing units builds
/// its marks with [`UnitMark::new`] and reads them back with [`UnitMark::raw`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnitMark(u64);

impl UnitMark {
    /// A mark with a storage-defined raw value.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// The storage-defined raw value of this mark.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl TraversalGraph {
    /// The unique check of an in-place path write (schema off) of `value` at `path` (top-level
    /// key `name`) of vertex `node`: the resulting top-level value is computed only when a
    /// unique index exists.
    fn unique_check_vertex_path(
        &self,
        node: VertexHandle,
        path: &crate::value::JsonPath,
        name: &str,
        value: &ElementProperty,
    ) -> Result<(), GraphError> {
        if !self.property_indexes.has_unique() {
            return Ok(());
        }
        let Some(vertex) = self.vertex_weight(node) else {
            return Ok(());
        };
        let (key, resulting) = write_path(vertex.2.get(name), path, value.clone())?;
        match self.property_indexes.unique_conflict(
            crate::graph::schema::ElementKind::Vertex,
            Some(node.index().slot()),
            self.labels.set(vertex.1).iter().map(CompactString::as_str),
            None,
            Some((&key, &resulting)),
        ) {
            Some(conflict) => Err(self.unique_violation(conflict)),
            None => Ok(()),
        }
    }

    /// The edge counterpart of [`Self::unique_check_vertex_path`].
    fn unique_check_edge_path(
        &self,
        edge: EdgeHandle,
        path: &crate::value::JsonPath,
        name: &str,
        value: &ElementProperty,
    ) -> Result<(), GraphError> {
        if !self.property_indexes.has_unique() {
            return Ok(());
        }
        let Some(edge_ref) = self.edge_weight(edge) else {
            return Ok(());
        };
        let existing = edge_ref.2.as_ref().and_then(|map| map.get(name));
        let (key, resulting) = write_path(existing, path, value.clone())?;
        match self.property_indexes.unique_conflict(
            crate::graph::schema::ElementKind::Edge,
            Some(edge.index().slot()),
            self.labels.name_str(edge_ref.1),
            None,
            Some((&key, &resulting)),
        ) {
            Some(conflict) => Err(self.unique_violation(conflict)),
            None => Ok(()),
        }
    }

    /// [`GraphStorage::set_vertex_property`] in a graph with coding rules (out of line: a
    /// graph without them never takes it).
    #[inline(never)]
    fn set_vertex_property_ruled(
        &mut self,
        node: VertexHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        let value = normalize_property_value(&key, value)?;
        self.check_derived_vertex(node, &key)?;
        let Some(index) = self.resolve_vertex(node) else {
            return Err(GraphError::vertex_removed());
        };
        match self.graph.node_weight_mut(index) {
            Some(node_ref) => {
                let value = {
                    let schema = self.schema.read();
                    // All labels, in label order: coercion follows the first label that declares
                    // the key, validation checks every label that declares it.
                    crate::graph::schema::SchemaValidator::validate_element_property(
                        &schema,
                        "vertex",
                        self.labels.set(node_ref.1),
                        &key,
                        value,
                    )?
                };
                let mut value = value;
                self.compression.prepare_vertex_value(
                    self.labels.set(node_ref.1),
                    &key,
                    &mut value,
                );
                if self.property_indexes.has_unique()
                    && let Some(conflict) = self.property_indexes.unique_conflict(
                        crate::graph::schema::ElementKind::Vertex,
                        Some(node.index().slot()),
                        self.labels
                            .set(node_ref.1)
                            .iter()
                            .map(CompactString::as_str),
                        None,
                        Some((&key, &value)),
                    )
                {
                    return Err(self.unique_violation(conflict));
                }
                let undo_key = self.undo.is_recording().then(|| key.clone());
                // The property indexes on `key`: the old entry out, the new one in.
                let index_key = (!self.property_indexes.is_empty()).then(|| key.clone());
                if index_key.is_some() {
                    self.property_indexes.vertex_entries(
                        false,
                        node,
                        self.labels.set(node_ref.1),
                        &node_ref.2,
                        Some(&key),
                    );
                }
                // A coded row takes an existing key in place (a code for a coded key); any
                // other write goes through the shape table and the row is coded again.
                let (position, old, grown) =
                    if node_ref.2.is_coded() || self.compression.has_coded() {
                        let label_set = node_ref.1;
                        let labels = &self.labels;
                        store_value(
                            &mut self.shapes,
                            &self.compression,
                            crate::graph::schema::ElementKind::Vertex,
                            || {
                                labels
                                    .set(label_set)
                                    .iter()
                                    .map(CompactString::as_str)
                                    .collect()
                            },
                            &mut node_ref.2,
                            key,
                            value,
                        )
                    } else {
                        // No coding rule anywhere: the plain write of `main`.
                        let (position, old) =
                            self.shapes.insert_full_plain(&mut node_ref.2, key, value);
                        (
                            position,
                            old.map(crate::graph::undo::OldValue::Plain),
                            false,
                        )
                    };
                if let Some(index_key) = &index_key {
                    self.property_indexes.vertex_entries(
                        true,
                        node,
                        self.labels.set(node_ref.1),
                        &node_ref.2,
                        Some(index_key),
                    );
                }
                if let Some(key) = undo_key {
                    self.undo.record(UndoEntry::VertexProperty {
                        id: node_ref.0.clone(),
                        key,
                        old: old.map(|value| (position, value)),
                    });
                }
                if grown {
                    self.compression_after_write();
                }
                Ok(())
            }
            None => Err(GraphError::vertex_removed()),
        }
    }

    /// [`GraphStorage::set_edge_property`] in a graph with coding rules (out of line).
    #[inline(never)]
    fn set_edge_property_ruled(
        &mut self,
        edge: EdgeHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        let value = normalize_property_value(&key, value)?;
        self.check_derived_edge(edge, &key)?;
        let Some(index) = self.resolve_edge(edge) else {
            return Err(GraphError::edge_removed());
        };
        match self.graph.edge_weight_mut(index) {
            Some(edge_ref) => {
                let value = {
                    let schema = self.schema.read();
                    crate::graph::schema::SchemaValidator::validate_element_property(
                        &schema,
                        "edge",
                        self.labels.name_slice(edge_ref.1),
                        &key,
                        value,
                    )?
                };
                let mut value = value;
                self.compression.prepare_edge_value(
                    self.labels.name_str(edge_ref.1),
                    &key,
                    &mut value,
                );
                if self.property_indexes.has_unique()
                    && let Some(conflict) = self.property_indexes.unique_conflict(
                        crate::graph::schema::ElementKind::Edge,
                        Some(edge.index().slot()),
                        self.labels.name_str(edge_ref.1),
                        None,
                        Some((&key, &value)),
                    )
                {
                    return Err(self.unique_violation(conflict));
                }
                let undo_key = self.undo.is_recording().then(|| key.clone());
                let map_was_none = edge_ref.2.is_none();
                // The property indexes on `key`: the old entry out, the new one in.
                let index_key = (!self.property_indexes.is_empty()).then(|| key.clone());
                if index_key.is_some() {
                    self.property_indexes.edge_entries(
                        false,
                        edge,
                        self.labels.name_str(edge_ref.1),
                        edge_ref.2.as_ref(),
                        Some(&key),
                    );
                }
                let map = edge_ref.2.get_or_insert_with(PropertyMap::default);
                let (position, old, grown) = if map.is_coded() || self.compression.has_coded() {
                    let label = edge_ref.1;
                    let labels = &self.labels;
                    store_value(
                        &mut self.shapes,
                        &self.compression,
                        crate::graph::schema::ElementKind::Edge,
                        || labels.name_str(label).into_iter().collect(),
                        map,
                        key,
                        value,
                    )
                } else {
                    let (position, old) = self.shapes.insert_full_plain(map, key, value);
                    (
                        position,
                        old.map(crate::graph::undo::OldValue::Plain),
                        false,
                    )
                };
                if let Some(index_key) = &index_key {
                    self.property_indexes.edge_entries(
                        true,
                        edge,
                        self.labels.name_str(edge_ref.1),
                        edge_ref.2.as_ref(),
                        Some(index_key),
                    );
                }
                if let Some(key) = undo_key {
                    self.undo.record(UndoEntry::EdgeProperty {
                        id: edge_ref.0.clone(),
                        key,
                        old: old.map(|value| (position, value)),
                        map_was_none,
                    });
                }
                if grown {
                    self.compression_after_write();
                }
                Ok(())
            }
            None => Err(GraphError::edge_removed()),
        }
    }
}

/// The in-graph write of the top-level `key` of a stored map: `(position, old value, whether a
/// value dictionary may have grown)`. A plain map takes the shape table's write (and is coded
/// when the rules code values); a coded row the in-place code or own value
/// ([`store_coded_value`]).
#[inline]
fn store_value<'l>(
    shapes: &mut crate::graph::shape::ShapeTable,
    rules: &crate::graph::compression::CompressionRules,
    element: crate::graph::schema::ElementKind,
    labels: impl FnOnce() -> Vec<&'l str>,
    map: &mut PropertyMap,
    key: CompactString,
    value: ElementProperty,
) -> (usize, Option<crate::graph::undo::OldValue>, bool) {
    if map.is_coded() {
        return store_coded_value(shapes, rules, element, labels, map, key, value);
    }
    let (position, old) = shapes.insert_full_plain(map, key, value);
    let mut grown = false;
    if rules.has_coded() {
        rules.code_row(element, &labels(), map);
        grown = true;
    }
    (
        position,
        old.map(crate::graph::undo::OldValue::Plain),
        grown,
    )
}

/// [`store_value`] of a coded row (out of line: a graph without dedup rules never takes it).
#[cold]
#[inline(never)]
fn store_coded_value<'l>(
    shapes: &mut crate::graph::shape::ShapeTable,
    rules: &crate::graph::compression::CompressionRules,
    element: crate::graph::schema::ElementKind,
    labels: impl FnOnce() -> Vec<&'l str>,
    map: &mut PropertyMap,
    key: CompactString,
    mut value: ElementProperty,
) -> (usize, Option<crate::graph::undo::OldValue>, bool) {
    shapes.shape_value(&mut value);
    match map.coded_replace(&key, value) {
        Ok((position, replaced, added)) => (
            position,
            Some(crate::graph::undo::OldValue::from(replaced)),
            added,
        ),
        Err(value) => {
            let (position, old) = shapes.insert_full(map, key, value);
            rules.code_row(element, &labels(), map);
            (position, old.map(crate::graph::undo::OldValue::Plain), true)
        }
    }
}

/// A jpath write in place on a stored map: a coded row gets the new top-level value through
/// [`PropertyMap::coded_replace`] (a copy of the coded value written at the path; the row stays
/// coded), any other map through [`write_path_in`] and a re-adoption.
fn write_path_stored(
    shapes: &mut crate::graph::shape::ShapeTable,
    map: &mut PropertyMap,
    path: &crate::value::JsonPath,
    value: ElementProperty,
) -> Result<(), GraphError> {
    // A write into an object member may add a key to a nested map (which turns it `Indexed`) or
    // create one, and a written object or array is a new nested value: the property's nested
    // maps are shaped again then (an array element overwritten with a scalar needs nothing).
    let reshape = matches!(
        value,
        ElementProperty::Object(_) | ElementProperty::Array(_)
    ) || path
        .segments()
        .iter()
        .skip(1)
        .any(|segment| matches!(segment, crate::value::JsonPathSegment::Key(_)));
    if map.coded().is_some() {
        let name = path_property_name(path)?;
        let (key, mut resulting) =
            crate::graph::write_checks::write_path(map.get(name.as_str()), path, value)?;
        if reshape {
            shapes.shape_value(&mut resulting);
        }
        if let Err(resulting) = map.coded_replace(&key, resulting) {
            shapes.insert_full(map, key, resulting);
        }
        return Ok(());
    }
    let written = write_path_in(map, path, value);
    shapes.adopt(map);
    if reshape
        && let Ok(name) = path_property_name(path)
        && let Some(value) = map.get_mut(name.as_str())
    {
        shapes.shape_value(value);
    }
    written
}

/// One scan page of a label's member list ([`GraphStorage::vertex_scan_page`] of a
/// `TraversalGraph`): the cursor is the position in the list, which `skip` reaches without
/// walking (a slice iterator); `Some(next)` only when a member follows the page.
fn member_page<H>(
    members: impl Iterator<Item = H>,
    cursor: usize,
    max: usize,
    out: &mut Vec<H>,
) -> Option<usize> {
    // A page of nothing would never end the scan.
    let max = max.max(1);
    let mut members = members.skip(cursor);
    let before = out.len();
    out.extend(members.by_ref().take(max));
    let taken = out.len() - before;
    (taken == max && members.next().is_some()).then(|| cursor.saturating_add(taken))
}

/// One scan page of the live slots `(slot, handle)` from the cursor's slot on: `Some(slot)` of
/// the first live element after the page, `None` when the page reached the end.
fn slot_page<H>(
    slots: impl Iterator<Item = (usize, H)>,
    max: usize,
    out: &mut Vec<H>,
) -> Option<usize> {
    let max = max.max(1);
    for (taken, (slot, handle)) in slots.enumerate() {
        if taken == max {
            return Some(slot);
        }
        out.push(handle);
    }
    None
}

impl GraphStorage for TraversalGraph {
    type VertexId = VertexHandle;
    type EdgeId = EdgeHandle;

    #[inline]
    fn vertex_count(&self) -> Result<usize, GraphError> {
        Ok(self.graph.node_count())
    }

    #[inline]
    fn edge_count(&self) -> Result<usize, GraphError> {
        Ok(self.graph.edge_count())
    }

    #[inline]
    fn vertices(&self) -> Result<impl Iterator<Item = VertexHandle> + '_, GraphError> {
        Ok(self
            .graph
            .node_references()
            .map(|(index, vertex)| VertexHandle::new(index, vertex.3)))
    }

    #[inline]
    fn edges(&self) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        Ok(self
            .graph
            .edge_references()
            .map(|edge| EdgeHandle::new(edge.id(), edge.weight().3.own)))
    }

    #[inline]
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<VertexHandle>, GraphError> {
        Ok(self.index.get_node(&self.graph, id))
    }

    #[inline]
    fn get_edge_by_id(&self, id: &str) -> Result<Option<EdgeHandle>, GraphError> {
        Ok(self.index.get_edge(&self.graph, id))
    }

    #[inline]
    fn out_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        // A stale handle iterates the edges of no slot (`NodeIndex::end()` is never occupied).
        let index = self.resolve_vertex(node).unwrap_or_else(NodeIndex::end);
        Ok(self
            .graph
            .edges_directed(index, Direction::Outgoing)
            .map(|e| EdgeHandle::new(e.id(), e.weight().3.own)))
    }

    #[inline]
    fn in_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        let index = self.resolve_vertex(node).unwrap_or_else(NodeIndex::end);
        Ok(self
            .graph
            .edges_directed(index, Direction::Incoming)
            .map(|e| EdgeHandle::new(e.id(), e.weight().3.own)))
    }

    #[inline]
    fn vertex_id(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        Ok(self.vertex_weight(node).map(|v| v.0.as_str()))
    }

    #[inline]
    fn edge_id(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        Ok(self.edge_weight(edge).map(|e| e.0.as_str()))
    }

    #[inline]
    fn vertex_label(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        Ok(self
            .vertex_weight(node)
            .and_then(|v| self.labels.set(v.1).first())
            .map(|l| l.as_str()))
    }

    #[inline]
    fn edge_label(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        Ok(self
            .edge_weight(edge)
            .and_then(|e| self.labels.name_str(e.1)))
    }

    #[inline]
    fn vertex_labels(&self, node: VertexHandle) -> Result<&[CompactString], GraphError> {
        Ok(self
            .vertex_weight(node)
            .map(|v| self.labels.set(v.1))
            .unwrap_or(&[]))
    }

    #[inline]
    fn vertex_properties(&self, node: VertexHandle) -> Result<Option<&PropertyMap>, GraphError> {
        Ok(self.vertex_weight(node).map(|v| &v.2))
    }

    #[inline]
    fn edge_properties(&self, edge: EdgeHandle) -> Result<Option<&PropertyMap>, GraphError> {
        Ok(self.edge_weight(edge).and_then(|e| e.2.as_ref()))
    }

    #[inline]
    fn edge_endpoints(
        &self,
        edge: EdgeHandle,
    ) -> Result<Option<(VertexHandle, VertexHandle)>, GraphError> {
        // The endpoint generations were recorded when the edge was created: no vertex load.
        let Some(weight) = self.edge_weight(edge) else {
            return Ok(None);
        };
        let generations = weight.3;
        Ok(self
            .graph
            .edge_endpoints(edge.index())
            .map(|(source, target)| {
                (
                    VertexHandle::new(source, generations.source),
                    VertexHandle::new(target, generations.target),
                )
            }))
    }

    #[inline]
    fn contains_vertex(&self, node: VertexHandle) -> Result<bool, GraphError> {
        Ok(self.resolve_vertex(node).is_some())
    }

    #[inline]
    fn contains_edge(&self, edge: EdgeHandle) -> Result<bool, GraphError> {
        Ok(self.resolve_edge(edge).is_some())
    }

    #[inline]
    fn vertices_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = VertexHandle> + 'a>, GraphError> {
        Ok(match self.index.get_nodes_by_label(label) {
            Some(nodes) => Box::new(nodes),
            None => Box::new(std::iter::empty()),
        })
    }

    #[inline]
    fn edges_by_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<Box<dyn Iterator<Item = EdgeHandle> + 'a>, GraphError> {
        Ok(match self.index.get_edges_by_label(label) {
            Some(edges) => Box::new(edges),
            None => Box::new(std::iter::empty()),
        })
    }

    /// A label's page is a run of its member list (the cursor its position), the full scan's
    /// a run of vertex slots (the cursor a slot): both skip to the cursor at no cost.
    fn vertex_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<VertexHandle>,
    ) -> Result<Option<usize>, GraphError> {
        Ok(match label {
            Some(label) => match self.index.get_nodes_by_label(label) {
                Some(members) => member_page(members, cursor, max, out),
                None => None,
            },
            None => slot_page(
                self.graph
                    .node_slots_from(cursor)
                    .map(|(slot, index, vertex)| (slot, VertexHandle::new(index, vertex.3))),
                max,
                out,
            ),
        })
    }

    /// See [`Self::vertex_scan_page`].
    fn edge_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<EdgeHandle>,
    ) -> Result<Option<usize>, GraphError> {
        Ok(match label {
            Some(label) => match self.index.get_edges_by_label(label) {
                Some(members) => member_page(members, cursor, max, out),
                None => None,
            },
            None => slot_page(
                self.graph
                    .edge_slots_from(cursor)
                    .map(|(slot, edge)| (slot, EdgeHandle::new(edge.id(), edge.weight().3.own))),
                max,
                out,
            ),
        })
    }

    #[inline]
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        Ok(Some(&self.statistics))
    }

    /// The default's unit, with every added element's map copied `Shaped` into this graph's
    /// shape table (no `IndexMap` clone, adopted with one comparison).
    ///
    /// The vector rules are off for it (the change set carries its vectors, book page "Vector
    /// Rules"): neither refused nor recomputed.
    fn apply_change_set(&mut self, changes: &ChangeSet) -> Result<(), GraphError> {
        let start = self.undo.entries().len();
        self.rules_off += 1;
        let applied = apply_change_set_with(self, changes, &mut TraversalGraph::stored_copy);
        self.rules_off -= 1;
        if applied.is_ok() {
            self.undo.exempt_from(start);
        }
        applied
    }

    #[inline]
    fn insert_vertex(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<VertexHandle, GraphError> {
        let (labels, properties) = self.checked_vertex(labels, properties, None)?;

        let sequence = self.node_sequence;
        let id = match id {
            Some(id_str) => {
                if let Ok(parsed_id) = id_str.parse::<u64>() {
                    self.node_sequence = self.node_sequence.max(parsed_id);
                }
                id_str
            }
            None => self.next_value_node_sequence()?,
        };

        if self.index.contains_node(&self.graph, &id) {
            self.node_sequence = sequence;
            Err(GraphError::VertexIdUniqueConstraint { id: id.to_string() })
        } else {
            if self.undo.is_recording() {
                self.undo.record(UndoEntry::AddedVertex { id: id.clone() });
            }
            Ok(self.insert_vertex_raw(id, labels, properties))
        }
    }

    fn insert_vertex_stub(&mut self, id: CompactString) -> Result<VertexHandle, GraphError> {
        if self.index.contains_node(&self.graph, &id) {
            return Err(GraphError::VertexIdUniqueConstraint { id: id.to_string() });
        }
        if let Ok(parsed_id) = id.parse::<u64>() {
            self.node_sequence = self.node_sequence.max(parsed_id);
        }
        if self.undo.is_recording() {
            self.undo.record(UndoEntry::AddedVertex { id: id.clone() });
        }
        let handle = self.insert_vertex_raw(id, Vec::new(), PropertyMap::default());
        self.stubs.insert(handle.index().slot());
        Ok(handle)
    }

    fn complete_vertex_stub(
        &mut self,
        vertex: VertexHandle,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<(), GraphError> {
        let Some(weight) = self.vertex_weight(vertex) else {
            return Err(GraphError::vertex_removed());
        };
        if !self.stubs.contains(&vertex.index().slot()) {
            return Err(GraphError::Unsupported {
                operation: "completing a vertex that is not a stub",
            });
        }
        let id = weight.0.clone();
        let (labels, properties) =
            self.checked_vertex(labels, properties, Some(vertex.index().slot()))?;
        self.check_stub_connections(vertex, &labels)?;
        if self.undo.is_recording() {
            self.undo.record(UndoEntry::CompletedStub { id });
        }
        self.stubs.remove(&vertex.index().slot());
        self.replace_vertex_state_raw(vertex, labels, properties);
        Ok(())
    }

    fn add_vertex_with(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        mut properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<VertexHandle, GraphError> {
        // Borrows the schema instead of copying it (the trait default reads `get_schema`).
        crate::graph::schema::defaults::fill_defaults(
            &self.schema.read(),
            GraphNodeType::Vertex,
            &labels,
            &mut properties,
            context,
        );
        GraphStorage::insert_vertex(self, id, labels, properties)
    }

    fn add_edge_with(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: VertexHandle,
        to: VertexHandle,
        mut properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<EdgeHandle, GraphError> {
        crate::graph::schema::defaults::fill_defaults(
            &self.schema.read(),
            GraphNodeType::Edge,
            label.as_slice(),
            &mut properties,
            context,
        );
        GraphStorage::insert_edge(self, id, label, from, to, properties)
    }

    #[inline]
    fn add_vertex_label(
        &mut self,
        node: VertexHandle,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        check_label(&label)?;
        match self.vertex_weight(node) {
            Some(vertex) => {
                if self.labels.set(vertex.1).contains(&label) {
                    return Ok(false);
                }
                // Schema: the vertex must be valid under the new label set (a Closed schema
                // rejects an undeclared label; a newly declaring label's required fields must be
                // present and the existing properties must conform). Nothing is mutated on error.
                // Closed: every incident edge must still match a declared connection.
                let mut new_labels = self.labels.set(vertex.1).to_vec();
                new_labels.push(label.clone());
                crate::graph::schema::SchemaValidator::check_vertex(
                    &self.schema.read(),
                    &new_labels,
                    &vertex.2,
                )?;
                self.check_incident_topology(node.index(), &new_labels)?;
                // Unique property indexes of the new label: no other vertex may hold its key.
                if self.property_indexes.has_unique()
                    && let Some(conflict) = self.property_indexes.unique_conflict(
                        crate::graph::schema::ElementKind::Vertex,
                        Some(node.index().slot()),
                        std::iter::once(label.as_str()),
                        Some(&vertex.2),
                        None,
                    )
                {
                    return Err(self.unique_violation(conflict));
                }
                let recording = self.undo.is_recording();
                self.pindex_vertex(node, false, None);
                // Borrows only the `graph` field, so the statistics can be updated alongside.
                if let Some(vertex) = self
                    .graph
                    .node_weight_mut(node.index())
                    .filter(|vertex| vertex.3 == node.generation())
                {
                    let new_set = self.labels.intern_set(&new_labels);
                    let old = self
                        .labels
                        .set(std::mem::replace(&mut vertex.1, new_set))
                        .to_vec();
                    self.statistics.vertex_relabeled(&old, &new_labels);
                    if recording {
                        let id = vertex.0.clone();
                        self.undo.record(UndoEntry::VertexLabels { id, old });
                    }
                }
                self.index.insert_node_label(label, node);
                // The rules of the new label set apply now (D7).
                self.compression_normalize_vertex(node);
                self.pindex_vertex(node, true, None);
                Ok(true)
            }
            None => Err(GraphError::vertex_removed()),
        }
    }

    #[inline]
    fn remove_vertex_label(&mut self, node: VertexHandle, label: &str) -> Result<bool, GraphError> {
        match self.vertex_weight(node) {
            Some(vertex) => {
                if !self
                    .labels
                    .set(vertex.1)
                    .iter()
                    .any(|l| l.as_str() == label)
                {
                    return Ok(false);
                }
                // Schema: Closed rejects removing the last label or leaving properties that no
                // remaining label declares; Open and Closed re-check the remaining labels.
                // Closed: every incident edge must still match a declared connection.
                let new_labels: Vec<CompactString> = self
                    .labels
                    .set(vertex.1)
                    .iter()
                    .filter(|l| l.as_str() != label)
                    .cloned()
                    .collect();
                crate::graph::schema::SchemaValidator::check_vertex(
                    &self.schema.read(),
                    &new_labels,
                    &vertex.2,
                )?;
                self.check_incident_topology(node.index(), &new_labels)?;
                let recording = self.undo.is_recording();
                self.pindex_vertex(node, false, None);
                // Borrows only the `graph` field, so the statistics can be updated alongside.
                if let Some(vertex) = self
                    .graph
                    .node_weight_mut(node.index())
                    .filter(|vertex| vertex.3 == node.generation())
                {
                    let new_set = self.labels.intern_set(&new_labels);
                    let old = self
                        .labels
                        .set(std::mem::replace(&mut vertex.1, new_set))
                        .to_vec();
                    self.statistics.vertex_relabeled(&old, &new_labels);
                    if recording {
                        let id = vertex.0.clone();
                        self.undo.record(UndoEntry::VertexLabels { id, old });
                    }
                }
                self.index.remove_node_label(label, node);
                self.compression_normalize_vertex(node);
                self.pindex_vertex(node, true, None);
                Ok(true)
            }
            None => Err(GraphError::vertex_removed()),
        }
    }

    fn set_edge_label(
        &mut self,
        edge: EdgeHandle,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        let Some(index) = self.resolve_edge(edge) else {
            return Err(GraphError::edge_removed());
        };
        let (Some(weight), Some((from, to))) = (
            self.graph.edge_weight(index),
            self.graph.edge_endpoints(index),
        ) else {
            return Err(GraphError::edge_removed());
        };
        if self.labels.name_str(weight.1) == Some(label.as_str()) {
            return Ok(false);
        }
        // Schema: the edge as stored must be valid under the new label (Closed: declared label
        // and topology; Open/Closed: required keys and declared types). Nothing is mutated on
        // error, nothing is coerced.
        {
            let schema = self.schema.read();
            if schema.mode != crate::graph::schema::SchemaMode::None {
                let empty = PropertyMap::default();
                let (Some(source), Some(target)) =
                    (self.graph.node_weight(from), self.graph.node_weight(to))
                else {
                    return Err(GraphError::vertex_removed());
                };
                crate::graph::schema::SchemaValidator::check_edge(
                    &schema,
                    Some(label.as_str()),
                    self.labels.set(source.1),
                    self.labels.set(target.1),
                    weight.2.as_ref().unwrap_or(&empty),
                )?;
            }
        }
        if self.property_indexes.has_unique()
            && let Some(conflict) = self.property_indexes.unique_conflict(
                crate::graph::schema::ElementKind::Edge,
                Some(edge.index().slot()),
                Some(label.as_str()),
                weight.2.as_ref(),
                None,
            )
        {
            return Err(self.unique_violation(conflict));
        }
        let recording = self.undo.is_recording();
        self.pindex_edge(edge, false, None);
        let Some(weight) = self.graph.edge_weight_mut(index) else {
            return Err(GraphError::edge_removed());
        };
        let new_id = self.labels.intern_name(Some(label.as_str()));
        let old = self
            .labels
            .name(std::mem::replace(&mut weight.1, new_id))
            .cloned();
        self.statistics
            .edge_relabeled(old.as_deref(), Some(label.as_str()));
        if recording {
            let id = weight.0.clone();
            self.undo.record(UndoEntry::EdgeLabel {
                id,
                old: old.clone(),
            });
        }
        if let Some(old) = old {
            self.index.remove_edge_label(&old, edge);
        }
        self.index.insert_edge_label(label, edge);
        // The compression rules of the new label apply now (D7).
        self.compression_normalize_edge(edge);
        self.pindex_edge(edge, true, None);
        Ok(true)
    }

    #[inline]
    fn insert_edge(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: VertexHandle,
        to: VertexHandle,
        properties: PropertyMap,
    ) -> Result<EdgeHandle, GraphError> {
        // Both endpoints must be live vertices: the topology refuses a removed index, and a stale
        // handle must be an error, never a panic, and never reach the vertex that reuses its slot.
        let (Some(source), Some(target)) = (self.vertex_weight(from), self.vertex_weight(to))
        else {
            return Err(GraphError::vertex_removed());
        };
        let mut properties = normalize_properties(properties)?;
        self.check_derived_map(
            crate::graph::schema::ElementKind::Edge,
            label.as_slice(),
            &properties,
        )?;
        // Topology: ANY label of an endpoint can satisfy a declared connection.
        let source_labels: &[CompactString] = self.labels.set(source.1);
        let target_labels: &[CompactString] = self.labels.set(target.1);

        // A stub endpoint has no labels yet: its connections are checked when it is completed.
        let stub_endpoint = !self.stubs.is_empty()
            && (self.stubs.contains(&from.index().slot())
                || self.stubs.contains(&to.index().slot()));

        // Coerce to, and validate against, the active schema.
        {
            let schema = self.schema.read();
            if stub_endpoint {
                crate::graph::schema::SchemaValidator::validate_edge_without_topology(
                    &schema,
                    label.as_deref(),
                    &mut properties,
                )?;
            } else {
                crate::graph::schema::SchemaValidator::validate_edge(
                    &schema,
                    label.as_deref(),
                    source_labels,
                    target_labels,
                    &mut properties,
                )?;
            }
        }
        self.compression_prepare_edge(label.as_deref(), &mut properties);
        if self.property_indexes.has_unique()
            && let Some(conflict) = self.property_indexes.unique_conflict(
                crate::graph::schema::ElementKind::Edge,
                None,
                label.as_deref(),
                Some(&properties),
                None,
            )
        {
            return Err(self.unique_violation(conflict));
        }

        let edge_id = match id {
            Some(edge_id_str) => {
                if self.index.get_edge(&self.graph, &edge_id_str).is_some() {
                    return Err(GraphError::EdgeIdUniqueConstraint {
                        id: edge_id_str.to_string(),
                    });
                }
                if let Ok(parsed_id) = edge_id_str.parse::<u64>() {
                    self.edge_sequence = self.edge_sequence.max(parsed_id);
                }
                edge_id_str
            }
            None => self.next_value_edge_sequence()?,
        };
        if self.undo.is_recording() {
            self.undo.record(UndoEntry::AddedEdge {
                id: edge_id.clone(),
            });
        }
        Ok(self.insert_edge_raw(edge_id, label, Some(properties), from, to))
    }

    #[inline]
    fn set_vertex_property(
        &mut self,
        node: VertexHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        // A graph with coding rules takes the out-of-line copy that keeps coded rows coded;
        // without them this is the plain write.
        if self.compression.has_coded() {
            return self.set_vertex_property_ruled(node, key, value);
        }
        let value = normalize_property_value(&key, value)?;
        self.check_derived_vertex(node, &key)?;
        let Some(index) = self.resolve_vertex(node) else {
            return Err(GraphError::vertex_removed());
        };
        match self.graph.node_weight_mut(index) {
            Some(node_ref) => {
                let value = {
                    let schema = self.schema.read();
                    // All labels, in label order: coercion follows the first label that declares
                    // the key, validation checks every label that declares it.
                    crate::graph::schema::SchemaValidator::validate_element_property(
                        &schema,
                        "vertex",
                        self.labels.set(node_ref.1),
                        &key,
                        value,
                    )?
                };
                let mut value = value;
                self.compression.prepare_vertex_value(
                    self.labels.set(node_ref.1),
                    &key,
                    &mut value,
                );
                if self.property_indexes.has_unique()
                    && let Some(conflict) = self.property_indexes.unique_conflict(
                        crate::graph::schema::ElementKind::Vertex,
                        Some(node.index().slot()),
                        self.labels
                            .set(node_ref.1)
                            .iter()
                            .map(CompactString::as_str),
                        None,
                        Some((&key, &value)),
                    )
                {
                    return Err(self.unique_violation(conflict));
                }
                let undo_key = self.undo.is_recording().then(|| key.clone());
                // The property indexes on `key`: the old entry out, the new one in.
                let index_key = (!self.property_indexes.is_empty()).then(|| key.clone());
                if index_key.is_some() {
                    self.property_indexes.vertex_entries(
                        false,
                        node,
                        self.labels.set(node_ref.1),
                        &node_ref.2,
                        Some(&key),
                    );
                }
                let (position, old) = self.shapes.insert_full(&mut node_ref.2, key, value);
                if let Some(index_key) = &index_key {
                    self.property_indexes.vertex_entries(
                        true,
                        node,
                        self.labels.set(node_ref.1),
                        &node_ref.2,
                        Some(index_key),
                    );
                }
                if let Some(key) = undo_key {
                    self.undo.record(UndoEntry::VertexProperty {
                        id: node_ref.0.clone(),
                        key,
                        old: old
                            .map(|value| (position, crate::graph::undo::OldValue::Plain(value))),
                    });
                }
                Ok(())
            }
            None => Err(GraphError::vertex_removed()),
        }
    }

    #[inline]
    fn set_edge_property(
        &mut self,
        edge: EdgeHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        if self.compression.has_coded() {
            return self.set_edge_property_ruled(edge, key, value);
        }
        let value = normalize_property_value(&key, value)?;
        self.check_derived_edge(edge, &key)?;
        let Some(index) = self.resolve_edge(edge) else {
            return Err(GraphError::edge_removed());
        };
        match self.graph.edge_weight_mut(index) {
            Some(edge_ref) => {
                let value = {
                    let schema = self.schema.read();
                    crate::graph::schema::SchemaValidator::validate_element_property(
                        &schema,
                        "edge",
                        self.labels.name_slice(edge_ref.1),
                        &key,
                        value,
                    )?
                };
                let mut value = value;
                self.compression.prepare_edge_value(
                    self.labels.name_str(edge_ref.1),
                    &key,
                    &mut value,
                );
                if self.property_indexes.has_unique()
                    && let Some(conflict) = self.property_indexes.unique_conflict(
                        crate::graph::schema::ElementKind::Edge,
                        Some(edge.index().slot()),
                        self.labels.name_str(edge_ref.1),
                        None,
                        Some((&key, &value)),
                    )
                {
                    return Err(self.unique_violation(conflict));
                }
                let undo_key = self.undo.is_recording().then(|| key.clone());
                let map_was_none = edge_ref.2.is_none();
                // The property indexes on `key`: the old entry out, the new one in.
                let index_key = (!self.property_indexes.is_empty()).then(|| key.clone());
                if index_key.is_some() {
                    self.property_indexes.edge_entries(
                        false,
                        edge,
                        self.labels.name_str(edge_ref.1),
                        edge_ref.2.as_ref(),
                        Some(&key),
                    );
                }
                let (position, old) = self.shapes.insert_full(
                    edge_ref.2.get_or_insert_with(PropertyMap::default),
                    key,
                    value,
                );
                if let Some(index_key) = &index_key {
                    self.property_indexes.edge_entries(
                        true,
                        edge,
                        self.labels.name_str(edge_ref.1),
                        edge_ref.2.as_ref(),
                        Some(index_key),
                    );
                }
                if let Some(key) = undo_key {
                    self.undo.record(UndoEntry::EdgeProperty {
                        id: edge_ref.0.clone(),
                        key,
                        old: old
                            .map(|value| (position, crate::graph::undo::OldValue::Plain(value))),
                        map_was_none,
                    });
                }
                Ok(())
            }
            None => Err(GraphError::edge_removed()),
        }
    }

    /// In-place path write when the schema is off (nothing to coerce or validate); otherwise the
    /// default copy-and-store route, so the schema layer sees the whole resulting property.
    fn set_vertex_property_path(
        &mut self,
        node: VertexHandle,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        let name = path_property_name(path)?;
        let value = normalize_property_value(name, value)?;
        self.check_derived_vertex(node, name)?;
        if matches!(
            self.schema.read().mode,
            crate::graph::schema::SchemaMode::None
        ) {
            self.unique_check_vertex_path(node, path, name, &value)?;
            self.record_vertex_property(node, name);
            self.pindex_vertex(node, false, Some(name));
            let written = self
                .with_vertex_map(node, |shapes, map| {
                    write_path_stored(shapes, map, path, value)
                })
                .unwrap_or_else(|| Err(GraphError::vertex_removed()));
            self.compression_normalize_vertex_key(node, name);
            self.pindex_vertex(node, true, Some(name));
            return written;
        }
        let (key, resulting) = {
            let Some(vertex) = self.vertex_weight(node) else {
                return Err(GraphError::vertex_removed());
            };
            let schema = self.schema.read();
            // Coerce the leaf at the type the schema declares at that nested location, write it,
            // then validate the complete resulting top-level property (no re-coercion of siblings).
            let value = crate::graph::schema::SchemaValidator::coerce_path_leaf(
                &schema,
                "vertex",
                self.labels.set(vertex.1),
                path,
                value,
            )?;
            let (key, resulting) = write_path(vertex.2.get(name.as_str()), path, value)?;
            crate::graph::schema::SchemaValidator::check_element_property(
                &schema,
                "vertex",
                self.labels.set(vertex.1),
                &key,
                &resulting,
            )?;
            (key, resulting)
        };
        if self.property_indexes.has_unique()
            && let Some(vertex) = self.vertex_weight(node)
            && let Some(conflict) = self.property_indexes.unique_conflict(
                crate::graph::schema::ElementKind::Vertex,
                Some(node.index().slot()),
                self.labels.set(vertex.1).iter().map(CompactString::as_str),
                None,
                Some((&key, &resulting)),
            )
        {
            return Err(self.unique_violation(conflict));
        }
        self.record_vertex_property(node, &key);
        self.pindex_vertex(node, false, Some(&key));
        self.with_vertex_map(node, |shapes, map| {
            shapes.insert_full(map, key.clone(), resulting)
        });
        self.compression_normalize_vertex_key(node, &key);
        self.pindex_vertex(node, true, Some(&key));
        Ok(())
    }

    /// Edge counterpart of [`Self::set_vertex_property_path`].
    fn set_edge_property_path(
        &mut self,
        edge: EdgeHandle,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        let name = path_property_name(path)?;
        let value = normalize_property_value(name, value)?;
        self.check_derived_edge(edge, name)?;
        if matches!(
            self.schema.read().mode,
            crate::graph::schema::SchemaMode::None
        ) {
            self.unique_check_edge_path(edge, path, name, &value)?;
            self.record_edge_property(edge, name);
            self.pindex_edge(edge, false, Some(name));
            let written = self
                .with_edge_map(edge, |shapes, map| {
                    write_path_stored(
                        shapes,
                        map.get_or_insert_with(PropertyMap::default),
                        path,
                        value,
                    )
                })
                .unwrap_or_else(|| Err(GraphError::edge_removed()));
            self.compression_normalize_edge_key(edge, name);
            self.pindex_edge(edge, true, Some(name));
            return written;
        }
        let (key, resulting) = {
            let Some(edge_ref) = self.edge_weight(edge) else {
                return Err(GraphError::edge_removed());
            };
            let schema = self.schema.read();
            let value = crate::graph::schema::SchemaValidator::coerce_path_leaf(
                &schema,
                "edge",
                self.labels.name_slice(edge_ref.1),
                path,
                value,
            )?;
            let existing = edge_ref
                .2
                .as_ref()
                .and_then(|props| props.get(name.as_str()));
            let (key, resulting) = write_path(existing, path, value)?;
            crate::graph::schema::SchemaValidator::check_element_property(
                &schema,
                "edge",
                self.labels.name_slice(edge_ref.1),
                &key,
                &resulting,
            )?;
            (key, resulting)
        };
        if self.property_indexes.has_unique()
            && let Some(edge_ref) = self.edge_weight(edge)
            && let Some(conflict) = self.property_indexes.unique_conflict(
                crate::graph::schema::ElementKind::Edge,
                Some(edge.index().slot()),
                self.labels.name_str(edge_ref.1),
                None,
                Some((&key, &resulting)),
            )
        {
            return Err(self.unique_violation(conflict));
        }
        self.record_edge_property(edge, &key);
        self.pindex_edge(edge, false, Some(&key));
        self.with_edge_map(edge, |shapes, map| {
            shapes.insert_full(
                map.get_or_insert_with(PropertyMap::default),
                key.clone(),
                resulting,
            )
        });
        self.compression_normalize_edge_key(edge, &key);
        self.pindex_edge(edge, true, Some(&key));
        Ok(())
    }

    /// In-place path removal when the schema is off (nothing to validate); otherwise the default
    /// copy-and-store route, so the schema layer sees the whole resulting property.
    fn remove_vertex_property_path(
        &mut self,
        node: VertexHandle,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        if let Some(name) = single_segment_name(path) {
            return self.drop_vertex_property(name, node);
        }
        if let Some(name) = path.segments().first().and_then(|s| match s {
            crate::value::json_path::JsonPathSegment::Key(name) => Some(name),
            _ => None,
        }) {
            self.check_derived_vertex(node, name)?;
        }
        let schema_off = matches!(
            self.schema.read().mode,
            crate::graph::schema::SchemaMode::None
        );
        if schema_off {
            // Recorded only when the path exists: removing a missing path changes nothing.
            if let Some(crate::value::json_path::JsonPathSegment::Key(name)) =
                path.segments().first()
                && self.vertex_weight(node).is_some_and(|vertex| {
                    crate::value::json_path::descend_properties(&vertex.2, path.segments())
                        .is_some()
                })
            {
                self.record_vertex_property(node, name.as_str());
            }
            let top = match path.segments().first() {
                Some(crate::value::json_path::JsonPathSegment::Key(name)) => Some(name.clone()),
                _ => None,
            };
            if let Some(top) = &top {
                self.pindex_vertex(node, false, Some(top));
            }
            let removed = self
                .with_vertex_map(node, |shapes, map| {
                    crate::graph::write_checks::remove_path_in(map, path);
                    shapes.adopt(map);
                })
                .ok_or_else(GraphError::vertex_removed);
            self.compression_recode_vertex(node);
            if let Some(top) = &top {
                self.pindex_vertex(node, true, Some(top));
            }
            return removed;
        }
        let Some(vertex) = self.vertex_weight(node) else {
            return Err(GraphError::vertex_removed());
        };
        let existing = match path.segments().first() {
            Some(crate::value::json_path::JsonPathSegment::Key(name)) => {
                vertex.2.get(name.as_str())
            }
            _ => None,
        };
        match remove_path(existing, path) {
            Some((key, resulting)) => {
                // The schema must still accept the property without that value (required nested
                // keys, `min_items`, ...); nothing is coerced.
                crate::graph::schema::SchemaValidator::check_element_property(
                    &self.schema.read(),
                    "vertex",
                    self.labels.set(vertex.1),
                    &key,
                    &resulting,
                )?;
                self.record_vertex_property(node, &key);
                self.pindex_vertex(node, false, Some(&key));
                self.with_vertex_map(node, |shapes, map| {
                    shapes.insert_full(map, key.clone(), resulting)
                });
                self.compression_recode_vertex(node);
                self.pindex_vertex(node, true, Some(&key));
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Edge counterpart of [`Self::remove_vertex_property_path`].
    fn remove_edge_property_path(
        &mut self,
        edge: EdgeHandle,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        if let Some(name) = single_segment_name(path) {
            return self.drop_edge_property(name, edge);
        }
        if let Some(name) = path.segments().first().and_then(|s| match s {
            crate::value::json_path::JsonPathSegment::Key(name) => Some(name),
            _ => None,
        }) {
            self.check_derived_edge(edge, name)?;
        }
        let schema_off = matches!(
            self.schema.read().mode,
            crate::graph::schema::SchemaMode::None
        );
        if schema_off {
            // Recorded only when the path exists: removing a missing path changes nothing.
            if let Some(crate::value::json_path::JsonPathSegment::Key(name)) =
                path.segments().first()
                && self.edge_weight(edge).is_some_and(|edge_ref| {
                    edge_ref.2.as_ref().is_some_and(|properties| {
                        crate::value::json_path::descend_properties(properties, path.segments())
                            .is_some()
                    })
                })
            {
                self.record_edge_property(edge, name.as_str());
            }
            let top = match path.segments().first() {
                Some(crate::value::json_path::JsonPathSegment::Key(name)) => Some(name.clone()),
                _ => None,
            };
            if let Some(top) = &top {
                self.pindex_edge(edge, false, Some(top));
            }
            let removed = self
                .with_edge_map(edge, |shapes, map| {
                    if let Some(properties) = map.as_mut() {
                        crate::graph::write_checks::remove_path_in(properties, path);
                        shapes.adopt(properties);
                    }
                })
                .ok_or_else(GraphError::edge_removed);
            self.compression_recode_edge(edge);
            if let Some(top) = &top {
                self.pindex_edge(edge, true, Some(top));
            }
            return removed;
        }
        let Some(edge_ref) = self.edge_weight(edge) else {
            return Err(GraphError::edge_removed());
        };
        let existing = match (path.segments().first(), edge_ref.2.as_ref()) {
            (Some(crate::value::json_path::JsonPathSegment::Key(name)), Some(props)) => {
                props.get(name.as_str())
            }
            _ => None,
        };
        match remove_path(existing, path) {
            Some((key, resulting)) => {
                crate::graph::schema::SchemaValidator::check_element_property(
                    &self.schema.read(),
                    "edge",
                    self.labels.name_slice(edge_ref.1),
                    &key,
                    &resulting,
                )?;
                self.record_edge_property(edge, &key);
                self.pindex_edge(edge, false, Some(&key));
                self.with_edge_map(edge, |shapes, map| {
                    shapes.insert_full(
                        map.get_or_insert_with(PropertyMap::default),
                        key.clone(),
                        resulting,
                    )
                });
                self.compression_recode_edge(edge);
                self.pindex_edge(edge, true, Some(&key));
                Ok(())
            }
            None => Ok(()),
        }
    }

    #[inline]
    fn drop_vertex(&mut self, node: VertexHandle) -> Result<(), GraphError> {
        // A stale handle is a no-op (idempotent drop); it never reaches the slot's new occupant.
        let capture = self.undo.is_recording();
        if let Some(entry) = self.remove_vertex_raw(node, capture) {
            self.undo.record(entry);
        }
        Ok(())
    }

    #[inline]
    fn drop_vertex_property(&mut self, prop: &str, node: VertexHandle) -> Result<(), GraphError> {
        self.check_derived_vertex(node, prop)?;
        // Schema: a required (non-nullable) declared property cannot be removed (decision B);
        // an absent one is a no-op. Checked before anything is touched.
        if let Some(vertex) = self.vertex_weight(node)
            && vertex.2.contains_key(prop)
        {
            crate::graph::schema::SchemaValidator::check_removal(
                &self.schema.read(),
                "vertex",
                self.labels.set(vertex.1),
                prop,
            )?;
        }
        let recording = self.undo.is_recording();
        self.pindex_vertex(node, false, Some(prop));
        let entry = match self
            .graph
            .node_weight_mut(node.index())
            .filter(|vertex| vertex.3 == node.generation())
        {
            Some(vertex) => self
                .shapes
                .shift_remove_full(&mut vertex.2, prop)
                .filter(|_| recording)
                .map(|(position, key, value)| UndoEntry::VertexProperty {
                    id: vertex.0.clone(),
                    key,
                    old: Some((position, crate::graph::undo::OldValue::Plain(value))),
                }),
            None => return Err(GraphError::vertex_removed()),
        };
        if let Some(entry) = entry {
            self.undo.record(entry);
        }
        self.compression_recode_vertex(node);
        Ok(())
    }

    #[inline]
    fn drop_edge(&mut self, edge: EdgeHandle) -> Result<(), GraphError> {
        // A stale handle is a no-op (idempotent drop); it never reaches the slot's new occupant.
        let capture = self.undo.is_recording();
        if let Some(image) = self.remove_edge_raw(edge, capture) {
            self.undo.record(UndoEntry::DroppedEdge(Box::new(image)));
        }
        Ok(())
    }

    #[inline]
    fn drop_edge_property(&mut self, prop: &str, edge: EdgeHandle) -> Result<(), GraphError> {
        self.check_derived_edge(edge, prop)?;
        // Schema: see `drop_vertex_property`.
        if let Some(edge_weight) = self.edge_weight(edge)
            && edge_weight.2.as_ref().is_some_and(|p| p.contains_key(prop))
        {
            crate::graph::schema::SchemaValidator::check_removal(
                &self.schema.read(),
                "edge",
                self.labels.name_slice(edge_weight.1),
                prop,
            )?;
        }
        let recording = self.undo.is_recording();
        self.pindex_edge(edge, false, Some(prop));
        let entry = match self
            .graph
            .edge_weight_mut(edge.index())
            .filter(|weight| weight.3.own == edge.generation())
        {
            Some(edge_weight) => edge_weight
                .2
                .as_mut()
                .and_then(|props| self.shapes.shift_remove_full(props, prop))
                .filter(|_| recording)
                .map(|(position, key, value)| UndoEntry::EdgeProperty {
                    id: edge_weight.0.clone(),
                    key,
                    old: Some((position, crate::graph::undo::OldValue::Plain(value))),
                    map_was_none: false,
                }),
            None => return Err(GraphError::edge_removed()),
        };
        if let Some(entry) = entry {
            self.undo.record(entry);
        }
        self.compression_recode_edge(edge);
        Ok(())
    }

    #[inline]
    fn set_schema(&mut self, schema: GraphSchema) -> Result<(), GraphError> {
        self.in_own_unit(|this| this.set_schema_recorded(schema))
    }

    #[inline]
    fn definitions(&self) -> Result<impl Iterator<Item = &Definition> + '_, GraphError> {
        Ok(self.definitions.iter())
    }

    #[inline]
    fn definition(
        &self,
        kind: DefinitionKind,
        name: &str,
    ) -> Result<Option<&Definition>, GraphError> {
        Ok(self.definitions.get(kind, name))
    }

    fn set_definition(&mut self, definition: Definition) -> Result<(), GraphError> {
        self.in_own_unit(|this| this.set_definition_recorded(definition))
    }

    fn set_definitions(&mut self, definitions: Vec<Definition>) -> Result<(), GraphError> {
        self.in_own_unit(|this| this.set_definitions_recorded(definitions))
    }

    fn remove_definition(&mut self, kind: DefinitionKind, name: &str) -> Result<bool, GraphError> {
        self.in_own_unit(|this| Ok(this.remove_definition_recorded(kind, name)))
    }

    fn remove_definitions(
        &mut self,
        definitions: &[(DefinitionKind, &str)],
    ) -> Result<usize, GraphError> {
        self.in_own_unit(|this| Ok(this.remove_definitions_recorded(definitions)))
    }

    fn recompress(&mut self, name: &str) -> Result<bool, GraphError> {
        Ok(self.recompress_rule(name))
    }

    fn compression_stats(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::CompressionStats>, GraphError> {
        Ok(TraversalGraph::compression_stats(self, name))
    }

    fn estimate_compression(
        &self,
        request: &crate::graph::CompressionEstimateRequest,
    ) -> Result<crate::graph::CompressionEstimate, GraphError> {
        Ok(TraversalGraph::estimate_compression(self, request))
    }

    fn property_indexes(&self) -> Result<Vec<crate::graph::PropertyIndexInfo>, GraphError> {
        Ok(self.property_index_infos())
    }

    fn vertices_by_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = VertexHandle> + 'a>>, GraphError> {
        Ok(self.property_index_vertices(label, key, None, range))
    }

    fn vertices_by_transformed_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = VertexHandle> + 'a>>, GraphError> {
        Ok(self.property_index_vertices(label, key, Some(transform), range))
    }

    fn edges_by_transformed_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = EdgeHandle> + 'a>>, GraphError> {
        Ok(self.property_index_edges(label, key, Some(transform), range))
    }

    fn edges_by_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = EdgeHandle> + 'a>>, GraphError> {
        Ok(self.property_index_edges(label, key, None, range))
    }

    fn count_by_property_index(
        &self,
        element: crate::graph::ElementKind,
        label: Option<&str>,
        key: &str,
        transform: Option<&crate::graph::PropertyIndexTransform>,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<u64>, GraphError> {
        Ok(self.property_index_count(element, label, key, transform, range))
    }

    fn unique_index_duplicates(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::UniqueIndexDuplicates>, GraphError> {
        Ok(self.property_index_duplicates(name))
    }

    #[inline]
    fn get_schema(&self) -> Result<Option<GraphSchema>, GraphError> {
        let active = self.schema.read();
        Ok((!active.is_empty()).then(|| active.clone()))
    }

    #[inline]
    fn declared_property_schema(
        &self,
        kind: GraphNodeType,
        labels: &[CompactString],
        key: &str,
    ) -> Result<Option<PropertySchema>, GraphError> {
        Ok(self
            .schema
            .read()
            .declared_property(kind, labels, key)
            .cloned())
    }

    #[inline]
    fn shrink_to_fit(&mut self) -> Result<(), GraphError> {
        TraversalGraph::shrink_to_fit(self);
        Ok(())
    }

    #[inline]
    fn memory_usage(&self) -> Result<Option<crate::graph::MemoryStats>, GraphError> {
        Ok(Some(crate::graph::memory::walk(self)))
    }

    fn memory_structure(&self) -> Result<Option<crate::graph::StructureMemory>, GraphError> {
        Ok(Some(crate::graph::memory::structure(self)))
    }

    #[inline]
    fn memory_footprint_bytes(&self) -> Result<Option<u64>, GraphError> {
        Ok(Some(crate::graph::memory::footprint_bytes(self)))
    }

    fn memory_footprint_hint(&self) -> Result<Option<u64>, GraphError> {
        Ok(crate::graph::memory::footprint_hint(self))
    }

    #[inline]
    fn execution_policy(&self) -> Result<crate::graph::ExecutionPolicy, GraphError> {
        Ok(self.execution_policy.clone())
    }

    /// Opens a unit of the undo log (see the `graph::undo` module): from now on every mutation
    /// records its inverse. The mark is the log position.
    #[inline]
    fn begin_unit(&mut self) -> Result<UnitMark, GraphError> {
        Ok(self.begin_undo_unit())
    }

    /// The undo log's unit with `started_at` as its time (never earlier than the log's
    /// monotonic floor), see [`GraphStorage::begin_unit_at`].
    #[inline]
    fn begin_unit_at(&mut self, started_at: i128) -> Result<UnitMark, GraphError> {
        Ok(self.begin_undo_unit_at(started_at))
    }

    fn next_unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        Ok(Some(self.undo_next_started_at()))
    }

    #[inline]
    fn commit_unit(&mut self, mark: UnitMark) -> Result<(), GraphError> {
        self.commit_undo_unit(mark)
    }

    #[inline]
    fn rollback_unit(&mut self, mark: UnitMark, reason: &RollbackReason) -> Result<(), GraphError> {
        self.rollback_undo_unit(mark, reason);
        Ok(())
    }

    #[inline]
    fn unit_changes(&self, mark: UnitMark) -> Result<UnitChanges, GraphError> {
        Ok(self.undo_unit_changes(mark))
    }

    /// One walk of the undo log since `mark` (`graph/undo.rs`).
    fn unit_mutation_counts(&self, mark: UnitMark) -> Result<Option<MutationCounts>, GraphError> {
        Ok(Some(self.undo_mutation_counts(mark)))
    }

    /// The undo log's metadata: while only the outermost unit is open the given metadata takes
    /// precedence over what nested units left; inside a nested unit it adds what is missing.
    fn set_unit_metadata(&mut self, metadata: CommitMetadata) -> Result<(), GraphError> {
        self.set_undo_metadata(metadata);
        Ok(())
    }

    /// Derives the unit's mutations from the undo log, then undoes them and closes the unit
    /// without hooks.
    fn discard_unit(&mut self, mark: UnitMark) -> Result<ChangeSet, GraphError> {
        self.discard_undo_unit_with_changes(mark)
    }

    /// The journal slot's mark (see [`GraphStorage::mark`]).
    fn mark(&mut self, name: &str) -> Result<Mark, GraphError> {
        self.journal_mark(name)
    }

    /// Atomic (undo log), change capture (commit hooks), writable; no isolation of its own
    /// (readers and the writer are serialized by `&mut` or the lock of [`Graph`](crate::graph::Graph)), one writer,
    /// in memory only.
    #[inline]
    fn capabilities(&self) -> Result<StorageCapabilities, GraphError> {
        Ok(TRAVERSAL_GRAPH_CAPABILITIES)
    }

    fn register_commit_hook(
        &mut self,
        hook: Box<dyn crate::graph::CommitHook>,
    ) -> Result<(), GraphError> {
        self.undo.hooks.register(hook);
        Ok(())
    }

    /// The clock of the embedded [`CommitHooks`](crate::graph::CommitHooks).
    fn commit_clock(&self) -> Result<Option<CommitClock>, GraphError> {
        Ok(Some(self.undo.hooks.clock()))
    }

    #[inline]
    fn last_commit_seq(&self) -> Result<u64, GraphError> {
        Ok(self.commit_seq())
    }

    /// The undo log's unit start; before the storage's unit opens, the time a
    /// [`Graph`](crate::graph::Graph) pinned for the unit the CURRENT thread holds on this
    /// storage (`Graph::begin_unit` opens the storage's unit only at the unit's first write).
    #[inline]
    fn unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        Ok(self
            .undo_unit_started_at()
            .or_else(|| crate::graph::shared::held_unit_clock(StorageIdentity::of(self))))
    }

    /// `max` of each sequence and the given value; nothing is recorded (sequences are never
    /// rolled back). A real raise inside a unit makes its outermost commit a commit even when
    /// nothing else changed (a sequence-only commit), so hooks and the journal keep the raise.
    #[inline]
    fn raise_id_sequences(
        &mut self,
        node_sequence: u64,
        edge_sequence: u64,
    ) -> Result<(), GraphError> {
        if node_sequence > self.node_sequence || edge_sequence > self.edge_sequence {
            self.node_sequence = self.node_sequence.max(node_sequence);
            self.edge_sequence = self.edge_sequence.max(edge_sequence);
            if self.undo.is_recording() {
                self.undo.mark_sequences_raised();
            }
        }
        Ok(())
    }
}

impl TraversalGraph {
    /// The checks of a vertex write with all its labels and properties, in `insert_vertex`'s
    /// order (labels, values, vector rules, schema coercion and validation, compression,
    /// unique indexes); answers what to store. `me` is the slot of the vertex being completed
    /// (a stub), `None` for a new one.
    pub(crate) fn checked_vertex(
        &mut self,
        labels: Vec<CompactString>,
        properties: PropertyMap,
        me: Option<u32>,
    ) -> Result<(Vec<CompactString>, PropertyMap), GraphError> {
        let labels = normalize_vertex_labels(labels)?;
        let mut properties = normalize_properties(properties)?;
        self.check_derived_map(
            crate::graph::schema::ElementKind::Vertex,
            &labels,
            &properties,
        )?;

        // Coerce to, and validate against, the active schema.
        {
            let schema = self.schema.read();
            crate::graph::schema::SchemaValidator::validate_vertex(
                &schema,
                &labels,
                &mut properties,
            )?;
        }
        // Compression rules (D7): strings at rule paths are stored compressed.
        self.compression_prepare_vertex(&labels, &mut properties);
        // Unique property indexes: no other vertex may hold one of its keys.
        if self.property_indexes.has_unique()
            && let Some(conflict) = self.property_indexes.unique_conflict(
                crate::graph::schema::ElementKind::Vertex,
                me,
                labels.iter().map(CompactString::as_str),
                Some(&properties),
                None,
            )
        {
            return Err(self.unique_violation(conflict));
        }
        Ok((labels, properties))
    }

    /// The schema's connection check of every edge a stub already has, as if it carried
    /// `labels`; an edge whose other endpoint is still a stub waits for that one.
    fn check_stub_connections(
        &self,
        vertex: VertexHandle,
        labels: &[CompactString],
    ) -> Result<(), GraphError> {
        let schema = self.schema.read();
        if matches!(schema.mode, crate::graph::schema::SchemaMode::None) {
            return Ok(());
        }
        let index = vertex.index();
        for direction in [Direction::Outgoing, Direction::Incoming] {
            for edge in self.graph.edges_directed(index, direction) {
                let (source, target) = (edge.source(), edge.target());
                // A self-loop shows up in both directions: checked once.
                if direction == Direction::Incoming && source == index {
                    continue;
                }
                let other = if source == index { target } else { source };
                if other != index && self.stubs.contains(&other.slot()) {
                    continue;
                }
                let other_labels: &[CompactString] = match self.graph.node_weight(other) {
                    Some(weight) => self.labels.set(weight.1),
                    None => &[],
                };
                let (source_labels, target_labels) = if source == index {
                    (labels, if other == index { labels } else { other_labels })
                } else {
                    (other_labels, labels)
                };
                let label = self.labels.name(edge.weight().1).map(CompactString::as_str);
                crate::graph::schema::SchemaValidator::check_connection(
                    &schema,
                    label,
                    source_labels,
                    target_labels,
                )?;
            }
        }
        Ok(())
    }

    /// Runs `change` (a schema or catalog change) in the open unit, or, outside any unit
    /// (`graph.write().set_schema(..)` on a live graph), as a unit of its own: recorded, part
    /// of the commit sequence, captured and seen by the commit hooks. Loading a graph nobody
    /// sees yet (`replay`, the GraphML constructors) opens no unit.
    fn in_own_unit<T>(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<T, GraphError>,
    ) -> Result<T, GraphError> {
        if self.undo.is_recording() || self.undo.loading {
            return change(self);
        }
        let mark = self.begin_undo_unit();
        let changed = close_on_unwind(self, change, |this| {
            this.rollback_undo_unit(mark, &RollbackReason::failed(&UNWOUND))
        });
        match changed {
            Ok(value) => {
                self.commit_undo_unit(mark)?;
                Ok(value)
            }
            Err(err) => {
                self.rollback_undo_unit(mark, &RollbackReason::failed(&err));
                Err(err)
            }
        }
    }
}

/// What [`TraversalGraph`] (and a wrapper that can mutate it) reports.
const TRAVERSAL_GRAPH_CAPABILITIES: StorageCapabilities = StorageCapabilities::none()
    .with_atomic(true)
    .with_change_capture(true)
    .with_isolation(IsolationLevel::None)
    .with_writable(true)
    .with_property_indexes(true)
    .with_exact_property_index_lookups(true);

/// The error every write through a read-only `&G` view returns.
#[inline]
fn read_only_view_error() -> GraphError {
    GraphError::InvalidElementState {
        reason: "Cannot mutate immutable graph reference".to_string(),
    }
}

/// A shared reference to any storage is its read-only view: every read is forwarded to `G`,
/// every write (data, labels, properties, paths, schema, catalog, `recompress`) fails, it claims
/// no capability ([`StorageCapabilities::none`]) and it refuses commit hooks (the defaults).
///
/// The read terminals run the engine over `&S`, so every storage gets this view without writing
/// it itself.
impl<G: GraphStorage> GraphStorage for &G {
    type VertexId = G::VertexId;
    type EdgeId = G::EdgeId;

    #[inline]
    fn vertex_count(&self) -> Result<usize, GraphError> {
        (**self).vertex_count()
    }
    #[inline]
    fn edge_count(&self) -> Result<usize, GraphError> {
        (**self).edge_count()
    }
    #[inline]
    fn vertices(&self) -> Result<impl Iterator<Item = Self::VertexId> + '_, GraphError> {
        (**self).vertices()
    }
    #[inline]
    fn edges(&self) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).edges()
    }
    #[inline]
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<Self::VertexId>, GraphError> {
        (**self).get_vertex_by_id(id)
    }
    #[inline]
    fn get_edge_by_id(&self, id: &str) -> Result<Option<Self::EdgeId>, GraphError> {
        (**self).get_edge_by_id(id)
    }
    #[inline]
    fn out_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).out_edges(node)
    }
    #[inline]
    fn in_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).in_edges(node)
    }
    #[inline]
    fn vertices_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = Self::VertexId> + 'b>, GraphError> {
        (**self).vertices_by_label(label)
    }
    #[inline]
    fn edges_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = Self::EdgeId> + 'b>, GraphError> {
        (**self).edges_by_label(label)
    }
    #[inline]
    fn vertex_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::VertexId>,
    ) -> Result<Option<usize>, GraphError> {
        (**self).vertex_scan_page(label, cursor, max, out)
    }
    #[inline]
    fn edge_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::EdgeId>,
    ) -> Result<Option<usize>, GraphError> {
        (**self).edge_scan_page(label, cursor, max, out)
    }
    #[inline]
    fn vertex_id(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError> {
        (**self).vertex_id(node)
    }
    #[inline]
    fn edge_id(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError> {
        (**self).edge_id(edge)
    }
    #[inline]
    fn vertex_label(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError> {
        (**self).vertex_label(node)
    }
    #[inline]
    fn edge_label(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError> {
        (**self).edge_label(edge)
    }
    #[inline]
    fn vertex_labels(&self, node: Self::VertexId) -> Result<&[CompactString], GraphError> {
        (**self).vertex_labels(node)
    }
    #[inline]
    fn vertex_has_label(&self, node: Self::VertexId, label: &str) -> Result<bool, GraphError> {
        (**self).vertex_has_label(node, label)
    }
    #[inline]
    fn vertex_properties(&self, node: Self::VertexId) -> Result<Option<&PropertyMap>, GraphError> {
        (**self).vertex_properties(node)
    }
    #[inline]
    fn edge_properties(&self, edge: Self::EdgeId) -> Result<Option<&PropertyMap>, GraphError> {
        (**self).edge_properties(edge)
    }
    #[inline]
    fn edge_endpoints(
        &self,
        edge: Self::EdgeId,
    ) -> Result<Option<(Self::VertexId, Self::VertexId)>, GraphError> {
        (**self).edge_endpoints(edge)
    }
    #[inline]
    fn contains_vertex(&self, node: Self::VertexId) -> Result<bool, GraphError> {
        (**self).contains_vertex(node)
    }
    #[inline]
    fn contains_edge(&self, edge: Self::EdgeId) -> Result<bool, GraphError> {
        (**self).contains_edge(edge)
    }
    #[inline]
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        (**self).statistics()
    }

    #[inline]
    fn insert_vertex(
        &mut self,
        _id: Option<CompactString>,
        _labels: Vec<CompactString>,
        _properties: PropertyMap,
    ) -> Result<Self::VertexId, GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn add_vertex_label(
        &mut self,
        _node: Self::VertexId,
        _label: CompactString,
    ) -> Result<bool, GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn remove_vertex_label(
        &mut self,
        _node: Self::VertexId,
        _label: &str,
    ) -> Result<bool, GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn set_edge_label(
        &mut self,
        _edge: Self::EdgeId,
        _label: CompactString,
    ) -> Result<bool, GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn insert_edge(
        &mut self,
        _id: Option<CompactString>,
        _label: Option<CompactString>,
        _from: Self::VertexId,
        _to: Self::VertexId,
        _properties: PropertyMap,
    ) -> Result<Self::EdgeId, GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn set_vertex_property(
        &mut self,
        _node: Self::VertexId,
        _key: CompactString,
        _value: ElementProperty,
    ) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn set_edge_property(
        &mut self,
        _edge: Self::EdgeId,
        _key: CompactString,
        _value: ElementProperty,
    ) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn drop_vertex(&mut self, _node: Self::VertexId) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn drop_vertex_property(
        &mut self,
        _prop: &str,
        _node: Self::VertexId,
    ) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn drop_edge(&mut self, _edge: Self::EdgeId) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn drop_edge_property(&mut self, _prop: &str, _edge: Self::EdgeId) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn set_schema(&mut self, _schema: GraphSchema) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn get_schema(&self) -> Result<Option<GraphSchema>, GraphError> {
        (**self).get_schema()
    }

    #[inline]
    fn definitions(&self) -> Result<impl Iterator<Item = &Definition> + '_, GraphError> {
        (**self).definitions()
    }

    #[inline]
    fn definition(
        &self,
        kind: DefinitionKind,
        name: &str,
    ) -> Result<Option<&Definition>, GraphError> {
        (**self).definition(kind, name)
    }

    #[inline]
    fn set_definition(&mut self, _definition: Definition) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn set_definitions(&mut self, _definitions: Vec<Definition>) -> Result<(), GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn remove_definition(
        &mut self,
        _kind: DefinitionKind,
        _name: &str,
    ) -> Result<bool, GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn recompress(&mut self, _name: &str) -> Result<bool, GraphError> {
        Err(read_only_view_error())
    }

    #[inline]
    fn compression_stats(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::CompressionStats>, GraphError> {
        (**self).compression_stats(name)
    }

    #[inline]
    fn estimate_compression(
        &self,
        request: &crate::graph::CompressionEstimateRequest,
    ) -> Result<crate::graph::CompressionEstimate, GraphError> {
        (**self).estimate_compression(request)
    }

    #[inline]
    fn property_indexes(&self) -> Result<Vec<crate::graph::PropertyIndexInfo>, GraphError> {
        (**self).property_indexes()
    }

    #[inline]
    fn vertices_by_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'b>>, GraphError> {
        (**self).vertices_by_property_index(label, key, range)
    }

    #[inline]
    fn edges_by_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'b>>, GraphError> {
        (**self).edges_by_property_index(label, key, range)
    }

    #[inline]
    fn vertices_by_transformed_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'b>>, GraphError> {
        (**self).vertices_by_transformed_property_index(label, key, transform, range)
    }

    #[inline]
    fn edges_by_transformed_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'b>>, GraphError> {
        (**self).edges_by_transformed_property_index(label, key, transform, range)
    }

    #[inline]
    fn count_by_property_index(
        &self,
        element: crate::graph::ElementKind,
        label: Option<&str>,
        key: &str,
        transform: Option<&crate::graph::PropertyIndexTransform>,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<u64>, GraphError> {
        (**self).count_by_property_index(element, label, key, transform, range)
    }

    fn unique_index_duplicates(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::UniqueIndexDuplicates>, GraphError> {
        (**self).unique_index_duplicates(name)
    }

    #[inline]
    fn declared_property_schema(
        &self,
        kind: GraphNodeType,
        labels: &[CompactString],
        key: &str,
    ) -> Result<Option<PropertySchema>, GraphError> {
        (**self).declared_property_schema(kind, labels, key)
    }

    #[inline]
    fn memory_usage(&self) -> Result<Option<crate::graph::MemoryStats>, GraphError> {
        (**self).memory_usage()
    }

    #[inline]
    fn memory_structure(&self) -> Result<Option<crate::graph::StructureMemory>, GraphError> {
        (**self).memory_structure()
    }

    #[inline]
    fn vertex_layer(&self, node: Self::VertexId) -> Result<Option<LayerOrigin>, GraphError> {
        (**self).vertex_layer(node)
    }

    #[inline]
    fn edge_layer(&self, edge: Self::EdgeId) -> Result<Option<LayerOrigin>, GraphError> {
        (**self).edge_layer(edge)
    }

    #[inline]
    fn layer_diff(&self, request: &LayerDiffRequest) -> Result<LayerDiff, GraphError> {
        (**self).layer_diff(request)
    }

    #[inline]
    fn layer_summary(&self) -> Result<Option<LayerSummary>, GraphError> {
        (**self).layer_summary()
    }

    #[inline]
    fn memory_footprint_bytes(&self) -> Result<Option<u64>, GraphError> {
        (**self).memory_footprint_bytes()
    }

    fn memory_footprint_hint(&self) -> Result<Option<u64>, GraphError> {
        (**self).memory_footprint_hint()
    }

    #[inline]
    fn execution_policy(&self) -> Result<crate::graph::ExecutionPolicy, GraphError> {
        (**self).execution_policy()
    }

    /// A read-only view: claims nothing (no writes, so nothing to make atomic or capture),
    /// except the exactness of the index lookups it forwards to the viewed storage and whether
    /// that storage is a layer.
    #[inline]
    fn capabilities(&self) -> Result<StorageCapabilities, GraphError> {
        let viewed = (**self).capabilities()?;
        Ok(StorageCapabilities::none()
            .with_exact_property_index_lookups(viewed.exact_property_index_lookups)
            .with_layered(viewed.layered))
    }

    /// A read-only view writes no journal record.
    fn mark(&mut self, name: &str) -> Result<Mark, GraphError> {
        let _ = name;
        Err(GraphError::Unsupported {
            operation: READ_ONLY_MARK,
        })
    }

    /// The viewed storage's clock (reading it changes nothing the view could not).
    #[inline]
    fn commit_clock(&self) -> Result<Option<CommitClock>, GraphError> {
        (**self).commit_clock()
    }

    #[inline]
    fn last_commit_seq(&self) -> Result<u64, GraphError> {
        (**self).last_commit_seq()
    }

    #[inline]
    fn storage_identity(&self) -> StorageIdentity {
        (**self).storage_identity()
    }

    fn unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        (**self).unit_started_at()
    }
}

impl<G: GraphStorage> GraphStorage for Box<G> {
    type VertexId = G::VertexId;
    type EdgeId = G::EdgeId;

    #[inline]
    fn vertex_count(&self) -> Result<usize, GraphError> {
        (**self).vertex_count()
    }
    #[inline]
    fn edge_count(&self) -> Result<usize, GraphError> {
        (**self).edge_count()
    }
    #[inline]
    fn vertices(&self) -> Result<impl Iterator<Item = Self::VertexId> + '_, GraphError> {
        (**self).vertices()
    }
    #[inline]
    fn edges(&self) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).edges()
    }
    #[inline]
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<Self::VertexId>, GraphError> {
        (**self).get_vertex_by_id(id)
    }
    #[inline]
    fn get_edge_by_id(&self, id: &str) -> Result<Option<Self::EdgeId>, GraphError> {
        (**self).get_edge_by_id(id)
    }
    #[inline]
    fn out_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).out_edges(node)
    }
    #[inline]
    fn in_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).in_edges(node)
    }
    #[inline]
    fn vertices_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = Self::VertexId> + 'b>, GraphError> {
        (**self).vertices_by_label(label)
    }
    #[inline]
    fn edges_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = Self::EdgeId> + 'b>, GraphError> {
        (**self).edges_by_label(label)
    }
    #[inline]
    fn vertex_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::VertexId>,
    ) -> Result<Option<usize>, GraphError> {
        (**self).vertex_scan_page(label, cursor, max, out)
    }
    #[inline]
    fn edge_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::EdgeId>,
    ) -> Result<Option<usize>, GraphError> {
        (**self).edge_scan_page(label, cursor, max, out)
    }
    #[inline]
    fn vertex_id(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError> {
        (**self).vertex_id(node)
    }
    #[inline]
    fn edge_id(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError> {
        (**self).edge_id(edge)
    }
    #[inline]
    fn vertex_label(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError> {
        (**self).vertex_label(node)
    }
    #[inline]
    fn edge_label(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError> {
        (**self).edge_label(edge)
    }
    #[inline]
    fn vertex_labels(&self, node: Self::VertexId) -> Result<&[CompactString], GraphError> {
        (**self).vertex_labels(node)
    }
    #[inline]
    fn vertex_properties(&self, node: Self::VertexId) -> Result<Option<&PropertyMap>, GraphError> {
        (**self).vertex_properties(node)
    }
    #[inline]
    fn edge_properties(&self, edge: Self::EdgeId) -> Result<Option<&PropertyMap>, GraphError> {
        (**self).edge_properties(edge)
    }
    #[inline]
    fn edge_endpoints(
        &self,
        edge: Self::EdgeId,
    ) -> Result<Option<(Self::VertexId, Self::VertexId)>, GraphError> {
        (**self).edge_endpoints(edge)
    }

    #[inline]
    fn contains_vertex(&self, node: Self::VertexId) -> Result<bool, GraphError> {
        (**self).contains_vertex(node)
    }

    #[inline]
    fn contains_edge(&self, edge: Self::EdgeId) -> Result<bool, GraphError> {
        (**self).contains_edge(edge)
    }

    #[inline]
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        (**self).statistics()
    }

    #[inline]
    fn insert_vertex(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<Self::VertexId, GraphError> {
        (**self).insert_vertex(id, labels, properties)
    }

    #[inline]
    fn add_vertex_with(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<Self::VertexId, GraphError> {
        (**self).add_vertex_with(id, labels, properties, context)
    }

    #[inline]
    fn add_edge_with(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: Self::VertexId,
        to: Self::VertexId,
        properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<Self::EdgeId, GraphError> {
        (**self).add_edge_with(id, label, from, to, properties, context)
    }

    #[inline]
    fn add_vertex_label(
        &mut self,
        node: Self::VertexId,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        (**self).add_vertex_label(node, label)
    }

    #[inline]
    fn remove_vertex_label(
        &mut self,
        node: Self::VertexId,
        label: &str,
    ) -> Result<bool, GraphError> {
        (**self).remove_vertex_label(node, label)
    }

    #[inline]
    fn set_edge_label(
        &mut self,
        edge: Self::EdgeId,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        (**self).set_edge_label(edge, label)
    }

    #[inline]
    fn insert_edge(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: Self::VertexId,
        to: Self::VertexId,
        properties: PropertyMap,
    ) -> Result<Self::EdgeId, GraphError> {
        (**self).insert_edge(id, label, from, to, properties)
    }

    #[inline]
    fn insert_vertex_stub(&mut self, id: CompactString) -> Result<Self::VertexId, GraphError> {
        (**self).insert_vertex_stub(id)
    }

    #[inline]
    fn complete_vertex_stub(
        &mut self,
        vertex: Self::VertexId,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<(), GraphError> {
        (**self).complete_vertex_stub(vertex, labels, properties)
    }

    #[inline]
    fn set_vertex_property(
        &mut self,
        node: Self::VertexId,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_vertex_property(node, key, value)
    }

    #[inline]
    fn set_edge_property(
        &mut self,
        edge: Self::EdgeId,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_edge_property(edge, key, value)
    }

    #[inline]
    fn set_vertex_property_path(
        &mut self,
        node: Self::VertexId,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_vertex_property_path(node, path, value)
    }

    #[inline]
    fn set_edge_property_path(
        &mut self,
        edge: Self::EdgeId,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_edge_property_path(edge, path, value)
    }

    #[inline]
    fn remove_vertex_property_path(
        &mut self,
        node: Self::VertexId,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        (**self).remove_vertex_property_path(node, path)
    }

    #[inline]
    fn remove_edge_property_path(
        &mut self,
        edge: Self::EdgeId,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        (**self).remove_edge_property_path(edge, path)
    }

    #[inline]
    fn drop_vertex(&mut self, node: Self::VertexId) -> Result<(), GraphError> {
        (**self).drop_vertex(node)
    }

    #[inline]
    fn drop_vertex_property(&mut self, prop: &str, node: Self::VertexId) -> Result<(), GraphError> {
        (**self).drop_vertex_property(prop, node)
    }

    #[inline]
    fn drop_edge(&mut self, edge: Self::EdgeId) -> Result<(), GraphError> {
        (**self).drop_edge(edge)
    }

    #[inline]
    fn drop_edge_property(&mut self, prop: &str, edge: Self::EdgeId) -> Result<(), GraphError> {
        (**self).drop_edge_property(prop, edge)
    }

    #[inline]
    fn set_schema(&mut self, schema: GraphSchema) -> Result<(), GraphError> {
        (**self).set_schema(schema)
    }

    #[inline]
    fn definitions(&self) -> Result<impl Iterator<Item = &Definition> + '_, GraphError> {
        (**self).definitions()
    }

    #[inline]
    fn definition(
        &self,
        kind: DefinitionKind,
        name: &str,
    ) -> Result<Option<&Definition>, GraphError> {
        (**self).definition(kind, name)
    }

    #[inline]
    fn set_definition(&mut self, definition: Definition) -> Result<(), GraphError> {
        (**self).set_definition(definition)
    }

    #[inline]
    fn set_definitions(&mut self, definitions: Vec<Definition>) -> Result<(), GraphError> {
        (**self).set_definitions(definitions)
    }

    #[inline]
    fn remove_definition(&mut self, kind: DefinitionKind, name: &str) -> Result<bool, GraphError> {
        (**self).remove_definition(kind, name)
    }

    fn remove_definitions(
        &mut self,
        definitions: &[(DefinitionKind, &str)],
    ) -> Result<usize, GraphError> {
        (**self).remove_definitions(definitions)
    }

    #[inline]
    fn recompress(&mut self, name: &str) -> Result<bool, GraphError> {
        (**self).recompress(name)
    }

    #[inline]
    fn compression_stats(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::CompressionStats>, GraphError> {
        (**self).compression_stats(name)
    }

    #[inline]
    fn estimate_compression(
        &self,
        request: &crate::graph::CompressionEstimateRequest,
    ) -> Result<crate::graph::CompressionEstimate, GraphError> {
        (**self).estimate_compression(request)
    }

    #[inline]
    fn property_indexes(&self) -> Result<Vec<crate::graph::PropertyIndexInfo>, GraphError> {
        (**self).property_indexes()
    }

    #[inline]
    fn vertices_by_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'b>>, GraphError> {
        (**self).vertices_by_property_index(label, key, range)
    }

    #[inline]
    fn edges_by_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'b>>, GraphError> {
        (**self).edges_by_property_index(label, key, range)
    }

    #[inline]
    fn vertices_by_transformed_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'b>>, GraphError> {
        (**self).vertices_by_transformed_property_index(label, key, transform, range)
    }

    #[inline]
    fn edges_by_transformed_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'b>>, GraphError> {
        (**self).edges_by_transformed_property_index(label, key, transform, range)
    }

    #[inline]
    fn count_by_property_index(
        &self,
        element: crate::graph::ElementKind,
        label: Option<&str>,
        key: &str,
        transform: Option<&crate::graph::PropertyIndexTransform>,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<u64>, GraphError> {
        (**self).count_by_property_index(element, label, key, transform, range)
    }

    fn unique_index_duplicates(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::UniqueIndexDuplicates>, GraphError> {
        (**self).unique_index_duplicates(name)
    }

    #[inline]
    fn get_schema(&self) -> Result<Option<GraphSchema>, GraphError> {
        (**self).get_schema()
    }

    #[inline]
    fn declared_property_schema(
        &self,
        kind: GraphNodeType,
        labels: &[CompactString],
        key: &str,
    ) -> Result<Option<PropertySchema>, GraphError> {
        (**self).declared_property_schema(kind, labels, key)
    }

    #[inline]
    fn memory_usage(&self) -> Result<Option<crate::graph::MemoryStats>, GraphError> {
        (**self).memory_usage()
    }

    #[inline]
    fn memory_structure(&self) -> Result<Option<crate::graph::StructureMemory>, GraphError> {
        (**self).memory_structure()
    }

    #[inline]
    fn vertex_layer(&self, node: Self::VertexId) -> Result<Option<LayerOrigin>, GraphError> {
        (**self).vertex_layer(node)
    }

    #[inline]
    fn edge_layer(&self, edge: Self::EdgeId) -> Result<Option<LayerOrigin>, GraphError> {
        (**self).edge_layer(edge)
    }

    #[inline]
    fn layer_diff(&self, request: &LayerDiffRequest) -> Result<LayerDiff, GraphError> {
        (**self).layer_diff(request)
    }

    #[inline]
    fn layer_summary(&self) -> Result<Option<LayerSummary>, GraphError> {
        (**self).layer_summary()
    }

    #[inline]
    fn memory_footprint_bytes(&self) -> Result<Option<u64>, GraphError> {
        (**self).memory_footprint_bytes()
    }

    fn memory_footprint_hint(&self) -> Result<Option<u64>, GraphError> {
        (**self).memory_footprint_hint()
    }

    #[inline]
    fn execution_policy(&self) -> Result<crate::graph::ExecutionPolicy, GraphError> {
        (**self).execution_policy()
    }

    #[inline]
    fn begin_unit(&mut self) -> Result<UnitMark, GraphError> {
        (**self).begin_unit()
    }

    #[inline]
    fn begin_unit_at(&mut self, started_at: i128) -> Result<UnitMark, GraphError> {
        (**self).begin_unit_at(started_at)
    }

    #[inline]
    fn next_unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        (**self).next_unit_started_at()
    }

    #[inline]
    fn commit_unit(&mut self, mark: UnitMark) -> Result<(), GraphError> {
        (**self).commit_unit(mark)
    }

    #[inline]
    fn rollback_unit(&mut self, mark: UnitMark, reason: &RollbackReason) -> Result<(), GraphError> {
        (**self).rollback_unit(mark, reason)
    }

    #[inline]
    fn unit_changes(&self, mark: UnitMark) -> Result<UnitChanges, GraphError> {
        (**self).unit_changes(mark)
    }

    #[inline]
    fn unit_mutation_counts(&self, mark: UnitMark) -> Result<Option<MutationCounts>, GraphError> {
        (**self).unit_mutation_counts(mark)
    }

    #[inline]
    fn set_unit_metadata(&mut self, metadata: CommitMetadata) -> Result<(), GraphError> {
        (**self).set_unit_metadata(metadata)
    }

    #[inline]
    fn discard_unit(&mut self, mark: UnitMark) -> Result<ChangeSet, GraphError> {
        (**self).discard_unit(mark)
    }

    #[inline]
    fn mark(&mut self, name: &str) -> Result<Mark, GraphError> {
        (**self).mark(name)
    }

    #[inline]
    fn capabilities(&self) -> Result<StorageCapabilities, GraphError> {
        (**self).capabilities()
    }

    #[inline]
    fn register_commit_hook(
        &mut self,
        hook: Box<dyn crate::graph::CommitHook>,
    ) -> Result<(), GraphError> {
        (**self).register_commit_hook(hook)
    }

    #[inline]
    fn commit_clock(&self) -> Result<Option<CommitClock>, GraphError> {
        (**self).commit_clock()
    }

    #[inline]
    fn last_commit_seq(&self) -> Result<u64, GraphError> {
        (**self).last_commit_seq()
    }

    #[inline]
    fn storage_identity(&self) -> StorageIdentity {
        (**self).storage_identity()
    }

    fn unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        (**self).unit_started_at()
    }

    #[inline]
    fn raise_id_sequences(
        &mut self,
        node_sequence: u64,
        edge_sequence: u64,
    ) -> Result<(), GraphError> {
        (**self).raise_id_sequences(node_sequence, edge_sequence)
    }

    #[inline]
    fn apply_change_set(&mut self, changes: &ChangeSet) -> Result<(), GraphError> {
        (**self).apply_change_set(changes)
    }
}

impl<G: GraphStorage> GraphStorage for &mut G {
    type VertexId = G::VertexId;
    type EdgeId = G::EdgeId;

    #[inline]
    fn vertex_count(&self) -> Result<usize, GraphError> {
        (**self).vertex_count()
    }
    #[inline]
    fn edge_count(&self) -> Result<usize, GraphError> {
        (**self).edge_count()
    }
    #[inline]
    fn vertices(&self) -> Result<impl Iterator<Item = Self::VertexId> + '_, GraphError> {
        (**self).vertices()
    }
    #[inline]
    fn edges(&self) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).edges()
    }
    #[inline]
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<Self::VertexId>, GraphError> {
        (**self).get_vertex_by_id(id)
    }
    #[inline]
    fn get_edge_by_id(&self, id: &str) -> Result<Option<Self::EdgeId>, GraphError> {
        (**self).get_edge_by_id(id)
    }
    #[inline]
    fn out_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).out_edges(node)
    }
    #[inline]
    fn in_edges(
        &self,
        node: Self::VertexId,
    ) -> Result<impl Iterator<Item = Self::EdgeId> + '_, GraphError> {
        (**self).in_edges(node)
    }
    #[inline]
    fn vertices_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = Self::VertexId> + 'b>, GraphError> {
        (**self).vertices_by_label(label)
    }
    #[inline]
    fn edges_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = Self::EdgeId> + 'b>, GraphError> {
        (**self).edges_by_label(label)
    }
    #[inline]
    fn vertex_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::VertexId>,
    ) -> Result<Option<usize>, GraphError> {
        (**self).vertex_scan_page(label, cursor, max, out)
    }
    #[inline]
    fn edge_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::EdgeId>,
    ) -> Result<Option<usize>, GraphError> {
        (**self).edge_scan_page(label, cursor, max, out)
    }
    #[inline]
    fn vertex_id(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError> {
        (**self).vertex_id(node)
    }
    #[inline]
    fn edge_id(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError> {
        (**self).edge_id(edge)
    }
    #[inline]
    fn vertex_label(&self, node: Self::VertexId) -> Result<Option<&str>, GraphError> {
        (**self).vertex_label(node)
    }
    #[inline]
    fn edge_label(&self, edge: Self::EdgeId) -> Result<Option<&str>, GraphError> {
        (**self).edge_label(edge)
    }
    #[inline]
    fn vertex_labels(&self, node: Self::VertexId) -> Result<&[CompactString], GraphError> {
        (**self).vertex_labels(node)
    }
    #[inline]
    fn vertex_properties(&self, node: Self::VertexId) -> Result<Option<&PropertyMap>, GraphError> {
        (**self).vertex_properties(node)
    }
    #[inline]
    fn edge_properties(&self, edge: Self::EdgeId) -> Result<Option<&PropertyMap>, GraphError> {
        (**self).edge_properties(edge)
    }
    #[inline]
    fn edge_endpoints(
        &self,
        edge: Self::EdgeId,
    ) -> Result<Option<(Self::VertexId, Self::VertexId)>, GraphError> {
        (**self).edge_endpoints(edge)
    }

    #[inline]
    fn contains_vertex(&self, node: Self::VertexId) -> Result<bool, GraphError> {
        (**self).contains_vertex(node)
    }

    #[inline]
    fn contains_edge(&self, edge: Self::EdgeId) -> Result<bool, GraphError> {
        (**self).contains_edge(edge)
    }

    #[inline]
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        (**self).statistics()
    }

    #[inline]
    fn insert_vertex(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<Self::VertexId, GraphError> {
        (**self).insert_vertex(id, labels, properties)
    }

    #[inline]
    fn add_vertex_with(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<Self::VertexId, GraphError> {
        (**self).add_vertex_with(id, labels, properties, context)
    }

    #[inline]
    fn add_edge_with(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: Self::VertexId,
        to: Self::VertexId,
        properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<Self::EdgeId, GraphError> {
        (**self).add_edge_with(id, label, from, to, properties, context)
    }

    #[inline]
    fn add_vertex_label(
        &mut self,
        node: Self::VertexId,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        (**self).add_vertex_label(node, label)
    }

    #[inline]
    fn remove_vertex_label(
        &mut self,
        node: Self::VertexId,
        label: &str,
    ) -> Result<bool, GraphError> {
        (**self).remove_vertex_label(node, label)
    }

    #[inline]
    fn set_edge_label(
        &mut self,
        edge: Self::EdgeId,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        (**self).set_edge_label(edge, label)
    }

    #[inline]
    fn insert_edge(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: Self::VertexId,
        to: Self::VertexId,
        properties: PropertyMap,
    ) -> Result<Self::EdgeId, GraphError> {
        (**self).insert_edge(id, label, from, to, properties)
    }

    #[inline]
    fn insert_vertex_stub(&mut self, id: CompactString) -> Result<Self::VertexId, GraphError> {
        (**self).insert_vertex_stub(id)
    }

    #[inline]
    fn complete_vertex_stub(
        &mut self,
        vertex: Self::VertexId,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<(), GraphError> {
        (**self).complete_vertex_stub(vertex, labels, properties)
    }

    #[inline]
    fn set_vertex_property(
        &mut self,
        node: Self::VertexId,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_vertex_property(node, key, value)
    }

    #[inline]
    fn set_edge_property(
        &mut self,
        edge: Self::EdgeId,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_edge_property(edge, key, value)
    }

    #[inline]
    fn set_vertex_property_path(
        &mut self,
        node: Self::VertexId,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_vertex_property_path(node, path, value)
    }

    #[inline]
    fn set_edge_property_path(
        &mut self,
        edge: Self::EdgeId,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        (**self).set_edge_property_path(edge, path, value)
    }

    #[inline]
    fn remove_vertex_property_path(
        &mut self,
        node: Self::VertexId,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        (**self).remove_vertex_property_path(node, path)
    }

    #[inline]
    fn remove_edge_property_path(
        &mut self,
        edge: Self::EdgeId,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        (**self).remove_edge_property_path(edge, path)
    }

    #[inline]
    fn drop_vertex(&mut self, node: Self::VertexId) -> Result<(), GraphError> {
        (**self).drop_vertex(node)
    }

    #[inline]
    fn drop_vertex_property(&mut self, prop: &str, node: Self::VertexId) -> Result<(), GraphError> {
        (**self).drop_vertex_property(prop, node)
    }

    #[inline]
    fn drop_edge(&mut self, edge: Self::EdgeId) -> Result<(), GraphError> {
        (**self).drop_edge(edge)
    }

    #[inline]
    fn drop_edge_property(&mut self, prop: &str, edge: Self::EdgeId) -> Result<(), GraphError> {
        (**self).drop_edge_property(prop, edge)
    }

    #[inline]
    fn set_schema(&mut self, schema: GraphSchema) -> Result<(), GraphError> {
        (**self).set_schema(schema)
    }

    #[inline]
    fn definitions(&self) -> Result<impl Iterator<Item = &Definition> + '_, GraphError> {
        (**self).definitions()
    }

    #[inline]
    fn definition(
        &self,
        kind: DefinitionKind,
        name: &str,
    ) -> Result<Option<&Definition>, GraphError> {
        (**self).definition(kind, name)
    }

    #[inline]
    fn set_definition(&mut self, definition: Definition) -> Result<(), GraphError> {
        (**self).set_definition(definition)
    }

    #[inline]
    fn set_definitions(&mut self, definitions: Vec<Definition>) -> Result<(), GraphError> {
        (**self).set_definitions(definitions)
    }

    #[inline]
    fn remove_definition(&mut self, kind: DefinitionKind, name: &str) -> Result<bool, GraphError> {
        (**self).remove_definition(kind, name)
    }

    fn remove_definitions(
        &mut self,
        definitions: &[(DefinitionKind, &str)],
    ) -> Result<usize, GraphError> {
        (**self).remove_definitions(definitions)
    }

    #[inline]
    fn recompress(&mut self, name: &str) -> Result<bool, GraphError> {
        (**self).recompress(name)
    }

    #[inline]
    fn compression_stats(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::CompressionStats>, GraphError> {
        (**self).compression_stats(name)
    }

    #[inline]
    fn estimate_compression(
        &self,
        request: &crate::graph::CompressionEstimateRequest,
    ) -> Result<crate::graph::CompressionEstimate, GraphError> {
        (**self).estimate_compression(request)
    }

    #[inline]
    fn property_indexes(&self) -> Result<Vec<crate::graph::PropertyIndexInfo>, GraphError> {
        (**self).property_indexes()
    }

    #[inline]
    fn vertices_by_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'b>>, GraphError> {
        (**self).vertices_by_property_index(label, key, range)
    }

    #[inline]
    fn edges_by_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'b>>, GraphError> {
        (**self).edges_by_property_index(label, key, range)
    }

    #[inline]
    fn vertices_by_transformed_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::VertexId> + 'b>>, GraphError> {
        (**self).vertices_by_transformed_property_index(label, key, transform, range)
    }

    #[inline]
    fn edges_by_transformed_property_index<'b>(
        &'b self,
        label: Option<&'b str>,
        key: &'b str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = Self::EdgeId> + 'b>>, GraphError> {
        (**self).edges_by_transformed_property_index(label, key, transform, range)
    }

    #[inline]
    fn count_by_property_index(
        &self,
        element: crate::graph::ElementKind,
        label: Option<&str>,
        key: &str,
        transform: Option<&crate::graph::PropertyIndexTransform>,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<u64>, GraphError> {
        (**self).count_by_property_index(element, label, key, transform, range)
    }

    fn unique_index_duplicates(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::UniqueIndexDuplicates>, GraphError> {
        (**self).unique_index_duplicates(name)
    }

    #[inline]
    fn get_schema(&self) -> Result<Option<GraphSchema>, GraphError> {
        (**self).get_schema()
    }

    #[inline]
    fn declared_property_schema(
        &self,
        kind: GraphNodeType,
        labels: &[CompactString],
        key: &str,
    ) -> Result<Option<PropertySchema>, GraphError> {
        (**self).declared_property_schema(kind, labels, key)
    }

    #[inline]
    fn memory_usage(&self) -> Result<Option<crate::graph::MemoryStats>, GraphError> {
        (**self).memory_usage()
    }

    #[inline]
    fn memory_structure(&self) -> Result<Option<crate::graph::StructureMemory>, GraphError> {
        (**self).memory_structure()
    }

    #[inline]
    fn vertex_layer(&self, node: Self::VertexId) -> Result<Option<LayerOrigin>, GraphError> {
        (**self).vertex_layer(node)
    }

    #[inline]
    fn edge_layer(&self, edge: Self::EdgeId) -> Result<Option<LayerOrigin>, GraphError> {
        (**self).edge_layer(edge)
    }

    #[inline]
    fn layer_diff(&self, request: &LayerDiffRequest) -> Result<LayerDiff, GraphError> {
        (**self).layer_diff(request)
    }

    #[inline]
    fn layer_summary(&self) -> Result<Option<LayerSummary>, GraphError> {
        (**self).layer_summary()
    }

    #[inline]
    fn memory_footprint_bytes(&self) -> Result<Option<u64>, GraphError> {
        (**self).memory_footprint_bytes()
    }

    fn memory_footprint_hint(&self) -> Result<Option<u64>, GraphError> {
        (**self).memory_footprint_hint()
    }

    #[inline]
    fn execution_policy(&self) -> Result<crate::graph::ExecutionPolicy, GraphError> {
        (**self).execution_policy()
    }

    #[inline]
    fn begin_unit(&mut self) -> Result<UnitMark, GraphError> {
        (**self).begin_unit()
    }

    #[inline]
    fn begin_unit_at(&mut self, started_at: i128) -> Result<UnitMark, GraphError> {
        (**self).begin_unit_at(started_at)
    }

    #[inline]
    fn next_unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        (**self).next_unit_started_at()
    }

    #[inline]
    fn commit_unit(&mut self, mark: UnitMark) -> Result<(), GraphError> {
        (**self).commit_unit(mark)
    }

    #[inline]
    fn rollback_unit(&mut self, mark: UnitMark, reason: &RollbackReason) -> Result<(), GraphError> {
        (**self).rollback_unit(mark, reason)
    }

    #[inline]
    fn unit_changes(&self, mark: UnitMark) -> Result<UnitChanges, GraphError> {
        (**self).unit_changes(mark)
    }

    #[inline]
    fn unit_mutation_counts(&self, mark: UnitMark) -> Result<Option<MutationCounts>, GraphError> {
        (**self).unit_mutation_counts(mark)
    }

    #[inline]
    fn set_unit_metadata(&mut self, metadata: CommitMetadata) -> Result<(), GraphError> {
        (**self).set_unit_metadata(metadata)
    }

    #[inline]
    fn discard_unit(&mut self, mark: UnitMark) -> Result<ChangeSet, GraphError> {
        (**self).discard_unit(mark)
    }

    #[inline]
    fn mark(&mut self, name: &str) -> Result<Mark, GraphError> {
        (**self).mark(name)
    }

    #[inline]
    fn capabilities(&self) -> Result<StorageCapabilities, GraphError> {
        (**self).capabilities()
    }

    #[inline]
    fn register_commit_hook(
        &mut self,
        hook: Box<dyn crate::graph::CommitHook>,
    ) -> Result<(), GraphError> {
        (**self).register_commit_hook(hook)
    }

    #[inline]
    fn commit_clock(&self) -> Result<Option<CommitClock>, GraphError> {
        (**self).commit_clock()
    }

    #[inline]
    fn last_commit_seq(&self) -> Result<u64, GraphError> {
        (**self).last_commit_seq()
    }

    #[inline]
    fn storage_identity(&self) -> StorageIdentity {
        (**self).storage_identity()
    }

    fn unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        (**self).unit_started_at()
    }

    #[inline]
    fn raise_id_sequences(
        &mut self,
        node_sequence: u64,
        edge_sequence: u64,
    ) -> Result<(), GraphError> {
        (**self).raise_id_sequences(node_sequence, edge_sequence)
    }

    #[inline]
    fn apply_change_set(&mut self, changes: &ChangeSet) -> Result<(), GraphError> {
        (**self).apply_change_set(changes)
    }
}

impl GraphStorage for Arc<TraversalGraph> {
    type VertexId = VertexHandle;
    type EdgeId = EdgeHandle;

    #[inline]
    fn vertex_count(&self) -> Result<usize, GraphError> {
        GraphStorage::vertex_count(&**self)
    }

    #[inline]
    fn edge_count(&self) -> Result<usize, GraphError> {
        GraphStorage::edge_count(&**self)
    }

    #[inline]
    fn vertices(&self) -> Result<impl Iterator<Item = VertexHandle> + '_, GraphError> {
        GraphStorage::vertices(self.as_ref())
    }

    #[inline]
    fn edges(&self) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::edges(self.as_ref())
    }

    #[inline]
    fn get_vertex_by_id(&self, id: &str) -> Result<Option<VertexHandle>, GraphError> {
        GraphStorage::get_vertex_by_id(self.as_ref(), id)
    }

    #[inline]
    fn get_edge_by_id(&self, id: &str) -> Result<Option<EdgeHandle>, GraphError> {
        GraphStorage::get_edge_by_id(self.as_ref(), id)
    }

    #[inline]
    fn out_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::out_edges(self.as_ref(), node)
    }

    #[inline]
    fn in_edges(
        &self,
        node: VertexHandle,
    ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
        GraphStorage::in_edges(self.as_ref(), node)
    }

    #[inline]
    fn vertex_id(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        self.as_ref().vertex_id(node)
    }

    #[inline]
    fn edge_id(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        self.as_ref().edge_id(edge)
    }

    #[inline]
    fn vertex_label(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
        self.as_ref().vertex_label(node)
    }

    #[inline]
    fn edge_label(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
        self.as_ref().edge_label(edge)
    }

    #[inline]
    fn vertex_labels(&self, node: VertexHandle) -> Result<&[CompactString], GraphError> {
        self.as_ref().vertex_labels(node)
    }

    #[inline]
    fn vertex_properties(&self, node: VertexHandle) -> Result<Option<&PropertyMap>, GraphError> {
        self.as_ref().vertex_properties(node)
    }

    #[inline]
    fn edge_properties(&self, edge: EdgeHandle) -> Result<Option<&PropertyMap>, GraphError> {
        self.as_ref().edge_properties(edge)
    }

    #[inline]
    fn edge_endpoints(
        &self,
        edge: EdgeHandle,
    ) -> Result<Option<(VertexHandle, VertexHandle)>, GraphError> {
        self.as_ref().edge_endpoints(edge)
    }

    #[inline]
    fn contains_vertex(&self, node: VertexHandle) -> Result<bool, GraphError> {
        self.as_ref().contains_vertex(node)
    }

    #[inline]
    fn contains_edge(&self, edge: EdgeHandle) -> Result<bool, GraphError> {
        self.as_ref().contains_edge(edge)
    }

    #[inline]
    fn vertices_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = VertexHandle> + 'b>, GraphError> {
        self.as_ref().vertices_by_label(label)
    }

    #[inline]
    fn edges_by_label<'b>(
        &'b self,
        label: &'b str,
    ) -> Result<Box<dyn Iterator<Item = EdgeHandle> + 'b>, GraphError> {
        self.as_ref().edges_by_label(label)
    }

    #[inline]
    fn vertex_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::VertexId>,
    ) -> Result<Option<usize>, GraphError> {
        self.as_ref().vertex_scan_page(label, cursor, max, out)
    }

    #[inline]
    fn edge_scan_page(
        &self,
        label: Option<&str>,
        cursor: usize,
        max: usize,
        out: &mut Vec<Self::EdgeId>,
    ) -> Result<Option<usize>, GraphError> {
        self.as_ref().edge_scan_page(label, cursor, max, out)
    }

    #[inline]
    fn statistics(&self) -> Result<Option<&GraphStatistics>, GraphError> {
        self.as_ref().statistics()
    }

    #[inline]
    fn insert_vertex(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
    ) -> Result<VertexHandle, GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::insert_vertex(graph, id, labels, properties)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn add_vertex_with(
        &mut self,
        id: Option<CompactString>,
        labels: Vec<CompactString>,
        properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<VertexHandle, GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::add_vertex_with(graph, id, labels, properties, context)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn add_vertex_label(
        &mut self,
        node: VertexHandle,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::add_vertex_label(graph, node, label)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn remove_vertex_label(&mut self, node: VertexHandle, label: &str) -> Result<bool, GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::remove_vertex_label(graph, node, label)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn set_edge_label(
        &mut self,
        edge: EdgeHandle,
        label: CompactString,
    ) -> Result<bool, GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::set_edge_label(graph, edge, label)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn insert_edge(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: VertexHandle,
        to: VertexHandle,
        properties: PropertyMap,
    ) -> Result<EdgeHandle, GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::insert_edge(graph, id, label, from, to, properties)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn add_edge_with(
        &mut self,
        id: Option<CompactString>,
        label: Option<CompactString>,
        from: VertexHandle,
        to: VertexHandle,
        properties: PropertyMap,
        context: &CreateContext,
    ) -> Result<EdgeHandle, GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::add_edge_with(graph, id, label, from, to, properties, context)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn set_vertex_property(
        &mut self,
        node: VertexHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::set_vertex_property(graph, node, key, value)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn set_edge_property(
        &mut self,
        edge: EdgeHandle,
        key: CompactString,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::set_edge_property(graph, edge, key, value)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn set_vertex_property_path(
        &mut self,
        node: VertexHandle,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::set_vertex_property_path(graph, node, path, value)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn set_edge_property_path(
        &mut self,
        edge: EdgeHandle,
        path: &crate::value::JsonPath,
        value: ElementProperty,
    ) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::set_edge_property_path(graph, edge, path, value)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn remove_vertex_property_path(
        &mut self,
        node: VertexHandle,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::remove_vertex_property_path(graph, node, path)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn remove_edge_property_path(
        &mut self,
        edge: EdgeHandle,
        path: &crate::value::JsonPath,
    ) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::remove_edge_property_path(graph, edge, path)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn drop_vertex(&mut self, node: VertexHandle) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::drop_vertex(graph, node)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn drop_vertex_property(&mut self, prop: &str, node: VertexHandle) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::drop_vertex_property(graph, prop, node)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn drop_edge(&mut self, edge: EdgeHandle) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::drop_edge(graph, edge)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn drop_edge_property(&mut self, prop: &str, edge: EdgeHandle) -> Result<(), GraphError> {
        if let Some(graph) = Arc::get_mut(self) {
            GraphStorage::drop_edge_property(graph, prop, edge)
        } else {
            Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            })
        }
    }

    #[inline]
    fn set_schema(&mut self, schema: GraphSchema) -> Result<(), GraphError> {
        // Like every other write: only the sole owner can change the graph, and the change is
        // recorded in its open unit.
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::set_schema(graph, schema),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    #[inline]
    fn definitions(&self) -> Result<impl Iterator<Item = &Definition> + '_, GraphError> {
        Ok(self.as_ref().definitions.iter())
    }

    #[inline]
    fn definition(
        &self,
        kind: DefinitionKind,
        name: &str,
    ) -> Result<Option<&Definition>, GraphError> {
        Ok(self.as_ref().definitions.get(kind, name))
    }

    #[inline]
    fn set_definition(&mut self, definition: Definition) -> Result<(), GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::set_definition(graph, definition),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    #[inline]
    fn set_definitions(&mut self, definitions: Vec<Definition>) -> Result<(), GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::set_definitions(graph, definitions),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    #[inline]
    fn remove_definition(&mut self, kind: DefinitionKind, name: &str) -> Result<bool, GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::remove_definition(graph, kind, name),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    #[inline]
    fn remove_definitions(
        &mut self,
        definitions: &[(DefinitionKind, &str)],
    ) -> Result<usize, GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::remove_definitions(graph, definitions),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    #[inline]
    fn recompress(&mut self, name: &str) -> Result<bool, GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::recompress(graph, name),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    #[inline]
    fn compression_stats(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::CompressionStats>, GraphError> {
        Ok(TraversalGraph::compression_stats(self, name))
    }

    fn estimate_compression(
        &self,
        request: &crate::graph::CompressionEstimateRequest,
    ) -> Result<crate::graph::CompressionEstimate, GraphError> {
        Ok(TraversalGraph::estimate_compression(self, request))
    }

    #[inline]
    fn property_indexes(&self) -> Result<Vec<crate::graph::PropertyIndexInfo>, GraphError> {
        Ok(self.as_ref().property_index_infos())
    }

    #[inline]
    fn vertices_by_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = VertexHandle> + 'a>>, GraphError> {
        Ok(self
            .as_ref()
            .property_index_vertices(label, key, None, range))
    }

    #[inline]
    fn edges_by_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = EdgeHandle> + 'a>>, GraphError> {
        Ok(self.as_ref().property_index_edges(label, key, None, range))
    }

    #[inline]
    fn vertices_by_transformed_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = VertexHandle> + 'a>>, GraphError> {
        Ok(self
            .as_ref()
            .property_index_vertices(label, key, Some(transform), range))
    }

    #[inline]
    fn edges_by_transformed_property_index<'a>(
        &'a self,
        label: Option<&'a str>,
        key: &'a str,
        transform: &crate::graph::PropertyIndexTransform,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<Box<dyn Iterator<Item = EdgeHandle> + 'a>>, GraphError> {
        Ok(self
            .as_ref()
            .property_index_edges(label, key, Some(transform), range))
    }

    #[inline]
    fn count_by_property_index(
        &self,
        element: crate::graph::ElementKind,
        label: Option<&str>,
        key: &str,
        transform: Option<&crate::graph::PropertyIndexTransform>,
        range: &crate::graph::PropertyIndexRange,
    ) -> Result<Option<u64>, GraphError> {
        Ok(self
            .as_ref()
            .property_index_count(element, label, key, transform, range))
    }

    fn unique_index_duplicates(
        &self,
        name: &str,
    ) -> Result<Option<crate::graph::UniqueIndexDuplicates>, GraphError> {
        Ok(self.as_ref().property_index_duplicates(name))
    }

    #[inline]
    fn get_schema(&self) -> Result<Option<GraphSchema>, GraphError> {
        self.as_ref().get_schema()
    }

    #[inline]
    fn declared_property_schema(
        &self,
        kind: GraphNodeType,
        labels: &[CompactString],
        key: &str,
    ) -> Result<Option<PropertySchema>, GraphError> {
        self.as_ref().declared_property_schema(kind, labels, key)
    }

    #[inline]
    fn memory_usage(&self) -> Result<Option<crate::graph::MemoryStats>, GraphError> {
        self.as_ref().memory_usage()
    }

    #[inline]
    fn memory_structure(&self) -> Result<Option<crate::graph::StructureMemory>, GraphError> {
        self.as_ref().memory_structure()
    }

    #[inline]
    fn vertex_layer(&self, node: Self::VertexId) -> Result<Option<LayerOrigin>, GraphError> {
        self.as_ref().vertex_layer(node)
    }

    #[inline]
    fn edge_layer(&self, edge: Self::EdgeId) -> Result<Option<LayerOrigin>, GraphError> {
        self.as_ref().edge_layer(edge)
    }

    #[inline]
    fn layer_diff(&self, request: &LayerDiffRequest) -> Result<LayerDiff, GraphError> {
        self.as_ref().layer_diff(request)
    }

    #[inline]
    fn layer_summary(&self) -> Result<Option<LayerSummary>, GraphError> {
        self.as_ref().layer_summary()
    }

    #[inline]
    fn memory_footprint_bytes(&self) -> Result<Option<u64>, GraphError> {
        self.as_ref().memory_footprint_bytes()
    }

    fn memory_footprint_hint(&self) -> Result<Option<u64>, GraphError> {
        self.as_ref().memory_footprint_hint()
    }

    #[inline]
    fn execution_policy(&self) -> Result<crate::graph::ExecutionPolicy, GraphError> {
        self.as_ref().execution_policy()
    }

    /// Forwarded while this `Arc` is the only owner (the only case in which it can mutate at
    /// all); a shared `Arc` is non-atomic like the trait default.
    #[inline]
    fn begin_unit(&mut self) -> Result<UnitMark, GraphError> {
        Arc::get_mut(self).map_or_else(|| Ok(UnitMark::default()), GraphStorage::begin_unit)
    }

    #[inline]
    fn begin_unit_at(&mut self, started_at: i128) -> Result<UnitMark, GraphError> {
        Arc::get_mut(self).map_or_else(
            || Ok(UnitMark::default()),
            |graph| GraphStorage::begin_unit_at(graph, started_at),
        )
    }

    /// The clock of the shared graph while this handle is the only one (units open only then).
    #[inline]
    fn next_unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        GraphStorage::next_unit_started_at(self.as_ref())
    }

    #[inline]
    fn commit_unit(&mut self, mark: UnitMark) -> Result<(), GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::commit_unit(graph, mark),
            None => Ok(()),
        }
    }

    #[inline]
    fn rollback_unit(&mut self, mark: UnitMark, reason: &RollbackReason) -> Result<(), GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::rollback_unit(graph, mark, reason),
            None => Ok(()),
        }
    }

    #[inline]
    fn unit_changes(&self, mark: UnitMark) -> Result<UnitChanges, GraphError> {
        GraphStorage::unit_changes(self.as_ref(), mark)
    }

    #[inline]
    fn unit_mutation_counts(&self, mark: UnitMark) -> Result<Option<MutationCounts>, GraphError> {
        GraphStorage::unit_mutation_counts(self.as_ref(), mark)
    }

    #[inline]
    fn set_unit_metadata(&mut self, metadata: CommitMetadata) -> Result<(), GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::set_unit_metadata(graph, metadata),
            None => Ok(()),
        }
    }

    /// Forwarded while this `Arc` is the only owner; a shared `Arc` behaves like the trait
    /// default (nothing to undo, [`GraphError::Unsupported`]).
    #[inline]
    fn discard_unit(&mut self, mark: UnitMark) -> Result<ChangeSet, GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::discard_unit(graph, mark),
            None => Err(GraphError::Unsupported {
                operation: DRY_RUN_OPERATION,
            }),
        }
    }

    #[inline]
    fn mark(&mut self, name: &str) -> Result<Mark, GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::mark(graph, name),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    /// The capabilities of [`TraversalGraph`] while this `Arc` is the only owner; a shared
    /// `Arc` cannot mutate at all and claims nothing but the exactness of the index lookups it
    /// reads from the graph.
    #[inline]
    fn capabilities(&self) -> Result<StorageCapabilities, GraphError> {
        if Arc::strong_count(self) == 1 && Arc::weak_count(self) == 0 {
            self.as_ref().capabilities()
        } else {
            Ok(
                StorageCapabilities::none().with_exact_property_index_lookups(
                    self.as_ref().capabilities()?.exact_property_index_lookups,
                ),
            )
        }
    }

    #[inline]
    fn register_commit_hook(
        &mut self,
        hook: Box<dyn crate::graph::CommitHook>,
    ) -> Result<(), GraphError> {
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::register_commit_hook(graph, hook),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }

    /// The shared [`TraversalGraph`]'s clock.
    #[inline]
    fn commit_clock(&self) -> Result<Option<CommitClock>, GraphError> {
        GraphStorage::commit_clock(self.as_ref())
    }

    #[inline]
    fn last_commit_seq(&self) -> Result<u64, GraphError> {
        GraphStorage::last_commit_seq(self.as_ref())
    }

    #[inline]
    fn storage_identity(&self) -> StorageIdentity {
        GraphStorage::storage_identity(self.as_ref())
    }

    fn unit_started_at(&self) -> Result<Option<i128>, GraphError> {
        GraphStorage::unit_started_at(self.as_ref())
    }

    #[inline]
    fn raise_id_sequences(
        &mut self,
        node_sequence: u64,
        edge_sequence: u64,
    ) -> Result<(), GraphError> {
        // Like every other write: only the sole owner can change the graph.
        match Arc::get_mut(self) {
            Some(graph) => GraphStorage::raise_id_sequences(graph, node_sequence, edge_sequence),
            None => Err(GraphError::InvalidElementState {
                reason: "Cannot mutate shared Arc<TraversalGraph>".to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_generic_storage<S: GraphStorage>(storage: &S) {
        assert_eq!(storage.vertex_count().unwrap(), 2);
        assert_eq!(storage.edge_count().unwrap(), 1);

        let v1 = storage
            .get_vertex_by_id("v1")
            .unwrap()
            .expect("v1 should exist");
        let v2 = storage
            .get_vertex_by_id("v2")
            .unwrap()
            .expect("v2 should exist");

        assert_eq!(storage.vertex_label(v1).unwrap(), Some("person"));
        assert_eq!(storage.vertex_label(v2).unwrap(), Some("person"));

        let e1 = storage
            .get_edge_by_id("e1")
            .unwrap()
            .expect("e1 should exist");
        assert_eq!(storage.edge_label(e1).unwrap(), Some("knows"));
        assert_eq!(storage.edge_endpoints(e1).unwrap(), Some((v1, v2)));

        let out_e: Vec<_> = storage.out_edges(v1).unwrap().collect();
        assert_eq!(out_e, vec![e1]);

        let in_e: Vec<_> = storage.in_edges(v2).unwrap().collect();
        assert_eq!(in_e, vec![e1]);
    }

    fn build_test_graph() -> TraversalGraph {
        let mut tg = TraversalGraph::new();
        let v1 = tg
            .insert_vertex(
                Some("v1".into()),
                vec!["person".into()],
                PropertyMap::default(),
            )
            .unwrap();
        let v2 = tg
            .insert_vertex(
                Some("v2".into()),
                vec!["person".into()],
                PropertyMap::default(),
            )
            .unwrap();
        GraphStorage::insert_edge(
            &mut tg,
            Some("e1".into()),
            Some("knows".into()),
            v1,
            v2,
            PropertyMap::default(),
        )
        .unwrap();
        tg
    }

    #[test]
    fn test_traversal_graph_storage() {
        let mut graph = build_test_graph();
        test_generic_storage(&graph);

        let v3 = graph
            .insert_vertex(
                Some("v3".into()),
                vec!["software".into()],
                PropertyMap::default(),
            )
            .unwrap();
        assert_eq!(graph.vertex_count(), 3);
        assert_eq!(graph.vertex_label(v3).unwrap(), Some("software"));
    }

    #[test]
    fn test_ref_traversal_graph_storage() {
        let graph = build_test_graph();
        let ref_graph: &TraversalGraph = &graph;
        test_generic_storage(&ref_graph);
    }

    #[test]
    fn test_arc_traversal_graph_storage() {
        let graph = build_test_graph();
        let arc_graph = Arc::new(graph);
        test_generic_storage(&arc_graph);
    }

    #[test]
    fn test_label_indexing_and_drop_lifecycle() {
        let mut tg = TraversalGraph::new();

        let v1 = tg
            .insert_vertex(
                Some("v1".into()),
                vec!["person".into()],
                PropertyMap::default(),
            )
            .unwrap();
        let v2 = tg
            .insert_vertex(
                Some("v2".into()),
                vec!["person".into()],
                PropertyMap::default(),
            )
            .unwrap();
        let v3 = tg
            .insert_vertex(
                Some("v3".into()),
                vec!["software".into()],
                PropertyMap::default(),
            )
            .unwrap();

        let e1 = tg
            .insert_edge(
                Some("e1".into()),
                Some("knows".into()),
                v1,
                v2,
                PropertyMap::default(),
            )
            .unwrap();
        let e2 = tg
            .insert_edge(
                Some("e2".into()),
                Some("created".into()),
                v1,
                v3,
                PropertyMap::default(),
            )
            .unwrap();

        // Check TraversalGraph direct implementation
        let persons: Vec<_> = GraphStorage::vertices_by_label(&tg, "person")
            .unwrap()
            .collect();
        assert_eq!(persons, vec![v1, v2]);
        let softwares: Vec<_> = GraphStorage::vertices_by_label(&tg, "software")
            .unwrap()
            .collect();
        assert_eq!(softwares, vec![v3]);
        let unknown_v: Vec<_> = GraphStorage::vertices_by_label(&tg, "unknown")
            .unwrap()
            .collect();
        assert!(unknown_v.is_empty());

        let knows_edges: Vec<_> = GraphStorage::edges_by_label(&tg, "knows")
            .unwrap()
            .collect();
        assert_eq!(knows_edges, vec![e1]);
        let created_edges: Vec<_> = GraphStorage::edges_by_label(&tg, "created")
            .unwrap()
            .collect();
        assert_eq!(created_edges, vec![e2]);
        let unknown_e: Vec<_> = GraphStorage::edges_by_label(&tg, "unknown")
            .unwrap()
            .collect();
        assert!(unknown_e.is_empty());

        let stats = tg
            .statistics()
            .unwrap()
            .expect("TraversalGraph keeps statistics");
        assert_eq!(stats.vertex_label_count("person"), 2);
        assert_eq!(stats.vertex_label_count("software"), 1);
        assert_eq!(stats.edge_label_count("knows"), 1);
        assert_eq!(stats.edge_label_count("created"), 1);
        assert_eq!(stats, &GraphStatistics::from_storage(&tg).unwrap());

        // Check forwarding through &TraversalGraph and Box
        {
            let ref_tg: &TraversalGraph = &tg;
            assert_eq!(
                ref_tg
                    .vertices_by_label("person")
                    .unwrap()
                    .collect::<Vec<_>>(),
                vec![v1, v2]
            );
            assert_eq!(
                ref_tg.edges_by_label("knows").unwrap().collect::<Vec<_>>(),
                vec![e1]
            );

            let boxed: Box<&TraversalGraph> = Box::new(ref_tg);
            assert_eq!(
                boxed
                    .vertices_by_label("person")
                    .unwrap()
                    .collect::<Vec<_>>(),
                vec![v1, v2]
            );
            assert_eq!(
                boxed.edges_by_label("knows").unwrap().collect::<Vec<_>>(),
                vec![e1]
            );
        }

        // Test drop edge and label index removal
        tg.drop_edge(e1).unwrap();
        let knows_after_drop: Vec<_> = GraphStorage::edges_by_label(&tg, "knows")
            .unwrap()
            .collect();
        assert!(knows_after_drop.is_empty());
        assert_eq!(
            GraphStorage::edges_by_label(&tg, "created")
                .unwrap()
                .collect::<Vec<_>>(),
            vec![e2]
        );

        // Test drop vertex and label index removal
        tg.drop_vertex(v2).unwrap();
        let persons_after_drop: Vec<_> = GraphStorage::vertices_by_label(&tg, "person")
            .unwrap()
            .collect();
        assert_eq!(persons_after_drop, vec![v1]);

        tg.drop_vertex(v1).unwrap();
        let persons_empty: Vec<_> = GraphStorage::vertices_by_label(&tg, "person")
            .unwrap()
            .collect();
        assert!(persons_empty.is_empty());
    }

    // A mock storage to explicitly test default trait methods
    struct MockStorage {
        tg: TraversalGraph,
    }

    impl GraphStorage for MockStorage {
        type VertexId = VertexHandle;
        type EdgeId = EdgeHandle;

        fn vertex_count(&self) -> Result<usize, GraphError> {
            GraphStorage::vertex_count(&self.tg)
        }
        fn edge_count(&self) -> Result<usize, GraphError> {
            GraphStorage::edge_count(&self.tg)
        }
        fn vertices(&self) -> Result<impl Iterator<Item = VertexHandle> + '_, GraphError> {
            GraphStorage::vertices(&self.tg)
        }
        fn edges(&self) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
            GraphStorage::edges(&self.tg)
        }
        fn get_vertex_by_id(&self, id: &str) -> Result<Option<VertexHandle>, GraphError> {
            GraphStorage::get_vertex_by_id(&self.tg, id)
        }
        fn get_edge_by_id(&self, id: &str) -> Result<Option<EdgeHandle>, GraphError> {
            GraphStorage::get_edge_by_id(&self.tg, id)
        }
        fn out_edges(
            &self,
            node: VertexHandle,
        ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
            GraphStorage::out_edges(&self.tg, node)
        }
        fn in_edges(
            &self,
            node: VertexHandle,
        ) -> Result<impl Iterator<Item = EdgeHandle> + '_, GraphError> {
            GraphStorage::in_edges(&self.tg, node)
        }
        fn vertex_id(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
            self.tg.vertex_id(node)
        }
        fn edge_id(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
            self.tg.edge_id(edge)
        }
        fn vertex_label(&self, node: VertexHandle) -> Result<Option<&str>, GraphError> {
            self.tg.vertex_label(node)
        }
        fn edge_label(&self, edge: EdgeHandle) -> Result<Option<&str>, GraphError> {
            self.tg.edge_label(edge)
        }
        fn vertex_labels(&self, node: VertexHandle) -> Result<&[CompactString], GraphError> {
            self.tg.vertex_labels(node)
        }
        fn vertex_properties(
            &self,
            node: VertexHandle,
        ) -> Result<Option<&PropertyMap>, GraphError> {
            self.tg.vertex_properties(node)
        }
        fn edge_properties(&self, edge: EdgeHandle) -> Result<Option<&PropertyMap>, GraphError> {
            self.tg.edge_properties(edge)
        }
        fn edge_endpoints(
            &self,
            edge: EdgeHandle,
        ) -> Result<Option<(VertexHandle, VertexHandle)>, GraphError> {
            self.tg.edge_endpoints(edge)
        }
        fn insert_vertex(
            &mut self,
            id: Option<CompactString>,
            labels: Vec<CompactString>,
            properties: PropertyMap,
        ) -> Result<VertexHandle, GraphError> {
            self.tg.insert_vertex(id, labels, properties)
        }
        fn add_vertex_label(
            &mut self,
            node: VertexHandle,
            label: CompactString,
        ) -> Result<bool, GraphError> {
            self.tg.add_vertex_label(node, label)
        }
        fn remove_vertex_label(
            &mut self,
            node: VertexHandle,
            label: &str,
        ) -> Result<bool, GraphError> {
            self.tg.remove_vertex_label(node, label)
        }
        fn insert_edge(
            &mut self,
            id: Option<CompactString>,
            label: Option<CompactString>,
            from: VertexHandle,
            to: VertexHandle,
            properties: PropertyMap,
        ) -> Result<EdgeHandle, GraphError> {
            self.tg.insert_edge(id, label, from, to, properties)
        }
        fn set_vertex_property(
            &mut self,
            node: VertexHandle,
            key: CompactString,
            value: ElementProperty,
        ) -> Result<(), GraphError> {
            self.tg.set_vertex_property(node, key, value)
        }
        fn set_edge_property(
            &mut self,
            edge: EdgeHandle,
            key: CompactString,
            value: ElementProperty,
        ) -> Result<(), GraphError> {
            self.tg.set_edge_property(edge, key, value)
        }
        fn drop_vertex(&mut self, node: VertexHandle) -> Result<(), GraphError> {
            self.tg.drop_vertex(node)
        }
        fn drop_vertex_property(
            &mut self,
            prop: &str,
            node: VertexHandle,
        ) -> Result<(), GraphError> {
            self.tg.drop_vertex_property(prop, node)
        }
        fn drop_edge(&mut self, edge: EdgeHandle) -> Result<(), GraphError> {
            self.tg.drop_edge(edge)
        }
        fn drop_edge_property(&mut self, prop: &str, edge: EdgeHandle) -> Result<(), GraphError> {
            self.tg.drop_edge_property(prop, edge)
        }

        /// What it really does: it writes, but keeps the default (no-op) units, so it is
        /// neither atomic nor capturing.
        fn capabilities(&self) -> Result<StorageCapabilities, GraphError> {
            Ok(StorageCapabilities::none().with_writable(true))
        }
    }

    #[test]
    fn mock_storage_defaults_reject_hooks_and_count_no_commits() {
        let mut mock = MockStorage {
            tg: build_test_graph(),
        };
        assert!(mock.capabilities().unwrap().is_consistent());
        assert!(!mock.capabilities().unwrap().atomic);
        struct Nop;
        impl crate::graph::CommitHook for Nop {}
        assert!(matches!(
            mock.register_commit_hook(Box::new(Nop)),
            Err(GraphError::Unsupported { .. })
        ));
        let mark = mock.begin_unit().unwrap();
        mock.insert_vertex(Some("m".into()), vec![], PropertyMap::default())
            .expect("add");
        mock.commit_unit(mark).expect("commit");
        assert_eq!(GraphStorage::last_commit_seq(&mock).unwrap(), 0);
        // The catalog defaults: nothing stored, writes unsupported.
        let query = Definition::query("q", crate::graph::QueryDefinition::new("fn q() { 1 }"));
        assert!(matches!(
            mock.set_definition(query),
            Err(GraphError::Unsupported { .. })
        ));
        assert!(matches!(
            mock.remove_definition(DefinitionKind::QUERY, "q"),
            Err(GraphError::Unsupported { .. })
        ));
        assert_eq!(mock.definitions().unwrap().count(), 0);
        assert!(
            mock.definition(DefinitionKind::QUERY, "q")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn traversal_graph_capabilities_are_consistent() {
        let graph = TraversalGraph::new();
        let caps = GraphStorage::capabilities(&graph).unwrap();
        assert!(caps.atomic && caps.change_capture && caps.writable && !caps.immutable);
        assert!(caps.is_consistent());
        // A view and a shared `Arc` claim nothing but the exactness of the lookups they forward.
        let lookups_only = StorageCapabilities::none().with_exact_property_index_lookups(true);
        assert_eq!(GraphStorage::capabilities(&&graph).unwrap(), lookups_only);
        let shared = Arc::new(TraversalGraph::new());
        assert_eq!(GraphStorage::capabilities(&shared).unwrap(), caps);
        let second = shared.clone();
        assert_eq!(GraphStorage::capabilities(&shared).unwrap(), lookups_only);
        drop(second);
    }

    #[test]
    fn test_default_trait_label_filtering() {
        let tg = build_test_graph();
        let mock = MockStorage { tg };

        // Test default vertices_by_label implementation
        let persons: Vec<_> = mock.vertices_by_label("person").unwrap().collect();
        assert_eq!(persons.len(), 2);

        let unknown: Vec<_> = mock.vertices_by_label("non_existent").unwrap().collect();
        assert!(unknown.is_empty());

        // Test default edges_by_label implementation
        let knows: Vec<_> = mock.edges_by_label("knows").unwrap().collect();
        assert_eq!(knows.len(), 1);

        let unknown_edges: Vec<_> = mock.edges_by_label("non_existent").unwrap().collect();
        assert!(unknown_edges.is_empty());

        // A storage without its own bookkeeping reports no statistics; they can be computed.
        assert!(mock.statistics().unwrap().is_none());
        let stats = GraphStatistics::from_storage(&mock).unwrap();
        assert_eq!(stats.vertex_label_count("person"), 2);
        assert_eq!(stats.edge_label_count("knows"), 1);
    }

    /// A storage that reports no memory figures (the `memory_usage` default) still shrinks
    /// through `Graph::shrink_to_fit`; the report says nothing was measured instead of
    /// inventing numbers.
    #[test]
    fn shrink_to_fit_on_a_storage_without_memory_figures_measures_nothing() {
        let graph = crate::graph::Graph::new(MockStorage {
            tg: build_test_graph(),
        });
        let report = graph.shrink_to_fit().unwrap();
        assert_eq!(report.before_bytes, None);
        assert_eq!(report.after_bytes, None);
        assert_eq!(report.released_bytes(), None);
        assert_eq!(GraphStorage::vertex_count(&*graph.read()).unwrap(), 2);
    }

    /// A schema with a vector rule needs change capture (the rule pass walks the unit's undo
    /// log): a storage without it refuses the rule, not the schema's other parts.
    #[test]
    fn a_storage_without_change_capture_refuses_rules() {
        let mut mock = MockStorage {
            tg: TraversalGraph::new(),
        };
        assert!(!mock.capabilities().unwrap().change_capture);
        let schema = GraphSchema::from_json(
            r#"{"vertices": {"doc": {"schema": {"type": "object", "properties": {
                "text": {"type": "string"},
                "emb": {"type": "array", "format": "vector", "embedder": "hash-ngram/1",
                        "from": "text"}}}}}}"#,
        )
        .unwrap();
        let err = crate::GraphTraversalSource::new(&mut mock)
            .set_schema(schema)
            .unwrap_err();
        assert!(
            err.to_string().contains("does not support vector rules"),
            "{err}"
        );
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn test_send_sync_bounds() {
        assert_send_sync::<TraversalGraph>();
        assert_send_sync::<Arc<TraversalGraph>>();
    }
}
