"""Bound parameters, never values spliced into query text (perf wave 3 E4, decision D5):
``Graph.gql(query, params)`` runs GQL with ``$name`` values, ``Graph.run_saved_query(name,
params)`` calls a saved query (Rhai or GQL) by name with typed arguments, and ``execute(script,
params)`` binds Gremlin parameters as script variables. No script or query text is built from a
value, so a value holding quotes, Rhai or GQL syntax is only data."""

import datetime
import uuid

import pytest

import graphersal
from graphersal import AccessPolicy, Vector

INJECTIONS = [
    "x') RETURN 1 //",
    '"; g.v().drop(); "',
    "marko\" ) ; g.V().drop().iterate() ; (\"",
    "' OR 1=1 --",
    "}) MATCH (n) DETACH DELETE n //",
    "${g.v().drop().to_list()}",
    "`back` \\ \n é",
]

SCALARS = [
    1,
    -(2**63),
    2.5,
    float("inf"),
    True,
    False,
    None,
    "text",
    "",
    uuid.UUID(int=7),
    datetime.date(2024, 3, 2),
    datetime.datetime(2024, 3, 2, 1, 2, 3),
    datetime.datetime(2024, 3, 2, 1, 2, 3, tzinfo=datetime.timezone.utc),
    datetime.time(1, 2, 3),
    datetime.timedelta(seconds=5),
    Vector([1.0, 2.0]),
]


def modern():
    return graphersal.Graph.tinkerpop_modern()


def define(graph):
    graph.define_query(
        {
            "name": "echo",
            "params": {"x": {"schema": {}, "default": 0}},
            "body": "fn echo(x) { x }",
        }
    )
    graph.define_query(
        {
            "name": "age_of",
            "params": {"who": "string"},
            "body": 'fn age_of(who) { g.v().has("name", who).values("age") }',
        }
    )
    graph.define_query(
        {
            "name": "older",
            "params": {"min": {"schema": {"type": "integer"}, "default": 30}},
            "body": 'fn older(min) { g.v().has("age", P.gt(min)).values("name").order() }',
        }
    )
    graph.define_query(
        {
            "name": "add_person",
            "params": {"name": "string"},
            "body": 'fn add_person(name) { g.add_v("person").property("name", name).values("name") }',
        }
    )
    graph.define_query(
        {
            "name": "gql_older",
            "language": "gql",
            "params": {"min": {"schema": {"type": "integer"}, "default": 30}},
            "body": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name",
        }
    )
    graph.define_query(
        {
            "name": "gql_add",
            "language": "gql",
            "params": {"name": "string"},
            "body": "INSERT (p:person {name: $name}) RETURN p.name AS name",
        }
    )
    return graph


def person_count(graph):
    return graph.execute('g.v().has_label("person").count().next()')


# --- gql ---------------------------------------------------------------------------------


def test_gql_returns_rows_as_dicts():
    graph = modern()
    rows = graph.gql(
        "MATCH (p:person)-[:created]->(s:software) WHERE p.age > $min "
        "RETURN p.name AS who, s.name AS what ORDER BY who, what",
        {"min": 30},
    )
    assert rows == [
        {"who": "josh", "what": "lop"},
        {"who": "josh", "what": "ripple"},
        {"who": "peter", "what": "lop"},
    ]
    assert graph.gql("MATCH (p:person) RETURN count(*) AS n") == [{"n": 4}]
    assert graph.gql("MATCH (p:person) RETURN count(*) AS n", None) == [{"n": 4}]


def test_gql_answers_like_the_script_call():
    graph = modern()
    query = "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name, p.age AS age ORDER BY name"
    for value in (0, 29, 30, 100):
        assert graph.gql(query, {"min": value}) == graph.execute(
            "g.gql(q, #{min: m}).to_list()", {"q": query, "m": value}
        )


@pytest.mark.parametrize("value", SCALARS, ids=lambda v: type(v).__name__)
def test_gql_round_trips_every_scalar_type(value):
    assert modern().gql("RETURN $v AS v", {"v": value}) == [{"v": value}]


