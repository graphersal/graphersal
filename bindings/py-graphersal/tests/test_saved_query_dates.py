"""A date or time value is an argument of a saved query called from a script like any other
value (perf wave 3 S1b; book page "Saved Queries"): ``execute('g.query("echo", #{x: x})',
{"x": value})`` with a bound date, datetime, time or timedelta answers what
``Graph.run_saved_query`` answers, typed the same way."""

import datetime

import pytest

import graphersal

TEMPORALS = [
    datetime.date(2024, 3, 2),
    datetime.datetime(2024, 3, 2, 1, 2, 3),
    datetime.datetime(2024, 3, 2, 1, 2, 3, tzinfo=datetime.timezone.utc),
    datetime.time(1, 2, 3),
    datetime.timedelta(seconds=5),
]


def with_queries():
    graph = graphersal.Graph.tinkerpop_modern()
    graph.define_query(
        {"name": "echo", "params": {"x": {"schema": {}, "default": 0}}, "body": "fn echo(x) { x }"}
    )
    graph.define_query(
        {
            "name": "on_day",
            "params": {"day": {"schema": {"type": "string", "format": "date"}}},
            "body": "fn on_day(day) { [day, type_of(day)] }",
        }
    )
    return graph


@pytest.mark.parametrize("value", TEMPORALS, ids=lambda v: type(v).__name__)
def test_a_temporal_argument_of_a_script_call_is_a_value(value):
    graph = with_queries()
    in_script = graph.execute('g.query("echo", #{x: x})', {"x": value})
    assert in_script == value
    assert in_script == graph.run_saved_query("echo", {"x": value})
    # Inside a list too.
    assert graph.execute('g.query("echo", #{x: [x]})', {"x": value}) == [value]


def test_a_declared_date_parameter_takes_a_date_or_its_text_and_refuses_another_type():
    graph = with_queries()
    day = datetime.date(2024, 3, 2)
    expected = [day, "date"]
    assert graph.execute('g.query("on_day", #{day: d})', {"d": day}) == expected
    assert graph.execute('g.query("on_day", #{day: "2024-03-02"})') == expected
    assert graph.run_saved_query("on_day", {"day": day}) == expected
    with pytest.raises(graphersal.GraphersalError, match="Type mismatch") as in_script:
        graph.execute('g.query("on_day", #{day: d})', {"d": datetime.time(1, 2, 3)})
    with pytest.raises(graphersal.GraphersalError, match="Type mismatch") as direct:
        graph.run_saved_query("on_day", {"day": datetime.time(1, 2, 3)})
    assert "not a data value" not in str(in_script.value)
    assert "not a data value" not in str(direct.value)
