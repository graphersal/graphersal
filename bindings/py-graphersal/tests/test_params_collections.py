"""List, tuple and dict parameters (issue #42): a ``list``/``tuple`` is an array and a ``dict``
with ``str`` keys a map, nested to any depth, in ``execute``/``query``/``dry_run`` and
``call_query``; anything else is refused with the full path of the bad value."""

import datetime
import re
import uuid

import pytest

import graphersal


ROWS = [
    {"name": "ann", "age": 31},
    {"name": "bob", "age": 42},
    {"name": "cid", "age": 27},
]


def test_a_list_of_maps_feeds_a_gql_unwind_batch_insert():
    graph = graphersal.Graph()
    graph.execute(
        'g.gql("UNWIND $rows AS r INSERT (:person {name: r.name, age: r.age})", #{rows: rows}).iterate()',
        {"rows": ROWS},
    )
    got = graph.query('g.v().has_label("person").value_map("name", "age").by(__.unfold()).to_list()')
    assert sorted(got, key=lambda r: r["name"]) == ROWS


def test_a_list_of_maps_feeds_rhai_inject():
    graph = graphersal.Graph()
    # The parameter is the same value as a literal array: `g.inject([1, 2])` injects one list.
    assert graph.execute("g.inject(rows).count().next()", {"rows": [1, 2]}) == 1
    assert graph.execute("g.inject([1, 2]).count().next()") == 1
    assert graph.execute("g.inject(rows).unfold().count().next()", {"rows": [1, 2]}) == 2
    names = graph.query('g.inject(rows).unfold().select("name").to_list()', {"rows": ROWS})
    assert names == ["ann", "bob", "cid"]
    graph.execute(
        'for r in rows { g.add_v("person").property("name", r.name).property("age", r.age).iterate(); }',
        {"rows": ROWS},
    )
    assert graph.query('g.v().has("age", P.gt(30)).values("name").order().to_list()') == ["ann", "bob"]


def test_nested_lists_and_maps_round_trip():
    graph = graphersal.Graph()
    value = {
        "a": [1, [2, [3, {"b": None}]], "x"],
        "m": {"inner": {"deep": [True, False, 1.5]}},
        "empty_list": [],
        "empty_map": {},
    }
    assert graph.execute("v", {"v": value}) == value
    assert graph.execute("v", {"v": [value, value]}) == [value, value]
    # Into a property and back.
    graph.execute('g.add_v("doc").property("data", v).iterate()', {"v": value})
    assert graph.query('g.v().has_label("doc").values("data").next()') == value


def test_scalars_inside_collections_keep_their_types():
    graph = graphersal.Graph()
    when = datetime.datetime(2026, 11, 29, 10, 30, tzinfo=datetime.timezone.utc)
    ident = uuid.UUID("550e8400-e29b-41d4-a716-446655440000")
    got = graph.execute("v", {"v": [1, 2.5, "s", True, None, when, ident, {"u": ident}]})
    assert got == [1, 2.5, "s", True, None, when, ident, {"u": ident}]
    assert graph.execute("type_of(v[0])", {"v": [1]}) == "i64"


def test_a_tuple_is_a_list():
    graph = graphersal.Graph()
    assert graph.execute("v", {"v": (1, ("a", 2.0))}) == [1, ["a", 2.0]]
    assert graph.execute("type_of(v)", {"v": ()}) == "array"


def test_empty_list_and_dict():
    graph = graphersal.Graph()
    assert graph.execute("v", {"v": []}) == []
    assert graph.execute("v", {"v": {}}) == {}
    assert graph.execute("g.inject(rows).unfold().count().next()", {"rows": []}) == 0


def test_dry_run_takes_collections():
    graph = graphersal.Graph()
    result = graph.dry_run(
        'for r in rows { g.add_v("person").property("name", r.name).iterate(); }', {"rows": ROWS}
    )
    assert result is not None
    assert graph.execute("g.v().count().next()") == 0


def test_call_query_takes_collections():
    graph = graphersal.Graph()
    graph.define_query(
        {
            "name": "add_people",
            "language": "gql",
            "params": {"rows": {"schema": {"type": "array"}}},
            "body": "UNWIND $rows AS r INSERT (:person {name: r.name, age: r.age})",
        }
    )
    graph.call_query("add_people", {"rows": ROWS})
    assert graph.query('g.v().has_label("person").values("name").order().to_list()') == ["ann", "bob", "cid"]
    graph.define_query(
        {
            "name": "echo",
            "params": {"v": {"schema": {"type": "object"}}},
            "body": "fn echo(v) { v }",
        }
    )
    assert graph.call_query("echo", {"v": {"a": [1, (2, 3)], "b": {}}}) == {"a": [1, [2, 3]], "b": {}}
    with pytest.raises(graphersal.GraphersalError, match=r"params\['v'\]\['a'\]\[0\]: unsupported parameter type 'set'"):
        graph.call_query("echo", {"v": {"a": [{1}]}})


@pytest.mark.parametrize(
    ("params", "path", "what"),
    [
        ({"s": {1, 2}}, r"params\['s'\]", "unsupported parameter type 'set'"),
        ({"s": frozenset([1])}, r"params\['s'\]", "unsupported parameter type 'frozenset'"),
        ({"b": [b"\x00"]}, r"params\['b'\]\[0\]", "unsupported parameter type 'bytes'"),
        ({"rows": [{}, {}, {}, {"x": {1}}]}, r"params\['rows'\]\[3\]\['x'\]", "unsupported parameter type 'set'"),
        ({"d": {"ok": {2: "a"}}}, r"params\['d'\]\['ok'\]", "dict keys must be str, not 'int'"),
        ({"d": [{(1, 2): 0}]}, r"params\['d'\]\[0\]", "dict keys must be str, not 'tuple'"),
        ({"o": [1, object()]}, r"params\['o'\]\[1\]", "unsupported parameter type 'object'"),
        ({"n": [2**70]}, r"params\['n'\]\[0\]", "int64"),
    ],
)
def test_refusals_name_the_full_path(params, path, what):
    graph = graphersal.Graph()
    for run in (graph.execute, graph.query, graph.dry_run):
        with pytest.raises(graphersal.GraphersalError) as excinfo:
            run("1", params)
        message = str(excinfo.value)
        assert what in message
        assert re.search(path + ": ", message), message


def test_nesting_deeper_than_max_value_depth_is_refused():
    graph = graphersal.Graph()
    deep = 0
    for _ in range(200):
        deep = [deep]
    with pytest.raises(graphersal.GraphersalError, match="nested deeper than 128 levels"):
        graph.execute("1", {"deep": deep})
    graph.set_limits(max_value_depth=300)
    assert graph.execute("type_of(deep)", {"deep": deep}) == "array"
