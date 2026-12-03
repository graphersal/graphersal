"""Type stubs of the `graphersal` extension module (Python bindings of the Graphersal graph
traversal engine). Shipped in the wheel by maturin together with a `py.typed` marker.
"""

import datetime
import os
import uuid
from typing import Any, Callable, Dict, List, Literal, Mapping, Optional, Sequence, Tuple, Union

__all__ = [
    "Graph",
    "AccessPolicy",
    "DryRunResult",
    "Store",
    "Vertex",
    "Edge",
    "Interval",
    "Vector",
    "GraphersalError",
    "PermissionDeniedError",
    "CommitRejectedError",
    "ReturnedClosureError",
    "VectorFillWarning",
    "set_memory_limit",
    "memory_limit",
]

#: A value a script parameter may take (a ``Vertex``/``Edge`` by its id and label). The date and
#: time values map to the engine's ``datetime`` (an aware ``datetime.datetime``),
#: ``localdatetime`` (a naive one), ``date``, ``time`` (a naive ``datetime.time``), ``offsettime``
#: (a ``datetime.time`` with a ``datetime.timezone``) and
#: ``duration`` (a ``timedelta`` or an ``Interval``); a ``pandas.Timestamp`` / ``pandas.Timedelta``
#: (subclasses of ``datetime`` / ``timedelta``) passes with its nanoseconds. A one-dimensional
#: ``float32``/``float64`` buffer (a ``numpy.ndarray``) is accepted as an f32 ``Vector`` too.
#: A ``list`` or ``tuple`` is an array and a ``dict`` with ``str`` keys a map, nested to any depth
#: up to the script's ``max_value_depth`` (``set_limits``); anything else (a ``set``,
#: ``frozenset``, ``bytes``, a ``dict`` key that is not a ``str``, another object) raises
#: ``GraphersalError`` naming its full path, such as ``params['rows'][3]['x']``.
#:
#: A returned value with digits below the microsecond is a ``pandas.Timestamp`` (a ``datetime`` or
#: ``localdatetime``) or ``pandas.Timedelta`` (a ``duration`` without months within an int64 of
#: nanoseconds, else an ``Interval``) and needs the extra ``graphersal[pandas]`` (else
#: ``ImportError``); a ``time`` or ``offsettime`` with such digits raises ``ValueError``.
_ParamValue = Union[
    int,
    float,
    str,
    bool,
    None,
    uuid.UUID,
    datetime.datetime,
    datetime.date,
    datetime.time,
    datetime.timedelta,
    "Interval",
    "Vector",
    "Vertex",
    "Edge",
    List["_ParamValue"],
    Tuple["_ParamValue", ...],
    Dict[str, "_ParamValue"],
]

class Interval:
    """A ``duration`` with months (PostgreSQL ``interval``), which ``datetime.timedelta`` cannot
    hold because a month has no fixed length. A query returns a duration without months as a
    ``timedelta`` (a ``pandas.Timedelta`` with nanoseconds), and one with months, or one longer
    than those hold, as an ``Interval``; all are accepted as parameters.
    Immutable; equal when all three fields are equal (``Interval("P1M") != Interval(0, 30)``, as
    in the engine). ``repr`` is ``Interval('P1Y2M')``, ``str`` the ISO 8601 text."""

    def __init__(self, months: Union[int, str], days: int = 0, micros: int = 0) -> None:
        """``Interval(months, days=0, micros=0)`` (int32 months and days, int64 microseconds) or
        ``Interval("P1Y2M3DT4H")`` from ISO 8601 text (up to nine fraction digits)."""
    @property
    def months(self) -> int:
        """The months (a year is 12)."""
    @property
    def days(self) -> int:
        """The days (a day is not always 24 hours in a time zone)."""
    @property
    def micros(self) -> int:
        """The time part in microseconds, exact over the whole range (up to an int64 of
        seconds, beyond an int64 of microseconds). ``ValueError`` when the time part has digits
        below the microsecond (read ``nanos``): never cut."""
    @property
    def nanos(self) -> int:
        """The time part in nanoseconds, exact over the whole range."""
    def to_iso(self) -> str:
        """The ISO 8601 text (``P1Y2M3DT4H``), the engine's canonical form."""
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class Vector:
    """A vector (an embedding): a fixed-length list of numbers stored as one value, with the
    element kind ``"f32"`` (default), ``"f16"``, ``"i8"`` (symmetric scalar quantization: one
    code per component and one scale per vector) or ``"bit"`` (one sign bit per component). A
    vector property read back is a ``Vector``; a ``Vector`` passed as a parameter is a vector in
    the script (``g.v().has("emb", q)``). Immutable; equal when element, dimension and
    components are equal. Embeddings are computed outside the engine (book page "Vectors")."""

    def __init__(self, values: Any, element: Literal["f32", "f16", "i8", "bit"] = "f32") -> None:
        """``Vector(values, element="f32")``: ``values`` is a list (or tuple) of numbers or any
        one-dimensional ``float32``/``float64`` buffer (a ``numpy.ndarray``, ``array.array``),
        read without a ``numpy`` dependency. Another element quantizes the values. A NaN, an
        infinity, an empty list or more than 65536 components raise ``ValueError``."""
    @property
    def element(self) -> str:
        """The element kind: ``"f32"``, ``"f16"``, ``"i8"`` or ``"bit"``."""
    @property
    def dimension(self) -> int:
        """The number of components (also ``len(v)``)."""
    def tolist(self) -> list[float]:
        """The components as floats (dequantized: an ``i8`` component is ``code * scale``, a
        ``bit`` one ``1.0`` or ``-1.0``); ``numpy.array(v.tolist(), dtype="float32")`` gives an
        array."""
    def quantize(self, element: Literal["f32", "f16", "i8", "bit"]) -> "Vector":
        """This vector in another element kind (``quantize("f32")`` dequantizes)."""
    def __len__(self) -> int: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class Vertex:
    """A vertex a query returned (detached: id, labels and a snapshot of its properties), like
    gremlin-python's ``Vertex``. ``id``, ``label`` and ``labels`` are the vertex's own;
    ``properties`` and ``v["name"]`` are its properties only, so a property named ``label`` is
    ``v["label"]`` and never hides ``v.label``. Equal to (and hashed like) another vertex of the
    same id; ``repr`` is ``v[1]``. Can be passed back as a parameter (``g.V(v)``)."""

    @property
    def id(self) -> str: ...
    @property
    def label(self) -> Optional[str]:
        """The primary label, ``None`` for a vertex without a label."""
    @property
    def labels(self) -> list[str]:
        """The full label set, primary label first."""
    @property
    def properties(self) -> dict[str, Any]:
        """The properties (never the id or the label)."""
    def __getitem__(self, key: str) -> Any:
        """The property ``key``; ``KeyError`` when the vertex has none of that name."""
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class Edge:
    """An edge a query returned (detached: id, label, endpoints and a snapshot of its
    properties), like gremlin-python's ``Edge``. ``out_v``/``in_v`` are vertices without
    properties; ``properties`` and ``e["weight"]`` are the edge's properties only. Equal to (and
    hashed like) another edge of the same id; ``repr`` is ``e[0][1-knows->2]``."""

    @property
    def id(self) -> str: ...
    @property
    def label(self) -> Optional[str]:
        """The edge's label, ``None`` for an edge without a label."""
    @property
    def out_v(self) -> Vertex:
        """The outgoing vertex (id and label only)."""
    @property
    def in_v(self) -> Vertex:
        """The incoming vertex (id and label only)."""
    @property
    def properties(self) -> dict[str, Any]:
        """The properties (never the id, the label or the endpoints)."""
    def __getitem__(self, key: str) -> Any:
        """The property ``key``; ``KeyError`` when the edge has none of that name."""
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

