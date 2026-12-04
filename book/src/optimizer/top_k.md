# Top-K Rule

Rule name: `top_k` (on by default, eleventh in the pipeline, before Lazy Barrier).

## What it rewrites

An `order()` directly followed by a slice that keeps a bounded prefix (`limit(k)`,
`range(low, high)`, `skip(n).limit(k)`, or GQL's `ORDER BY .. [SKIP | OFFSET n] LIMIT k`) is
bounded by that slice: the slice takes at most `skip + take` rows of the sorted stream, so the sort
keeps only those instead of sorting everything. The sorting step shows the bound as `[top k]`; the
slice steps stay in the plan and cut as before:

```rhai
order().by("age", Order.desc).limit(10)   →   order().by("age", Order.desc) [top 10].limit(10)
order().by("name").range(5, 15)           →   order().by("name") [top 15].range(5, 15)
order().skip(3).limit(4)                  →   order() [top 7].skip(3).limit(4)
```

GQL lowers `ORDER BY` to `gql:order` and `SKIP`/`OFFSET`/`LIMIT` to `skip()`/`limit()`, so
`MATCH (p:person) RETURN p.name ORDER BY p.age DESC SKIP 1 LIMIT 2` runs as
`gql:order("p.age DESC") [top 3]` followed by `skip(1)` and `limit(2)`. A `RETURN` whose sort keys
read the pattern variables sorts before it projects, so `gql:project` runs only on the kept rows
([OFFSET and LIMIT](../gql/plans.md#offset-and-limit)).

The bounded sort keeps the best rows seen so far in a heap of `k` rows: a row whose key does not
beat the worst kept row is dropped as soon as its key is known. The answer is exactly the answer
of the full sort followed by the slice:

- **Ties:** the sort is stable. Rows with equal keys keep their input order, and a later row never
  displaces an earlier row with an equal key.
- **Missing keys and `NULL`:** as in the full sort. `order().by("age")` drops a traverser without
  an `age`, and GQL sorts `NULL` last ascending and first descending.
- **Bulk:** a merged traverser counts as its bulk (the number of rows it stands for). The sort
  keeps the shortest sorted prefix holding `k` rows, and `limit()` cuts inside the last traverser
  as usual.
- **Errors:** every row's key is still evaluated, so a key that fails on any row fails the query,
  also with `limit(0)`.

A bounded sort also takes its input in pieces. When the plan starts with a scan that qualifies for
the [paged start](../users_guide/memory_and_profiling.md#paged-starts), the scan is fed page by page into the heap,
and the query holds one page plus the `k` kept rows instead of every scanned row. Such a query runs
under a `traversal.max_materialized_bytes` far below the size of the scan.

## Why

`g.v().has_label("Person").order().by("age", Order.desc).limit(10)` on a million vertices used to
hold every vertex and sort them all, only to keep ten. Bounded, the sort compares each row with
the worst of the ten kept rows and drops it. The cost is about one key read and one comparison
per row.

## When it does not fire

- The slice keeps an unbounded tail: `skip(n)` alone, `range(low, -1)`.
- An invalid `range()` (`range(3, 1)`): it stays unbounded and still fails when it runs.
- Any step other than a `by()` modulator between `order()` and the slice: `order().identity().limit(2)`.
- A clause sorts by `Order.shuffle`: the order is random, not a key order.
- The sort is inside a child traversal: `local(__.out().order().limit(1))`, `by(__...)`,
  `map(__...)`, a GQL `CALL { }` body. Only the query's top level is bounded today.
- `order(Scope.local)`: it sorts a collection inside one traverser, not the stream.
- A `limit()` that only the result display adds (`limit(n) [display]`) does not bound the sort.

## Example

```console
$ graphersal -e 'g.v().has_label("person").order().by("age", Order.desc).limit(2).values("name").profile()'
Traversal Metrics
Step                                                         Call      In     Out       Time    % Dur
=====================================================================================================
v(labels: ["person"])                                           1       0       4   71.792µs     7.64
order().by("age", Order.desc) [top 2]                           1       4       2   99.250µs    10.56
limit(2)                                                        1       2       2        0ns     0.00
values("name")                                                  1       2       2   10.708µs     1.14
                                                      TOTAL:             execute:  940.208µs    19.33
=====================================================================================================
Optimizer rules applied: source_filter_pushdown, top_k
```

Compare with the full sort:

```rhai,graph=modern
g.with("optimizer.disabled", ["top_k"]).v().has_label("person").order().by("age", Order.desc).limit(2).values("name").profile()
```