def test_gql_takes_lists_maps_and_nested_values():
    graph = modern()
    nested = {"a": [1, (2, 3), {"b": [None, "x"]}], "c": {}}
    assert graph.gql("RETURN $l AS l, $m AS m", {"l": [1, [2, [3]]], "m": nested}) == [
        {"l": [1, [2, [3]]], "m": {"a": [1, [2, 3], {"b": [None, "x"]}], "c": {}}}
    ]
    rows = graph.gql(
        "UNWIND $names AS n MATCH (p:person {name: n}) RETURN p.age AS age ORDER BY age",
        {"names": ["vadas", "josh", "nobody"]},
    )
    assert rows == [{"age": 27}, {"age": 32}]


def test_gql_takes_elements_like_the_script_call():
    graph = modern()
    marko = graph.execute('g.v().has("name", "marko").next()')
    assert graph.gql("RETURN $v AS v", {"v": marko}) == graph.execute(
        'g.gql("RETURN $v AS v", #{v: v}).to_list()', {"v": marko}
    )
    assert graph.gql("RETURN $v AS v", {"v": marko})[0]["v"].id == marko.id


def test_gql_writes_as_one_unit():
    graph = modern()
    assert graph.gql("INSERT (p:person {name: $n}) RETURN p.name AS n", {"n": "zed"}) == [{"n": "zed"}]
    assert person_count(graph) == 5
    with pytest.raises(graphersal.GraphersalError):
        graph.gql(
            "UNWIND $xs AS x INSERT (:person {name: 'a', age: 1 / x})",
            {"xs": [1, 0]},
        )
    assert person_count(graph) == 5


def test_gql_errors():
    graph = modern()
    with pytest.raises(graphersal.GraphersalError, match="RETRUN"):
        graph.gql("MATCH (p) RETRUN p")
    with pytest.raises(graphersal.GraphersalError, match=r"\$missing"):
        graph.gql("RETURN $missing AS x")
    with pytest.raises(graphersal.GraphersalError, match=r"params\['s'\]: unsupported parameter type 'set'"):
        graph.gql("RETURN $s AS s", {"s": {1, 2}})
    with pytest.raises(TypeError):
        graph.gql("RETURN $s AS s", {1: 2})


def test_gql_policy():
    graph = modern()
    with pytest.raises(graphersal.PermissionDeniedError):
        graph.gql("INSERT (:person {name: $n})", {"n": "x"}, policy=AccessPolicy.read_only())
    assert person_count(graph) == 4
    assert graph.gql(
        "MATCH (p:person {name: $n}) RETURN p.age AS age",
        {"n": "marko"},
        policy=AccessPolicy.read_only(),
    ) == [{"age": 29}]
    with pytest.raises(graphersal.PermissionDeniedError):
        graph.gql("MATCH (p) RETURN p", policy=AccessPolicy.deny_all())


def test_gql_follows_the_graphs_limits():
    graph = modern()
    graph.set_limits(max_string_size=8)
    with pytest.raises(graphersal.GraphersalError, match="max_string_size"):
        graph.gql("RETURN $s AS s", {"s": "longer than eight"})
    graph.set_limits(max_materialized_bytes=1)
    with pytest.raises(graphersal.GraphersalError, match="max_materialized_bytes"):
        graph.gql("MATCH (p) RETURN p.name AS n")


@pytest.mark.parametrize("text", INJECTIONS)
def test_gql_parameters_are_data(text):
    graph = modern()
    assert graph.gql("RETURN $v AS v", {"v": text}) == [{"v": text}]
    assert graph.gql("MATCH (p:person {name: $v}) RETURN p.name AS n", {"v": text}) == []
    assert graph.gql("INSERT (p:person {name: $v}) RETURN p.name AS n", {"v": text}) == [{"n": text}]
    assert graph.execute('g.v().count().next()') == 7
    assert graph.execute('g.v().has("name", n).count().next()', {"n": text}) == 1


# --- run_saved_query ---------------------------------------------------------------------


