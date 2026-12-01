# Release 0.10.2

A patch release of the 0.10 line about paths. TinkerPop's `shortestPath()` step is now an
ordinary step of any traversal, with every option of TinkerPop 3.8: a bidirectional search
between known endpoints, a breadth-first search otherwise and Dijkstra's with edge weights
([#41](https://github.com/graphersal/graphersal/issues/41)). GQL gains the path searches of ISO
GQL (`ANY SHORTEST`, `ALL SHORTEST`, `SHORTEST k`, `SHORTEST k GROUP`, `ANY k`) and the
Neo4j-style `shortestPath()` / `allShortestPaths()` on the same search core
([#41](https://github.com/graphersal/graphersal/issues/41)). On a graph of 1 million vertices and
10 million edges a shortest path between vertices 5 to 6 hops apart took 2.4 s with the
`repeat()` idiom and now takes under a millisecond. A GQL pattern of fixed-length hops runs as
one step, so a 4-hop path count runs about as fast as Gremlin's `out()` chain instead of 12
times slower ([#38](https://github.com/graphersal/graphersal/issues/38)), and a root scan with an
`element_id()` equality is a point lookup.

It changes no format: stores, snapshots, journals and backups of 0.10.1 are read and written
exactly as before. The API changes are additive: `cargo semver-checks` against 0.10.1 reports no
break of `graphersal`, `graphersal-session`, `graphersal-serve`, `graphersal-mcp` and
`graphersal-storage-tests`.

## Upgrading from 0.10.1

A drop-in replacement: no format change, no upgrade step, no code change needed to build against
0.10.2. Results of existing queries do not change. One name is taken:

- **`ShortestPath` is a token of the DSL.** Like `Pop` or `Direction`, the name is a global of
  the script scope, so a script parameter named `ShortestPath` is refused ("reserved by the
  script scope"), and so is saving a query with a parameter of that name; rename it.

## Shortest paths

- **The `shortest_path()` step** ([#41](https://github.com/graphersal/graphersal/issues/41)).
  `shortest_path()` / `shortestPath()` finds, for each incoming vertex, every shortest path to
  each target, ties included. Its options are TinkerPop's, set with `with()` right after it:
  `ShortestPath.target` (a traversal that selects the targets), `ShortestPath.edges` (a
  `Direction` or an edge traversal), `ShortestPath.distance` (an edge property or traversal
  giving each edge's length), `ShortestPath.maxDistance` and `ShortestPath.includeEdges`; the
  string keys `"~tinkerpop.shortestPath.*"` work too. In Rust: `shortest_path()` and
  `with_shortest_path(ShortestPath::Target, ..)`.

  ```rhai,graph=modern
  g.v(1).shortest_path().with(ShortestPath.target, __.has("name", "peter"))   // [v[1], v[3], v[6]]
  ```

  Unweighted, with a known set of up to 16 targets over plain edges, it searches from both ends
  and stops at the level where the two meet; otherwise it runs a breadth-first search, and
  Dijkstra's with a distance. The target set is resolved once per batch, so ids, labels and
  indexes apply. The search ticks the deadline and cancellation per vertex and checks the memory
  budget. `.profile()` shows the search: `[search: bidirectional bfs, targets: 1, visited: 6]`
  ([shortest_path](../traversal/steps/shortest_path.md)).
- **Two deviations from TinkerPop**, both on
  [TinkerPop Deviations](../for_developers/tinkerpop_deviations.md). TinkerPop runs the step
  only on a GraphComputer, which turns every vertex the traversal stopped at into one source;
  here the step runs per traverser and keeps its bulk (`both().dedup().shortest_path()` gives
  TinkerPop's result). A negative distance fails the query, where TinkerPop searches the simple
  paths exhaustively; its `help()` shows how to shift the weights or leave such edges out. As in
  TinkerPop, an edge without a distance counts 0 and a distance that is not a number fails
  ([Deviations from TinkerPop](../traversal/steps/shortest_path.md#deviations-from-tinkerpop)).
- **GQL shortest path search** ([#41](https://github.com/graphersal/graphersal/issues/41)). A
  search prefix before a pattern of one edge, quantified (`+`, `*`, `{m,n}`, `*..30`) or of
  fixed length (one hop), selects per pair of endpoints among the trails the pattern matches:
  `ANY SHORTEST` and the Neo4j-style `shortestPath(..)` one shortest trail, `ALL SHORTEST` and
  `allShortestPaths(..)` every shortest trail, `SHORTEST k` the `k` shortest trails of any
  length, `SHORTEST k GROUP` every trail whose length is among the `k` smallest, `ANY k` `k`
  trails (the shortest ones). `RETURN p`, `length(p)`, `nodes(p)`, `relationships(p)` and the
  edge variable read the selected path. The search counts hops (for weights use the
  `shortest_path()` step); the quantifier's bounds apply before the selection; with a lower bound
  of 1 or more a start equal to the target finds the shortest cycle in the ISO forms and no row
  in the Neo4j-style functions. What is not supported yet (other pattern shapes, another edge
  pattern in the same `MATCH`, a `WHERE` on the path variable, the `WALK`/`SIMPLE`/`ACYCLIC`
  modes) is refused with `0A000` naming the supported form
  ([syntax](../gql/subset.md#shortest-path-search),
  [semantics](../gql/semantics.md#shortest-path-search),
  [plans](../gql/plans.md#shortest-path-search)).

  ```rhai,graph=modern
  g.gql("MATCH (a {name: 'marko'}), (b {name: 'ripple'}), p = ANY SHORTEST (a)-[:knows|created]->+(b) RETURN [x IN nodes(p) | x.name] AS names, length(p) AS hops").to_list()
  // #{"hops": 2, "names": ["marko", "josh", "ripple"]}
  ```

  The search is one internal step, `gql:shortest`, on the core of `shortest_path()`: from both
  ends when the far node is bound before it (an earlier `MATCH`, an equality on an id or a
  property), a breadth-first search otherwise, and a best-first enumeration of the trails by
  length for `SHORTEST k`, `GROUP` counts above 1, lower bounds of 2 or more and cycles.
- **The loop limit names the search.** When a GQL quantifier reaches `repeat.max_loops`, the
  error's help now suggests a path search (`ANY SHORTEST`) with a runnable example, besides an
  upper bound for the quantifier.

Measured on 1 000 000 vertices and 10 000 000 edges (degree 10), between pairs of vertices 5 to 6
hops apart, release build, in-process Rust, medians: the `shortest_path()` step 0.351 ms against
1 607.7 ms for the same search written with `repeat()`, its first, cold
call 93.6 ms. In a second run on the same graph and pairs: the step 0.303 ms, `ANY SHORTEST`
0.110 ms, `shortestPath()` 0.104 ms, `ALL SHORTEST` 0.098 ms (GQL is faster than the step, which
resolves its target traversal per batch).

## Fixed-length paths in one step

- **A run of hops is one step** ([#38](https://github.com/graphersal/graphersal/issues/38)). A
  GQL pattern of two or more single hops whose nodes between them are neither read nor filtered,
  and whose edges are read only by the trail checks
  (`MATCH (p {id: $id})-[:KNOWS]->()-[:KNOWS]->()-[:KNOWS]->(f) RETURN count(*)`, triangles,
  co-author shapes), is lowered to one internal step, `gql:chain(..)`. It walks the hops depth
  first with the edges on a stack and compares each edge only with the earlier edges it can
  repeat, so the trail rule stays exact (a 2-cycle or a self-loop can repeat an edge in any
  chain), but no traverser is built or labelled per intermediate node. A pattern that closes a
  cycle back to its first node is closed inside the step (`cycle`). Results are unchanged;
  `.profile()` shows `gql:chain(out("KNOWS"), ..)`
  ([Trail checks and merging](../gql/plans.md#merge-points)).
- **A point lookup by `element_id()`.** `MATCH (a) WHERE element_id(a) = $x` (or a string
  constant) on a root scan reads the one vertex (`v("x")`) instead of scanning every vertex; an
  id that does not exist gives no row, and a value that is not a string keeps the scan
  ([Index use](../gql/plans.md#index-use)).

Measured on 20 000 vertices and 200 000 edges, release build, time per query of GQL against the
same walk in Gremlin steps: 3-hop count 7.6 times the Gremlin time before, now 1.27; 4-hop 11.9,
now 1.07 (also with the middle nodes named but unused: 11.4, now 0.98); triangle 3.25, now 0.48
(faster than Gremlin's `as()`/`where()` walk); 2-hop 3.1, now 1.86 (here a fixed cost of about
7 µs per GQL call remains: 0.016 against 0.0085 ms).

## Measured end to end

A network server built on the engine, in Docker Desktop's Linux VM on one machine (4 CPUs,
12 GB), 1 000 000 vertices with 10 000 000 edges; the same server on the engine of 0.10.1 and of
this release; the right column is the in-process Rust benchmark on this release (GQL / Gremlin
steps):

| Scenario | 0.10.1 | 0.10.2 | in-process 0.10.2 |
|---|---:|---:|---:|
| 4-hop path count | 6.58 ms | 1.38 ms | 0.84 / 0.43 ms |
| shortest path, `repeat()` idiom | 2.44 s | 2.63 s | 2.45 s |
| shortest path, `shortest_path()` step | – | 0.78 ms | 0.51 ms |
| shortest path, GQL `ANY SHORTEST` | – | 0.61 ms | 0.22 ms |
| shortest path, GQL `shortestPath((a)-[*..30]->(b))` | – | 0.57 ms | 0.24 ms |

The `repeat()` idiom is unchanged; the shortest path rows of this release are the new step and
searches on the same pairs. The regression benchmark (`cargo bench -p graphersal --bench graph`,
Divan, 120 cases, 0.10.1 against this release's code) has a geometric mean of the time ratios of
0.997; the two cases above 1.05, run again in 6 alternating rounds, were noise.

## TinkerPop and GQL conformance

The vendored Apache TinkerPop 3.8.2 suite: **1645 of 1689** in-scope scenarios pass (was 1631 of
1675): the 14 scenarios of `ShortestPath.feature` run on the new step (TinkerPop tags them
`@GraphComputerOnly`) and pass; wrong behaviour of supported steps stays 0
([TinkerPop Compliance](../for_developers/tinkerpop_compliance.md)). The openCypher TCK results
of GQL are unchanged ([TCK Compliance](../gql/tck_compliance.md)).

## Added

- `shortest_path()` / `shortestPath()` and the `ShortestPath` token (`Target`, `Edges`,
  `Distance`, `MaxDistance`, `IncludeEdges`) in the DSL and in Rust (`shortest_path()`,
  `with_shortest_path`), with `ValueError::ShortestPathDistance` for a negative or non-numeric
  distance ([#41](https://github.com/graphersal/graphersal/issues/41)).
- GQL `ANY SHORTEST`, `ALL SHORTEST`, `SHORTEST k`, `SHORTEST k GROUP(S)`, `ANY [k]` and the
  Neo4j-style `shortestPath()` / `allShortestPaths()`
  ([#41](https://github.com/graphersal/graphersal/issues/41)).

## Changed

- GQL fixed-length hop runs as `gql:chain(..)`
  ([#38](https://github.com/graphersal/graphersal/issues/38)), `element_id()` point lookups and
  the loop limit's help (above).
