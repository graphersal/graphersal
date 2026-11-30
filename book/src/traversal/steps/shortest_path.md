# Step - shortest_path

`shortest_path` · `shortestPath` · category: [Walking the graph](../../traversal/step_reference.md#walking-the-graph)

`shortest_path()` finds, for each incoming vertex, every shortest path from it to each target
vertex, ties included, and yields each as a path value that starts at the incoming vertex:

```rhai,graph=modern
g.v(1).shortest_path().with(ShortestPath.target, __.has("name", "peter"))   // [v[1], v[3], v[6]]
```

It is TinkerPop's `shortestPath()` step. TinkerPop runs it only on a GraphComputer (its
scenarios are tagged `@GraphComputerOnly`); Graphersal runs it as an ordinary step of any
traversal, with every option of TinkerPop 3.8.

## Options

Each option is set with a step-level `with()` right after `shortest_path()`, keyed by a
`ShortestPath` token or by TinkerPop's string for it (`"~tinkerpop.shortestPath.target"`, ...):

| Option | Value | Default |
|---|---|---|
| `ShortestPath.target` | a traversal; a vertex is a target when it yields a result | every vertex |
| `ShortestPath.edges` | a `Direction`, or an edge traversal such as `__.out_e("knows")`: each edge it yields is walked to its other end | `Direction.BOTH` |
| `ShortestPath.distance` | an edge property key (or an edge traversal) whose number is the edge's length (an edge without one: 0) | every edge is 1 |
| `ShortestPath.maxDistance` | the largest distance a path may have (inclusive): a hop count, or a sum of weights | none |
| `ShortestPath.includeEdges` | `true`: the paths alternate vertices and edges; `with(ShortestPath.includeEdges)` alone means `true` | `false` |

Without a target every vertex reached is one, the incoming vertex too (the path holding just
the vertex, distance 0):

```rhai,graph=modern
g.v(1).shortest_path().count()   // 6: marko alone, lop, vadas, josh, ripple, peter
g.v(1).shortest_path().with(ShortestPath.maxDistance, 1).count()   // 4
g.v(1).shortest_path().with(ShortestPath.edges, Direction.IN).count()   // 1: nothing points at marko
g.v(4).shortest_path().with(ShortestPath.edges, __.out_e("created")).with(ShortestPath.includeEdges)
```

Weights turn the search into Dijkstra's algorithm. Between marko and josh the direct `knows`
edge weighs 1.0, the way through lop 0.4 + 0.4:

```rhai,graph=modern
g.v(1).shortest_path().with(ShortestPath.target, __.has("name", "josh")).with(ShortestPath.distance, "weight")   // [v[1], v[3], v[4]]
g.v(2).shortest_path().with(ShortestPath.distance, "weight").with(ShortestPath.maxDistance, 1.3).count()   // 5
```

Paths of equal length are all returned. A target that cannot be reached (within `maxDistance`)
returns nothing.

## How it searches

- **Bidirectional BFS**: without weights, when the targets are a small known set (at most 16
  vertices) and the edges a `Direction` or a plain `out_e()`/`in_e()`/`both_e()` (labels
  allowed), the search runs from the start and from each target at once, a whole level of the
  smaller side at a time, and stops where they meet. Between two vertices a few hops apart in a
  large graph it reads a tiny part of the graph.
- **BFS** otherwise without weights, level by level from the start, stopping once every known
  target is found.
- **Dijkstra** with `ShortestPath.distance`, stopping once every known target is settled.

The targets are a known set when the target traversal is cheap to run over the whole graph (an
id lookup such as `__.has_id("6")`, a label, a [property index](../../users_guide/property_indexes.md)),
or when the step has more than one incoming vertex: the step then runs `v()` with the target
filter once and searches towards the result. Otherwise each vertex the search reaches is
tested with the target traversal.

`.profile()` names the algorithm, the number of targets and how many vertices the search
visited:

```rhai,graph=modern
g.v(1).shortest_path().with(ShortestPath.target, __.has_id("5")).profile()
```

```text
shortest_path().with(ShortestPath.target, __.has_id("5")) [search: bidirectional bfs, targets: 1, visited: 6]
```

The search ticks the query's deadline and cancellation token for every vertex it expands, and
counts its visited sets, its frontier and the paths found so far against the
[memory budget](../../users_guide/resource_limits.md): a search that outgrows it fails with the
usual `ResourceLimitExceeded` error.

## Deviations from TinkerPop

- **One result set per incoming traverser.** TinkerPop's GraphComputer program turns every
  vertex the traversal stopped at into one source, however many traversers reached it. Here the
  step runs per traverser and keeps its bulk, so `g.v().both().shortest_path()` repeats the paths
  of a vertex reached twice; `g.v().both().dedup().shortest_path()` gives TinkerPop's result.
- **Negative distances fail the query.** TinkerPop allows a negative `ShortestPath.distance`
  through an exhaustive search of the simple paths; here the weighted search is Dijkstra's,
  which settles each vertex once, so a negative weight on an edge the search walks fails the
  query, and its `help()` shows how to shift the weights or leave such edges out
  (`with(ShortestPath.edges, __.out_e().has("weight", P.gte(0)))`). As in TinkerPop, an edge
  without a weight counts 0, and a weight that is not a number fails the query.

Both are also listed on [TinkerPop Deviations](../../for_developers/tinkerpop_deviations.md).

## Forms

```text
shortest_path()
with(ShortestPath.target, traversal)
with(ShortestPath.edges, Direction | traversal)
with(ShortestPath.distance, key | traversal)
with(ShortestPath.maxDistance, number)
with(ShortestPath.includeEdges[, bool])
```