def test_run_saved_query_calls_rhai_and_gql_queries():
    graph = define(modern())
    assert graph.run_saved_query("age_of", {"who": "josh"}) == [32]
    assert graph.run_saved_query("older") == ["josh", "peter"]
    assert graph.run_saved_query("older", {"min": 28}) == ["josh", "marko", "peter"]
    assert graph.run_saved_query("gql_older") == [{"name": "josh"}, {"name": "peter"}]
    assert graph.run_saved_query("gql_older", {"min": 28}) == graph.call_query("gql_older", {"min": 28})
    assert graph.run_saved_query("echo", {"x": [1, {"a": (2, 3)}]}) == [1, {"a": [2, 3]}]


@pytest.mark.parametrize("value", SCALARS, ids=lambda v: type(v).__name__)
def test_run_saved_query_keeps_every_scalar_type(value):
    graph = define(modern())
    assert graph.run_saved_query("echo", {"x": value}) == value


@pytest.mark.parametrize(
    ("schema", "value", "expected"),
    [
        ({"type": "string", "format": "date"}, datetime.date(2024, 3, 2), datetime.date(2024, 3, 2)),
        ({"type": "string", "format": "date"}, "2024-03-02", datetime.date(2024, 3, 2)),
        ("uuid", uuid.UUID(int=9), uuid.UUID(int=9)),
        ("uuid", str(uuid.UUID(int=9)), uuid.UUID(int=9)),
        ("number", 1, 1.0),
        (
            {"type": "array", "format": "vector", "element": "f32", "dimension": 2},
            Vector([0.5, 0.5]),
            Vector([0.5, 0.5]),
        ),
        ({"type": "array", "items": {"type": "integer"}}, [1, 2], [1, 2]),
        ({"type": "object", "properties": {"k": {"type": "string"}}}, {"k": "v"}, {"k": "v"}),
    ],
)
def test_run_saved_query_checks_typed_arguments_against_the_schema(schema, value, expected):
    graph = modern()
    declared = schema if isinstance(schema, str) else {"schema": schema}
    graph.define_query({"name": "typed", "params": {"x": declared}, "body": "fn typed(x) { x }"})
    assert graph.run_saved_query("typed", {"x": value}) == expected


def test_run_saved_query_takes_nested_values_of_any_depth_within_the_limit():
    graph = define(modern())
    deep = {"a": [[{"b": [1, {"c": None}]}]]}
    assert graph.run_saved_query("echo", {"x": deep}) == deep
    graph.set_limits(max_value_depth=3)
    with pytest.raises(graphersal.GraphersalError):
        graph.run_saved_query("echo", {"x": [[[[1]]]]})


def test_run_saved_query_refuses_elements_like_the_script_call():
    graph = define(modern())
    marko = graph.execute('g.v().has("name", "marko").next()')
    for args in ({"x": marko}, {"x": [1, {"k": marko}]}):
        with pytest.raises(graphersal.GraphersalError, match="a Vertex is not a data value") as direct:
            graph.run_saved_query("echo", args)
        with pytest.raises(graphersal.GraphersalError) as script:
            graph.execute('g.query("echo", #{x: v})', {"v": args["x"]})
        assert str(direct.value) == str(script.value)


def test_run_saved_query_errors():
    graph = define(modern())
    with pytest.raises(graphersal.GraphersalError, match="There is no query named 'nope'"):
        graph.run_saved_query("nope")
    with pytest.raises(graphersal.GraphersalError, match="has no parameter 'y'"):
        graph.run_saved_query("age_of", {"who": "x", "y": 1})
    with pytest.raises(graphersal.GraphersalError, match="who"):
        graph.run_saved_query("age_of")
    with pytest.raises(graphersal.GraphersalError, match="expected string, got int64"):
        graph.run_saved_query("age_of", {"who": 1})
    with pytest.raises(graphersal.GraphersalError, match="expected int64"):
        graph.run_saved_query("gql_older", {"min": "old"})
    graph.define_query(
        {"name": "boom", "params": {}, "body": 'fn boom() { g.v().values("name").as_number(GType.LONG).to_list() }'}
    )
    with pytest.raises(graphersal.GraphersalError, match='in saved query: "boom"'):
        graph.run_saved_query("boom")