#: The name of an action kind of an ``AccessPolicy`` rule (``"*"``: every one).
_Action = Literal["read", "create", "update", "delete", "execute", "custom", "*"]

#: The name of a resource kind of an ``AccessPolicy`` rule (``"*"``: every one).
_Resource = Literal["data", "schema", "file", "option", "definition", "custom", "embedder", "journal", "*"]

def set_memory_limit(
    limit: Union[int, Literal["auto", "none"]], *, headroom: Optional[int] = None
) -> None:
    """Sets the PROCESS memory ceiling (``memory.limit``): one setting for every graph of this
    Python process, on by default. ``limit``: a positive number of bytes, ``"auto"`` (the
    default: the cgroup memory limit minus ``headroom`` bytes, default a tenth of the limit, at
    least 64 MiB; else 80 % of the physical memory) or ``"none"`` (no ceiling). A query, import
    or write that would take the process's live Rust heap over it raises ``GraphersalError`` and
    is rolled back. Python objects are not counted: leave room for them. A bad value raises
    ``ValueError``/``TypeError``."""

def memory_limit() -> Dict[str, Any]:
    """The process memory ceiling in effect: ``{"bytes": int | None, "source": "configured" |
    "cgroup" | "physical" | "wasm" | "none" | "unknown", "setting": "auto" | "none" | "<bytes>",
    "headroom": int | None}``."""

class GraphersalError(Exception):
    """Raised for any script/engine error: parse errors, traversal failures, GraphSON/GraphML import
    errors. Subclasses name the failures a caller handles on purpose."""

    #: The engine's guidance text for this error, or ``None`` when it has none.
    help: Optional[str]
    #: Why a ``Store`` operation was refused (``"name_taken"``, ``"backup_running"``,
    #: ``"closed"``, ...: the names of ``graphersal::persist::StoreFailure``), or ``None`` for
    #: every other error.
    cause: Optional[str]

class PermissionDeniedError(GraphersalError):
    """A script made a request (an action on a resource) its ``policy`` does not allow, or
    used a file path outside the policy's file root. The denied traversal did not run."""

class CommitRejectedError(GraphersalError):
    """A commit hook of the graph vetoed the commit; everything the unit changed was rolled
    back. Only raised for graphs whose hooks were registered on the Rust side."""

class VectorFillWarning(UserWarning):
    """Issued by ``Graph.set_schema`` / ``Graph.patch_schema`` before a schema change that fills
    vectors (a vector rule added or changed): the elements, the model, the time, and that the
    whole database is locked while it runs. ``warnings.simplefilter("error",
    VectorFillWarning)`` stops such a change before anything is applied."""

class ReturnedClosureError(GraphersalError):
    """A script run as one unit (``atomic=True``, ``Graph.dry_run``) returned a closure or
    function pointer. Everything the script changed was rolled back."""

