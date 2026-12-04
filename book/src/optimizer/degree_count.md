# Degree Count Rule

Rule name: `degree_count` (on by default, tenth in the pipeline, after Count Pushdown and before
Top-K).

## What it rewrites

An adjacency step (`out()`, `in()`, `both()`, `out_e()`, `in_e()`, `both_e()`, with or without
edge labels) directly followed by a GQL aggregation that reads only pattern variables runs as its
**degree form**: per input vertex it reads the number of matching edges from the adjacency and
hands on the input itself once, with that number as its bulk, instead of one row per edge. A
vertex without a matching edge hands on nothing, as before. The profile shows the step with
`[degree]`, and its `Bulk` column the edges the rows stand for:

```text
MATCH (p:Person)-[:KNOWS]->() RETURN p.id AS id, count(*) AS d ORDER BY d DESC, id LIMIT 10

v(labels: ["Person"])
as("p")
out("KNOWS") [degree]
gql:aggregate(["p.id"], ["count(*)"], ["id", "d"])
gql:order("d DESC", "id") [top 10]
limit(10)
```

The aggregation counts a row of bulk `n` as `n` rows (`count` adds the bulk, `sum` and `avg`
weigh by it, `min`, `max` and `DISTINCT` ignore it), and the rows of one vertex arrived one after
another anyway, so the groups, their values and their order are exactly those of the expanded
plan. Any number of grouping keys and aggregates qualify (`WITH p, count(*) AS d`,
`RETURN p.city, count(*), sum(p.age)`), on every level of a query (a `CALL { }` body too), and
the end node may have a variable as long as nothing reads it (`count(q)` of a never-`NULL` `q`
is `count(*)`).

## Why

`MATCH (p:Person)-[:KNOWS]->() RETURN p.id, count(*)` is the out-degree of every person. Expanded,
a million persons with ten edges each become ten million rows, and the aggregation looks up each
row's group: about 1.3 s of a 1.5 s query. In degree form the aggregation sees one row per person:
the query takes about a third of the time (1.56 s to 0.52 s at one million vertices, with `ORDER BY
d DESC LIMIT 10`).

## When it does not fire

- The aggregation reads the far end or the edge: `RETURN q.name, count(*)`, `sum(e.w)`.
- The far end is filtered (`-[:KNOWS]->(:Person)`), the edge is undirected (`-[:KNOWS]-`, lowered
  as a `union()`), the hop is `OPTIONAL MATCH` or part of a longer chain (`gql:chain`).
- The aggregation holds a subquery (`EXISTS { .. }`) or a `collect(x)` without `DISTINCT` (it
  repeats a value by its bulk, and a bulk above 1 would make it check `bulk.max_expansion`, which
  the expanded plan never did).
- A plain `RETURN` or `WITH` without aggregation, and every Gremlin step: Gremlin's
  `count()` after an adjacency step (`by(__.out_e("KNOWS").count())`, `where(__.out().count()...)`)
  already counts each vertex's edges without building a traverser per edge.

Under `bulk.one`, a sack merge operator (`with_sack(init, op)`), `bulk.merge` off or in a plan
that writes, the step stays in the plan but expands the edges as before: there a bulk above 1
would mean something else.

Disable it with `g.with("optimizer.disabled", ["degree_count"])`.