def test_run_saved_query_writes_as_one_unit_and_meets_the_policy():
    graph = define(modern())
    assert graph.run_saved_query("add_person", {"name": "ann"}) == ["ann"]
    assert graph.run_saved_query("gql_add", {"name": "bob"}) == [{"name": "bob"}]
    assert person_count(graph) == 6
    for name in ("add_person", "gql_add"):
        with pytest.raises(graphersal.PermissionDeniedError):
            graph.run_saved_query(name, {"name": "cid"}, policy=AccessPolicy.read_only())
    assert person_count(graph) == 6
    assert graph.run_saved_query("age_of", {"who": "josh"}, policy=AccessPolicy.read_only()) == [32]
    no_queries = AccessPolicy.allow_all().deny("execute", "definition")
    with pytest.raises(graphersal.PermissionDeniedError):
        graph.run_saved_query("age_of", {"who": "josh"}, policy=no_queries)


@pytest.mark.parametrize("text", INJECTIONS)
def test_run_saved_query_arguments_are_data(text):
    graph = define(modern())
    assert graph.run_saved_query("echo", {"x": text}) == text
    assert graph.run_saved_query("age_of", {"who": text}) == []
    assert graph.run_saved_query("add_person", {"name": text}) == [text]
    assert graph.run_saved_query("gql_add", {"name": text}) == [{"name": text}]
    assert graph.execute('g.v().has("name", n).count().next()', {"n": text}) == 2
    assert graph.execute("g.v().count().next()") == 8


# --- execute -----------------------------------------------------------------------------


def test_execute_binds_parameters_as_script_variables():
    graph = modern()
    script = 'g.v().has_label(kind).has("age", P.gt(min)).values("name").order().to_list()'
    assert graph.execute(script, {"kind": "person", "min": 30}) == ["josh", "peter"]
    # The same text again with other values (parsed once per thread).
    assert graph.execute(script, {"kind": "person", "min": 28}) == ["josh", "marko", "peter"]
    assert graph.execute("[min, params.min, params.kind]", {"kind": "k", "min": 1}) == [1, 1, "k"]
    with pytest.raises(graphersal.GraphersalError, match="reserved"):
        graph.execute("g.v().count().next()", {"g": 1})


@pytest.mark.parametrize("text", INJECTIONS)
def test_execute_parameters_are_data(text):
    graph = modern()
    assert graph.execute("x", {"x": text}) == text
    assert graph.execute('g.v().has("name", x).count().next()', {"x": text}) == 0
    assert graph.execute('g.gql("RETURN $v AS v", #{v: x}).to_list()', {"x": text}) == [{"v": text}]
    graph.execute('g.add_v("person").property("name", x).next()', {"x": text})
    assert graph.execute('g.v().has("name", x).values("name").to_list()', {"x": text}) == [text]
    assert graph.execute("g.v().count().next()") == 7


# --- the Store's graph -------------------------------------------------------------------


def test_a_stores_graph_takes_bound_parameters(tmp_path):
    with graphersal.Store.create(str(tmp_path / "data")) as store:
        graph = define(store.graph)
        assert graph.gql("INSERT (p:person {name: $n, age: $a}) RETURN p.name AS n", {"n": "ann", "a": 41}) == [
            {"n": "ann"}
        ]
        assert graph.run_saved_query("add_person", {"name": INJECTIONS[1]}) == [INJECTIONS[1]]
        assert graph.run_saved_query("gql_older", {"min": 40}) == [{"name": "ann"}]
        assert graph.run_saved_query("age_of", {"who": "ann"}) == [41]
        with pytest.raises(graphersal.PermissionDeniedError):
            graph.gql("INSERT (:person {name: 'x'})", policy=AccessPolicy.read_only())
    store = graphersal.Store.open(str(tmp_path / "data"))
    try:
        assert sorted(store.graph.gql("MATCH (p:person) RETURN p.name AS n", None), key=lambda r: r["n"]) == [
            {"n": INJECTIONS[1]},
            {"n": "ann"},
        ]
    finally:
        store.close()