class AccessPolicy:
    """Which actions a script may perform on which kinds of resource, plus an optional file
    root that confines file access to one directory. Immutable and hashable;
    ``allow``/``deny``/``with_file_root`` return a new value. ``"*"`` stands for every action
    or every resource."""

    def __init__(
        self,
        *rules: tuple[_Action, _Resource],
        file_root: Union[str, os.PathLike[str], None] = None,
    ) -> None:
        """Allows exactly ``rules`` (``(action, resource)`` tuples); ``file_root`` confines
        file access to that directory (it does not allow file access by itself). An unknown
        name raises ``ValueError``."""
    @staticmethod
    def allow_all() -> AccessPolicy:
        """Every request, no file root: what ``Graph.execute`` uses without ``policy``."""
    @staticmethod
    def deny_all() -> AccessPolicy:
        """Nothing allowed: a script can only compute with its own values."""
    @staticmethod
    def read_only() -> AccessPolicy:
        """``"read"`` on ``"data"``, ``"schema"`` and ``"definition"``, ``"execute"`` on
        ``"definition"`` (calling a saved query) and on ``"embedder"`` (running an embedder)."""
    def allow(self, action: _Action, resource: _Resource) -> AccessPolicy:
        """A copy that also allows ``action`` on ``resource``."""
    def deny(self, action: _Action, resource: _Resource) -> AccessPolicy:
        """A copy that no longer allows ``action`` on ``resource``."""
    def with_file_root(self, path: Union[str, os.PathLike[str], None]) -> AccessPolicy:
        """A copy whose file access is confined to the directory ``path`` (``None`` removes
        the root). Relative script paths resolve under it; paths leaving it are denied."""
    def allows(self, action: _Action, resource: _Resource) -> bool:
        """Whether ``action`` on ``resource`` is allowed."""
    @property
    def rules(self) -> frozenset[tuple[str, str]]:
        """The allowed ``(action, resource)`` pairs."""
    @property
    def file_root(self) -> Optional[str]:
        """The file root, or ``None``."""
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class Graph:
    """A Graphersal graph. Scripts in the project's Gremlin dialect run against it through
    ``execute``/``query`` (and ``dry_run`` to preview their changes); results come back as
    native Python values."""

    def __init__(self) -> None:
        """A new, empty graph. Its scripts embed with the built-in ``"hash-ngram/1"``;
        embedding models serve a graph only from its database (a ``Store``:
        ``store.import_model``; a ``.gsnap`` that carries them: ``Graph.load``).

        The process memory ceiling is not a keyword of a graph: it is one setting of the whole
        process, ``set_memory_limit``."""
    @staticmethod
    def tinkerpop_modern() -> Graph:
        """The standard TinkerPop "modern" toy graph (6 vertices, 6 edges)."""
    @staticmethod
    def from_graphml(
        path: str,
        *,
        schema: Union[Mapping[str, Any], str, None] = None,
        mode: Optional[Literal["none", "open", "closed"]] = None,
    ) -> Graph:
        """Loads a graph from a GraphML file (see also ``from_graphson``). GraphML carries no
        schema: ``schema`` (a mapping or JSON text in the schema format; ``mode`` replaces its
        own mode) is set on the new graph first, then the file is imported as one unit, so
        declared ``uuid``/``array``/``object`` properties come back typed and in
        ``open``/``closed`` a violation fails the load. ``mode`` without ``schema`` raises
        ``ValueError``."""
    @staticmethod
    def from_graphson(
        path: str,
        *,
        schema: Union[Mapping[str, Any], str, None] = None,
        mode: Optional[Literal["none", "open", "closed"]] = None,
    ) -> Graph:
        """Loads a graph from a GraphSON 3.0 file (one vertex per line, TinkerPop's default, or
        one ``{"vertices": [...]}`` document; 2.0 and untyped 1.0 read too). Skipped data
        (dates, types Graphersal cannot hold, edges to missing vertices) is reported in one
        ``UserWarning``. ``schema``/``mode`` as in ``from_graphml``."""
    def import_graphml(self, path: str) -> None:
        """Imports a GraphML file into this live graph as one unit (all or nothing); the stored
        schema restores declared ``uuid``/``array``/``object`` properties."""
    def import_graphson(self, path: str) -> None:
        """Imports a GraphSON file into this live graph as one unit (all or nothing); skipped
        data is reported in one ``UserWarning``."""
    def export_graphson(self, path: str) -> None:
        """Writes this graph out as GraphSON 3.0 (line form, typed values), which TinkerGraph's
        ``g.io(path).read()`` loads. The file carries no schema."""
    def export_graphml(self, path: str) -> None:
        """Writes this graph out as GraphML. GraphML carries no schema: save it separately and
        set it on the target before importing to restore declared types (uuid, array, object)."""
    def save(self, path: str, *, name: Optional[str] = None) -> dict[str, Any]:
        """Writes this graph as a packed snapshot (lossless binary, ``.gsnap``): data, schema,
        lineage id, commit position, auto-id sequences and the embedding models it serves. The
        file is replaced only when the write has finished, so ``path`` may be the file the graph
        was loaded from. Returns ``{"commit_seq", "vertex_count", "edge_count",
        "blobs_not_carried"}`` (the model blobs the graph does not hold)."""
    @staticmethod
    def load(path: str) -> Graph:
        """Reads a packed snapshot (``save``, ``Store.export``; no schema validation; damage
        raises ``GraphersalError``). A snapshot whose size estimate exceeds the process memory
        ceiling (``set_memory_limit``) is refused before any element is read. The embedding
        models the file carries serve the graph (kept in memory; a Graphersal 0.4.0 file's
        converted in memory); what an earlier release left that this version does not keep
        current is one ``UserWarning`` per note."""
    def start_journal(
        self, path: str, *, durability: Union[Literal["every_commit", "os"], float, None] = None
    ) -> None:
        """Attaches a journal (write-ahead log) writing to a new file at ``path``: every commit
        is written (and fsynced per ``durability``) before it becomes final; a failed write rolls
        it back. Save a snapshot at the same position first so ``recover`` has a base."""
    def mark(self, name: str) -> dict[str, Any]:
        """Sets a named mark in the graph's journal at the current position; returns
        ``{"name", "commit_seq", "time"}``. Needs a journal; names are unique per journal."""
    @staticmethod
    def recover(
        snapshot: Optional[str],
        journals: list[str],
        *,
        commit_seq: Optional[int] = None,
        time: Optional[int] = None,
        mark: Optional[str] = None,
    ) -> tuple[Graph, dict[str, Any]]:
        """Loads ``snapshot`` (or an empty graph) and replays ``journals`` up to the end or the
        one given target; returns ``(graph, report)``. The graph has no journal attached."""
    def set_limits(
        self,
        *,
        max_operations: Optional[int] = None,
        max_string_size: Optional[int] = None,
        max_array_size: Optional[int] = None,
        max_map_size: Optional[int] = None,
        max_value_depth: Optional[int] = None,
        max_materialized_bytes: Optional[int] = None,
        unlimited: bool = False,
    ) -> None:
        """Changes the resource limits of the scripts this graph runs (``0`` = unlimited;
        ``max_value_depth``, the deepest nesting of lists and maps in one value, is never
        unlimited: ``0`` means its default, 128). ``max_materialized_bytes`` is the default of
        the per-query memory limit ``traversal.max_materialized_bytes`` of every traversal these
        scripts run (``None``: the library default, 1 GiB); a query's own ``g.with(..)``
        overrides it."""

    def limits(self) -> Dict[str, Optional[int]]:
        """The limits ``set_limits`` set, under its keyword names (``0`` = unlimited;
        ``max_materialized_bytes`` is ``None`` while the library default applies)."""
        ...
    def journal(
        self,
        *,
        after: Optional[int] = None,
        before: Optional[int] = None,
        newest_first: bool = False,
        since: Union[int, datetime.datetime, str, None] = None,
        until: Union[int, datetime.datetime, str, None] = None,
        level: Optional[Literal["error", "warn", "notice", "info"]] = None,
        source: Optional[str] = None,
        kind: Optional[str] = None,
        op: Optional[int] = None,
        origin: Optional[str] = None,
        limit: Optional[int] = None,
        policy: Optional[AccessPolicy] = None,
    ) -> dict[str, Any]:
        """One page of the graph's system journal, oldest first: ``{"records", "next_after",
        "truncated", "more", "notes"}``. Each record has the keys of ``graphersal store journal
        --json``: ``seq``, ``origin`` (``{"id", "name"}``), ``origin_seq``, ``time``
        (microseconds since the Unix epoch), ``level``, ``source``, ``kind``, ``message``,
        ``fields`` and, when set, ``op``, ``parent``, ``commit``, ``principal``. A graph without
        a store keeps its newest records in memory; a Store's graph reads the store's journal.
        ``after`` is the cursor (the previous page's ``next_after``); ``newest_first=True``
        answers the newest matching records, newest first, with ``next_before`` (pass it as
        ``before`` for the next older page; ``more``: older ones exist); ``since`` (at or after) and
        ``until`` (before) take microseconds, an aware ``datetime`` or an ISO 8601 text with a
        zone; ``level`` keeps that level and the more severe ones; ``source`` matches a source
        and the ones below it; ``limit`` defaults to 1000 (at most 10000). ``policy`` must allow
        ``("read", "journal")``, else ``PermissionDeniedError``."""
    def get_schema(self, *, policy: Optional[AccessPolicy] = None) -> Optional[dict[str, Any]]:
        """The stored schema (the schema format as a ``dict``), or ``None`` without one. Never
        inferred."""
    def set_schema(
        self,
        schema: Union[Mapping[str, Any], str],
        mode: Optional[Literal["none", "open", "closed"]] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> None:
        """Replaces the stored schema (a ``dict`` or JSON text in the schema format); ``mode``
        replaces the schema's own mode, so ``graph.set_schema(graph.infer_schema(),
        mode="closed")`` freezes the structure the graph has. Existing data is validated first;
        on violations nothing changes and ``GraphersalError`` carries the report. ``{}`` removes
        the schema. A schema that fills vectors (a vector rule, ``"from"`` on a vector property,
        added or changed) issues ``VectorFillWarning`` with the preview's text first: the whole
        database is locked while the fill runs."""
    def patch_schema(
        self, patch: Union[Mapping[str, Any], str], *, policy: Optional[AccessPolicy] = None
    ) -> dict[str, Any]:
        """Applies a JSON Merge Patch (RFC 7396) to the stored schema and stores the result
        like ``set_schema`` (``VectorFillWarning`` before a vector fill); returns the new
        schema."""
    def validate_schema(
        self,
        schema: Union[Mapping[str, Any], str],
        mode: Optional[Literal["none", "open", "closed"]] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> dict[str, Any]:
        """A dry run of ``set_schema(schema, mode)``: ``{"violations": {...}, "diff": [...],
        "compatible": bool}``. Nothing is applied."""
    def validate_schema_patch(
        self, patch: Union[Mapping[str, Any], str], *, policy: Optional[AccessPolicy] = None
    ) -> dict[str, Any]:
        """``validate_schema`` of the stored schema patched with ``patch``."""
    def infer_schema(self, *, policy: Optional[AccessPolicy] = None) -> dict[str, Any]:
        """The schema the data satisfies (mode ``"none"``); stores nothing."""
    def diff_schema(
        self, schema: Union[Mapping[str, Any], str], *, policy: Optional[AccessPolicy] = None
    ) -> dict[str, Any]:
        """``{"changes": [...], "compatible": bool}`` from the stored schema to ``schema``."""
    def queries(
        self, folder: Optional[str] = None, *, policy: Optional[AccessPolicy] = None
    ) -> list[dict[str, Any]]:
        """The saved queries (in ``folder`` and below it): ``name``, ``folder``,
        ``description``, ``params``, ``status`` and ``error``, ``writes``, ``effects`` and
        ``denied_writes`` (an effect ``{"action", "element", "label", "text"}``), ``language``
        (``"rhai"`` or ``"gql"``) and ``dialect`` each."""
    def get_query(
        self, name: str, *, policy: Optional[AccessPolicy] = None
    ) -> Optional[dict[str, Any]]:
        """The saved query ``name`` with its ``body``, ``dialect`` and ``meta``, or ``None``."""
    def define_query(
        self, spec: Mapping[str, Any], *, policy: Optional[AccessPolicy] = None
    ) -> None:
        """Stores (or replaces) a saved query: ``{"name", "body", "language"?, "folder"?,
        "description"?, "params"?, "meta"?}`` as for the DSL's ``g.define_query``; with
        ``"language": "gql"`` the body is one plain GQL query whose ``$name`` parameters are
        exactly the declared ones (``"rhai"``, the default: one Rhai function). ``"params"``
        may also be the list ``get_query`` returns, so a stored definition can be changed and
        given back."""
    def drop_query(self, name: str, *, policy: Optional[AccessPolicy] = None) -> bool:
        """Removes the saved query; ``False`` when there is none."""
    def define_compression(
        self,
        name: str,
        label: str,
        path: str,
        element: str = "vertex",
        min_bytes: Optional[int] = None,
        dictionary: Optional[bool] = None,
        codec: Optional[str] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> None:
        """Stores (or replaces) a compression rule: strings of ``element``s labelled ``label``
        at ``path`` are kept compressed in memory (``codec="lz4"``, default: ``min_bytes`` 256,
        a dictionary) or stored once per distinct value (``codec="dedup"``: ``min_bytes`` 0,
        no dictionary; on a top-level key every value type) and read plain."""
    def define_compressions(
        self, rules: list[dict[str, Any]], *, policy: Optional[AccessPolicy] = None
    ) -> int:
        """Stores every compression rule of ``rules`` in ONE commit and re-encodes their labels
        in one pass; each rule is ``define_compression``'s keys, or ``paths`` (a list) instead
        of ``name`` and ``path`` for one rule per path named ``<label>_<path>``. All or nothing.
        Returns the number of rules stored."""
    def advise(
        self, *, everything: bool = False, policy: Optional[AccessPolicy] = None
    ) -> dict[str, Any]:
        """The storage advisor's recommendations (with ``groups`` per kind and codec);
        changes nothing."""
    def apply_recommendations(
        self,
        ids: list[str],
        *,
        everything: bool = False,
        policy: Optional[AccessPolicy] = None,
    ) -> list[dict[str, Any]]:
        """Applies the recommendations ``ids`` of the advice in ONE commit, all or nothing;
        returns the applied ones (``id``, ``kind``, ``title``, ``memory_bytes``)."""
    def compressions(self, *, policy: Optional[AccessPolicy] = None) -> list[dict[str, Any]]:
        """The compression rules with their current stats; ``served`` is ``False`` (with a
        ``reason``) for a rule this version keeps but does not apply."""
    def drop_compression(self, name: str, *, policy: Optional[AccessPolicy] = None) -> bool:
        """Removes the compression rule and decompresses its values; ``False`` when there is
        none."""
    def drop_compressions(
        self, names: list[str], *, policy: Optional[AccessPolicy] = None
    ) -> int:
        """Removes every compression rule of ``names`` in ONE commit and decompresses their
        values in ONE pass; a name not stored is skipped. Returns the number removed."""
    def recompress(self, name: str, *, policy: Optional[AccessPolicy] = None) -> None:
        """Rebuilds the rule's dictionary from the current values and re-encodes them."""
    def memory_report(
        self,
        *,
        sample_every: Optional[int] = None,
        max_elements: Optional[int] = None,
        max_rows: Optional[int] = None,
        max_labels: Optional[int] = None,
        limit: Optional[int] = None,
        scope: Optional[str] = None,
        policy: Optional[AccessPolicy] = None,
    ) -> dict[str, Any]:
        """Where the graph's memory goes per label and top-level property (rows, labels,
        shapes, indexes, compression rules, structure) and where the process memory goes
        (``components``, ``attributed_bytes``, ``unattributed_bytes``); changes nothing. ``max_elements`` /
        ``sample_every`` sample; ``limit`` keeps the property rows and the label rows with the
        most bytes (default 500), ``max_rows`` / ``max_labels`` one list each; the rows left
        out are counted with their bytes (``rows_omitted``, ``labels_omitted``, ...).
        ``scope`` is ``"all"`` (default) or ``"delta"``: a layered graph's own elements only,
        its base as ``shared_bytes`` (the whole graph for any other graph)."""
    def layer_diff(
        self,
        *,
        kinds: Union[str, list[str], None] = None,
        labels: Union[str, list[str], None] = None,
        limit: Optional[int] = None,
        policy: Optional[AccessPolicy] = None,
    ) -> dict[str, Any]:
        """What a layered graph changed against its frozen base, like the DSL's
        ``g.layer_diff(#{kinds, labels, limit})``: a ``dict`` with ``added``, ``removed``,
        ``modified`` (changed properties as ``{base, layer}``) and ``truncated``, in that
        order. ``kinds`` is ``"vertex"``, ``"edge"`` or a list of them, ``labels`` a label or a
        list, ``limit`` a positive number of entries. A graph without layers answers an empty
        diff (and ``layer()`` answers ``"base"`` in its queries)."""
    def shrink_to_fit(self, *, policy: Optional[AccessPolicy] = None) -> dict[str, Any]:
        """Releases the spare capacity a graph built by write queries keeps (slots and index
        room past the data; a loaded graph has none). Returns ``measured``, ``before_bytes``,
        ``after_bytes`` and ``released_bytes`` (the ``memory_usage()`` total before and after;
        ``None`` with ``measured`` false when the storage reports no figures). Changes no data,
        commits nothing; vacant slots of removed elements stay. ``policy`` is asked for
        ``Update`` on ``Data``."""
    def estimate_compression(
        self,
        label: str,
        path: str,
        element: str = "vertex",
        min_bytes: Optional[int] = None,
        dictionary: Optional[bool] = None,
        codec: Optional[Union[str, list[str]]] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> dict[str, Any]:
        """What compression rules for ``element``s labelled ``label`` at ``path`` would hold
        over the current values (candidates, best, current rule, warnings); changes nothing."""
    def create_index(
        self,
        label: Optional[str],
        key: str,
        element: str = "vertex",
        name: Optional[str] = None,
        type: str = "memory-ordered",
        *,
        transform: Union[str, list[str], None] = None,
        unique: bool = False,
        policy: Optional[AccessPolicy] = None,
    ) -> None:
        """Declares (or replaces) a property index: the ``element``s labelled ``label``
        (``None``: a label-less index of every element of the kind, which also serves
        ``g.v().has(key, ..)`` without a label; ``label`` is ``None`` in ``indexes()``),
        ordered by their top-level property ``key`` (name: ``<label>_<key>`` by default,
        ``<key>`` label-less, with
        ``_to_lower``, ``_each`` or ``_each_to_lower`` appended for that transform) in an
        index of ``type`` (``"memory-ordered"``, the only type this version knows).
        ``transform="to_lower"`` indexes the lowered text of string values for
        ``has(key, __.to_lower().is(..))``; ``transform="each"`` every element of an array
        value for ``has(key, __.unfold().is(..))``; a chain is a list applied in order,
        ``transform=["each", "to_lower"]``. ``unique=True`` makes it a unique constraint (a
        write repeating a value fails; ``null`` is exempt; refused over data that already
        repeats a value, and with ``each``). An unknown type or transform, a chain in another
        order, or a key the schema declares as values the index cannot hold, is refused."""
    def indexes(self, *, policy: Optional[AccessPolicy] = None) -> list[dict[str, Any]]:
        """The property indexes with their type, transform, ``unique``, whether they are served
        (``reason`` when not) and their current stats."""
    def drop_index(self, name: str, *, policy: Optional[AccessPolicy] = None) -> bool:
        """Drops the property index; ``False`` when there is none."""
    def embedders(self) -> list[dict[str, Any]]:
        """This graph's embedders, the default first: the built-in ``"hash-ngram/1"`` and the
        embedding models of its database (named by their repository); ``name``, ``model``,
        ``dimension``, ``element``, ``metric``, ``max_batch``, ``deterministic``, ``local``,
        ``default``."""
    def call_query(
        self,
        name: str,
        params: Optional[Mapping[str, _ParamValue]] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> Any:
        """Calls the saved query ``name`` with named arguments (``g.query(name, #{..})``) and
        returns its result like ``execute``. The arguments follow ``execute``'s parameter rules
        (lists, tuples and dicts too). A query whose body writes data (``writes`` in
        ``queries()``) changes only its inferred ``effects``, as one transaction; a query
        written in GQL returns its rows as ``dict``s like ``g.gql()``."""
    def execute(
        self,
        script: str,
        params: Optional[Mapping[str, _ParamValue]] = None,
        *,
        atomic: bool = False,
        policy: Optional[AccessPolicy] = None,
    ) -> Any:
        """Evaluates ``script`` and returns its result as native Python values.

        ``atomic=False``: every traversal is its own unit (a failing one rolls back only
        itself). ``atomic=True``: the whole script is one unit (a failing script leaves
        nothing behind). ``policy=None`` allows everything (a Python program is a trusted local
        host)."""
    def query(
        self,
        script: str,
        params: Optional[Mapping[str, _ParamValue]] = None,
        *,
        atomic: bool = False,
        policy: Optional[AccessPolicy] = None,
    ) -> Any:
        """Identical to ``execute``; a read-oriented alias (it does not restrict the script by
        itself: pass ``policy=AccessPolicy.read_only()`` for that)."""
    def gql(
        self,
        query: str,
        params: Optional[Mapping[str, _ParamValue]] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> List[Dict[str, Any]]:
        """Runs the GQL query ``query`` with ``params`` bound to its ``$name`` references and
        returns its rows as a list of dicts (column name -> value), like
        ``execute('g.gql(query, #{..}).to_list()')``. The values are data, never query text: no
        script or GQL text is built from them. ``params`` follows ``execute``'s parameter rules.
        A writing query is one unit; ``policy=AccessPolicy.read_only()`` refuses a write before
        anything is written. The parse and plan are cached per thread by the query text."""
    def run_saved_query(
        self,
        name: str,
        params: Optional[Mapping[str, _ParamValue]] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> Any:
        """Calls the saved query ``name`` (Rhai or GQL) with ``params`` as typed named
        arguments, without building any script text, and returns its result like ``execute``
        (a GQL query's rows as dicts). The arguments are checked against the parameter schemas
        (defaults fill the omitted ones); an unknown query, an unknown or missing argument or a
        refused value raises ``GraphersalError``. A query that writes data changes only its
        inferred ``effects``, as one transaction; ``policy`` must allow ``("execute",
        "definition")`` and every effect."""
    def dry_run(
        self,
        script: str,
        params: Optional[Mapping[str, _ParamValue]] = None,
        *,
        policy: Optional[AccessPolicy] = None,
    ) -> DryRunResult:
        """Runs ``script`` as one unit and always rolls it back. Returns a ``DryRunResult``:
        ``.result`` is what ``execute`` would have returned, ``.changes`` the would-be changes
        as plain data (``{"commit_seq": 0, "committed_at": 0, "node_sequence": ..,
        "edge_sequence": .., "mutations": [{"op": ..., ...}, ...]}``, uuids tagged as
        ``{"@type": "g:UUID", "@value": "..."}``; ``commit_seq``/``committed_at`` are ``0``,
        never committed; the sequences are the auto-id sequences after the run). The graph is
        left as it was and no commit hook runs. A returned closure raises ``ReturnedClosureError``."""

class DryRunResult:
    """What ``Graph.dry_run`` returns. Immutable; more fields may be added later."""

    @property
    def result(self) -> Any:
        """What ``execute`` would have returned, as native Python values."""
    @property
    def changes(self) -> dict[str, Any]:
        """The would-be change set as plain data: ``{"commit_seq": 0, "committed_at": 0,
        "node_sequence": .., "edge_sequence": .., "mutations": [...]}``."""
    def __repr__(self) -> str: ...

class Store:
    """One graph kept in one directory (the Store of the book's "Persistence" part): every commit
    of ``store.graph`` is written to the store's write-ahead log before it returns. Open
    read-write with its lock until ``close()`` (also a context manager). ``store.graph`` serves
    the embedding models the store keeps (``import_model``); an open of a store holding models
    but none the default is a ``UserWarning``."""

    @staticmethod
    def create(
        path: str,
        *,
        on_damage: str = "maintenance",
    ) -> Store:
        """Creates a store for an empty graph in ``path`` (missing or empty) and opens it.
        ``on_damage`` (``"maintenance"`` or ``"continue"``) is the damage policy, fixed for the
        store's life."""
    @staticmethod
    def open(path: str) -> Store:
        """Opens the store in ``path`` read-write and runs its recovery; a second writer raises."""
    @staticmethod
    def create_file(
        path: str,
        *,
        on_damage: str = "maintenance",
    ) -> Store:
        """Creates a single-file store (the whole store in the one file ``path``) and opens it;
        ``Store.create`` of a path ending in ``.gstore`` does the same."""
    @staticmethod
    def open_file(path: str) -> Store:
        """Opens the single-file store ``path`` read-write (``Store.open`` of an existing file
        does the same)."""
    @staticmethod
    def convert(source: str, target: str, *, single_file: bool = False) -> dict[str, Any]:
        """Copies the closed store in ``source`` into ``target`` (a new directory, or a single
        file: a ``.gstore`` path or ``single_file=True``), verified: ``{"files", "bytes"}``."""
    @staticmethod
    def upgrade(
        source: str,
        target: str | None = None,
        *,
        in_place: bool = False,
        single_file: bool = False,
    ) -> dict[str, Any]:
        """Converts a store (or backup, or ``.gstore`` file) written by an older Graphersal
        (0.1.x to 0.4.x) to the current format, without the older Graphersal: into a new store
        in ``target`` (``source`` unchanged), or ``in_place=True``. Everything is carried; the
        source is verified first (a damaged one raises with ``err.cause ==
        "damaged_source"``). The embedding models of a 0.4.0 store (``models/``) become blobs
        defined by one commit (a damaged one raises with ``err.cause ==
        "upgrade_model_damaged"``, nothing written). ``{"from_version", "to_version",
        "already_current", "in_place", "backup", "files", "bytes", "models_converted",
        "migration_commit", "models_missing", "vectors_without_rule",
        "saved_queries_using_removed", "saved_queries_writing_vectors", "vector_notes"}``:
        ``models_converted``
        lists ``{"repo", "identity", "former_identity", "bytes"}``, ``models_missing``
        ``{"identity", "repo", "needed_by", "commands"}`` (models the schema needs that the store
        lacks: it opens once they are imported), ``vectors_without_rule`` ``{"element",
        "label", "property", "embedder", "model", "elements", "exact", "commits_not_counted",
        "schema_patch", "note"}`` (vector properties with a model but no source property
        ``from``: the note says how to add one; nothing is recomputed),
        ``saved_queries_using_removed`` ``{"query", "function", "removed_in", "replacement",
        "schema_patch", "note"}`` (saved queries calling a function this version removed, such
        as 0.4.0's ``embed_property``; ``schema_patch`` is the vector rule replacing the call, or
        ``None``; a saved query is never rewritten), ``saved_queries_writing_vectors``
        ``{"query", "element", "property", "labels", "rule_exists", "note"}`` (saved queries
        writing a vector property directly, which a vector rule refuses: remove that write;
        never rewritten) and ``vector_notes`` (the notes to show: ONE per model, its
        properties with one combined schema patch, then one per saved query writing a vector
        property)."""
    def prune(self, up_to: int) -> dict[str, Any]:
        """Removes snapshots and WAL only needed for targets before ``up_to`` (the last two
        snapshots stay): ``{"kept_from", "snapshots_removed", "segments_removed",
        "marks_unreachable"}`` (the marks whose history is gone now; ``marks()`` leaves them
        out). It does not ask first (unlike the CLI, which refuses without ``--drop-marks``):
        ``compaction_advice()["marks_unreachable"]`` names the marks a prune to now
        would make unreachable."""
    def compact(self) -> dict[str, Any]:
        """A prune up to the current commit, then (a single file) the file rewritten without its
        garbage: ``{"snapshots_removed", "segments_removed", "marks_unreachable", "compacted",
        "bytes_before", "bytes_after", "bytes_freed"}``. It does not ask first: check
        ``compaction_advice()["marks_unreachable"]`` before, as the CLI and the
        playground do."""
    def compaction_advice(
        self,
        *,
        min_ratio: Optional[float] = None,
        min_reclaimable: Optional[int] = None,
        min_size: Optional[int] = None,
    ) -> dict[str, Any]:
        """Whether ``compact()`` is worth it now (cheap: no data is read): ``{"recommended",
        "reason", "decided_by", "total_bytes", "live_bytes", "garbage_bytes", "prune_bytes",
        "prune_first", "reclaimable_bytes", "space_needed", "free_space", "marks_unreachable",
        ...}`` (``marks_unreachable``: the marks a prune to now would make unreachable)."""
    @property
    def graph(self) -> Graph:
        """The store's graph; every commit of it is durable before it returns."""
    def open_report(self) -> dict[str, Any]:
        """What the open did: ``{"clean_close", "commit_seq", "commits_replayed",
        "torn_tail_bytes"}``."""
    def workload_report(self, history: Optional[str] = None) -> dict[str, Any]:
        """The workload statistics of the store's graph: ``{"level", "queries",
        "properties", "locks", "jobs"}``, rows with their ``channel`` and the windows
        ``last_hour`` / ``last_two_days`` / ``last_ninety_days``; ``history`` (``"minutes"``,
        ``"hours"``, ``"days"``) adds every row's buckets of that tier."""
    def journal(
        self,
        *,
        after: Optional[int] = None,
        before: Optional[int] = None,
        newest_first: bool = False,
        since: Union[int, datetime.datetime, str, None] = None,
        until: Union[int, datetime.datetime, str, None] = None,
        level: Optional[Literal["error", "warn", "notice", "info"]] = None,
        source: Optional[str] = None,
        kind: Optional[str] = None,
        op: Optional[int] = None,
        origin: Optional[str] = None,
        limit: Optional[int] = None,
        policy: Optional[AccessPolicy] = None,
    ) -> dict[str, Any]:
        """One page of the store's system journal (the records in ``journal/`` plus the ones
        not yet written); filters, record keys and ``policy`` as ``Graph.journal``."""
    @staticmethod
    def journal_dir(
        path: str,
        *,
        after: Optional[int] = None,
        before: Optional[int] = None,
        newest_first: bool = False,
        since: Union[int, datetime.datetime, str, None] = None,
        until: Union[int, datetime.datetime, str, None] = None,
        level: Optional[Literal["error", "warn", "notice", "info"]] = None,
        source: Optional[str] = None,
        kind: Optional[str] = None,
        op: Optional[int] = None,
        origin: Optional[str] = None,
        limit: Optional[int] = None,
        policy: Optional[AccessPolicy] = None,
    ) -> dict[str, Any]:
        """A page of the system journal of the store in ``path`` without opening it (no lock,
        nothing written; works while another process has it open). Damaged records are
        skipped and named in ``notes``."""
    def checkpoint(self, name: Optional[str] = None) -> dict[str, Any]:
        """Writes a snapshot of the current state; returns its listing."""
    def mark(self, name: str) -> dict[str, Any]:
        """Names the current position (unique in the store's history)."""
    def snapshots(self) -> list[dict[str, Any]]:
        """The snapshots, oldest first."""
    def marks(self) -> list[dict[str, Any]]:
        """The marks a target can reach, in order (a mark before the oldest snapshot is left
        out: a prune removed its history)."""
    def models(self) -> list[dict[str, Any]]:
        """The embedding models of the store's current position (catalog kind 5), each
        ``{"identity", "repo", "revision", "commit", "dimension", "license", "license_text",
        "gated", "base_models", "default", "bytes", "load_bytes", "memory_bytes", "state",
        "needed_by", "used_by_schema", "problem"}``. ``bytes``: the size on disk;
        ``memory_bytes``: the memory measured at the load while it is loaded, else ``None``;
        ``load_bytes``: the import's estimate kept for older versions. ``state``: ``loaded``, ``not_loaded``, ``damaged``,
        ``missing`` or ``unsupported``. Every copy of the store carries them: handing the store
        on redistributes them."""
    def import_model(
        self,
        source: str,
        *,
        repo: str | None = None,
        license: str | None = None,
        replace: bool = False,
        default: bool = False,
    ) -> dict[str, Any]:
        """Imports a Model2Vec model as one commit: ``source`` is a repository downloaded into
        the download cache (``graphersal embed-model download <repo>``; looked up first) or a
        model directory. Returns ``{"model", "already_present", "commit_seq", "replaced",
        "reembedded", "warnings"}``."""
    @staticmethod
    def import_model_into(
        path: str,
        source: str,
        *,
        repo: str | None = None,
        license: str | None = None,
        replace: bool = False,
        default: bool = False,
    ) -> dict[str, Any]:
        """``import_model`` into the CLOSED store in ``path`` (one commit appended without
        loading the graph unless a replace must re-embed); same result."""
    def set_default_model(self, repo: Optional[str]) -> Optional[int]:
        """Makes the model of ``repo`` the default (``None``: none, ``hash-ngram/1``); returns
        the commit, ``None`` when nothing changed."""
    def export(
        self,
        path: str,
        *,
        commit_seq: Optional[int] = None,
        without_models: bool = False,
    ) -> dict[str, Any]:
        """Writes the latest (or the given) stored snapshot as one packed file (``.gsnap``),
        with the store's embedding models and their licences unless ``without_models=True``:
        ``{"commit_seq", "models": [identity]}``."""
    def verify(self) -> dict[str, Any]:
        """Scrubs every checksum: ``{"ok", "problems", "notes"}``."""
    def fork(
        self,
        path: str,
        *,
        commit_seq: Optional[int] = None,
        time: Optional[int] = None,
        mark: Optional[str] = None,
    ) -> dict[str, Any]:
        """A new store in ``path`` from the state at the target, with a new lineage id; the
        snapshot dict plus ``"marks_not_carried"`` (``[{"name", "commit_seq"}]``: a fork starts
        without marks)."""
    def backup(
        self, path: str, *, full: bool = False, from_memory: bool = False
    ) -> dict[str, Any]:
        """A backup without blocking writers: full into an empty directory, incremental into an
        existing backup of this store (``full=True``: always full, the directory must be empty).
        Every checksum is read in the store and in the copy; damage raises and nothing is kept.
        ``from_memory=True`` (only after damage was found): the graph in memory is written, the
        store's files are not touched. The backup opens read-only until
        ``Store.restore_backup``."""
    @property
    def damage_policy(self) -> str:
        """``"maintenance"`` or ``"continue"``: fixed when the store was created."""
    @property
    def store_id(self) -> str:
        """The store's identity (a UUID string), fixed when it was created; a fork, repair or
        conversion gets a new one, a restored backup keeps it. An incremental backup requires
        the same id."""
    @property
    def damage_found(self) -> list[dict[str, Any]]:
        """Damage found on disk while the store is open: ``[{"found_by", "at", "problems"}]``."""
    @property
    def frozen_by_damage(self) -> bool:
        """Whether the store turned read-only because damage was found while it is open."""
    @staticmethod
    def open_backup(path: str) -> Store:
        """Opens a backup read-only (listing, verify, fork work; writes raise)."""
    @staticmethod
    def restore_backup(path: str) -> dict[str, Any]:
        """Makes the backup the live store in place (same graph id); returns the cleared
        marker ``{"commit_seq", "taken_at"}``."""
    @property
    def backup_marker(self) -> Optional[dict[str, Any]]:
        """``None`` for a store; ``{"commit_seq", "taken_at"}`` for a backup opened read-only."""
    @property
    def maintenance(self) -> Optional[str]:
        """``None`` when healthy; the damage report (text) when the store opened read-only in
        maintenance mode."""
    def rollback(
        self,
        *,
        commit_seq: Optional[int] = None,
        time: Optional[int] = None,
        mark: Optional[str] = None,
        delete: bool = False,
    ) -> dict[str, Any]:
        """Rolls the store back in place; the history after the target moves to the attic."""
    def attic(self) -> list[dict[str, Any]]:
        """The attic entries: ``[{"id", "target", "last_commit_seq", "time"}]``."""
    def attic_restore(self, id: str) -> int:
        """Undoes the rollback of an attic entry (only while nothing was committed since)."""
    def repair_to(self, path: str) -> dict[str, Any]:
        """A repaired copy in a new directory: ``{"commit_seq", "lossless",
        "marks_not_carried", "lineage_approximate_before", "report"}``."""
    def close(self) -> None:
        """A clean close; the graph refuses commits afterwards."""
    def __enter__(self) -> Store: ...
    def __exit__(self, *args: Any) -> bool: ...
