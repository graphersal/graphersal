//! The lowering: a planned GQL query ([`LogicalPlan`] of a [`BoundQuery`]) to ordinary
//! traversal steps, plus the Rust entry points [`GraphTraversalSource::gql`] and
//! [`GraphTraversalSource::gql_with`].
//!
//! The steps are built with the ordinary builders (`v()`, `has_label()`, `has()`, `as()`,
//! `optional()`, `skip()`, `limit()`) and the internal `gql:*` builders, so the plan goes through
//! the optimizer, the path analysis, the profile, the limits and the permission check like a
//! hand-written traversal (design D5, architecture e). Every fallible part (parsing, binding,
//! compiling expressions, checking parameter values) runs first; when one fails, the source gets
//! the `gql:error` marker instead, which raises the error before the traversal runs (D13).
//!
//! # Forms per construct (Phase 0 "Lowering forms fixed")
//!
//! | Construct | Steps |
//! |---|---|
//! | node scan `(p:A {k: v})` | `v()`, then `has_label(A)` (the scan labels first, so `SourceFilterPushdown` folds them into `v(labels: ..)`), the other label factors, the pushed conjuncts as `has(k, P..)`, the residual ones as `gql:filter`, then `as("p")` only when a label is needed |
//! | `element_id(n) = e` on a scan, `e` a string constant or string `$param` (`Lowering::scan_id`) | `has_id(e)` right after `v()` (folded by `has_id_pushdown` into `v("e")`, a point lookup), the conjunct's `gql:filter` still after it; any other value: the scan with the `gql:filter` |
//! | `element_id(n) IN e` on a scan, `e` a list of string constants or a `$param` list (`Lowering::scan_ids`) | `has_id(ids)` (the strings, distinct), folded into `v(ids)`; no string in the list: the scan with the `gql:filter` |
//! | label factor `A`, `A\|B` | `has_label("A")`, `has_label("A", "B")`; `:A&B` is one `has_label` per factor |
//! | label factor with `!`, `%`, or `&` under `\|` | `gql:filter("A\|!B")` (`IS LABELED` on the current element) |
//! | pushed conjunct (`plan::classify`) | `has(k, P.eq(v))` (never the bare value), `P.lt` / `P.lte` / `P.gt` / `P.gte`, `P.within([..])` (`NULL`s dropped), `TextP.starting_with` / `ending_with` / `containing`, `IS NOT NULL` as `has(k, P.neq(()))` |
//! | `$param` operand | pushed only when its value fits the form (a non-null string, number or boolean; for `IN` a list of them, `NULL`s dropped; a string for the text forms), else `gql:filter` |
//! | other conjuncts | `gql:filter(expr)`, after the element it reads is bound |
//! | `-[e:T]->`, `<-[e:T]-` with nothing on the edge | `out("T")` / `in("T")` (also `-->` / `<--`, no labels), so `BarrierPushdown` and `lazy_barrier` apply |
//! | `-[e:T {k: v} WHERE ..]->`, an edge read later, joined or trail-checked | `out_e("T")` (`in_e` for `<-`), then on the edge: the other label factors (`has_label`), the pushed conjuncts (`has(k, P..)`), the join / trail checks, `gql:filter` for label factors with `!` / `%` and residual conjuncts, `as("e")` only when a label is needed; then `in_v()` (`out_v()`) |
//! | edge label `T`, `A\|B` | the labels of the adjacency step (the first `&` factor that is a label disjunction); other factors as for nodes, on the edge traverser |
//! | either direction `-[e]-`, `--`, `-[:T]-` | `union(__.out_e(..)<edge steps>.in_v(), __.in_e(..).gql:not_self_loop()<edge steps>.out_v())`, `as("e")` in both branches; without edge steps `union(__.out(..), __.in_e(..).gql:not_self_loop().out_v())`. Never `both_e().other_v()` (it forces full paths) nor plain `both()` (a self-loop would match twice; GQL binds it once) |
//! | target node `(b:L {k: v})` | after the hop: `has_label(L)`, the pushed `has()`, `gql:filter`, then `as("b")` only when a label is needed |
//! | join: a node bound earlier (a cycle, a variable repeated across patterns) | `where(P.eq("x"))` right after the hop reaching it (Phase 0 Q3) |
//! | an edge variable repeated in a later `MATCH` | `where(P.eq("e"))` on the edge traverser, no second `as("e")` |
//! | branch: the next hop starts at an earlier binding | `select("x")`, then the hop |
//! | trail (per `MATCH` clause) | `where(P.neq("e1"))` on the edge traverser for every earlier edge of the clause whose label set may overlap (anonymous edges get `#<id>` labels); skipped for disjoint label sets (Phase 0 Q8) |
//! | a run of single hops whose inner nodes are unread and unfiltered and whose edges are read only by the run's own trail checks (issue #38, [`Lowering::fuse_chains`]) | `gql:chain(out("T"), in("T"), ..)` in place of the hops, merge points, trail checks and labels: one step walking the hops depth first with the edges on a stack (trail checks exact, the same pairs as `where(P.neq(..))`), one traverser per match at the last node; `, cycle` when the join back to the run's first node follows (`(a)-[:T]->()-[:T]->()-[:T]->(a)`: the step emits only the matches that close the cycle, in place of the join `where(P.eq("a"))`). [`MIN_CHAIN_HOPS`] (2) to [`MAX_CHAIN_HOPS`] hops, directed, at least one trail check between them; not in a writing query nor inside `OPTIONAL MATCH`, subquery, `CALL` or loop bodies. `count(*)` after it counts the last hop without building traversers |
//! | merge point | `lazy_barrier()` right after a hop that yields vertices when the next hop continues from them (before the target's filters and `as()`); merges only traversers with equal path labels, so it is invisible (see below) |
//! | several patterns / components | another `v()` per component (a Cartesian product, not optimized yet) |
//! | `RETURN` / `RETURN *` | `gql:project(columns)` (written order, `NULL` columns kept) |
//! | `DISTINCT` | `gql:distinct()` after `gql:project` (GQL equality, decision C3: `1` and `1.0` are one value, `NULL`s are equal) |
//! | `ORDER BY` | `RETURN .. ORDER BY .. [OFFSET n] LIMIT k` without an aggregation or `DISTINCT` whose keys read no column (none names an alias, or a key is exactly an alias of a bare variable or of a property of one, read as that expression; `Lowering::sort_first`; perf wave 3 E1, provisional decision 2026-12-03): `gql:order(keys)` at the pipeline's site, then the slice, then `gql:project`, so only the kept rows are projected (the `top_k` rule bounds the sort: `gql:order("p.age DESC") [top 10].limit(10).gql:project(..)`); otherwise `gql:order(keys)` after `gql:project` (and `gql:distinct()`): a returned column is read from the row, any other variable through its path label; an alias is read only where the key names it (a substituted `LET` / `WITH` variable of the same name stays the variable). After `gql:aggregate` (a fresh path, no labels before it) a variable a column holds (`WITH p, count(*) AS c ORDER BY p.name`) is read from that column (`Site::ordered`), and a subquery body in a key reaches it through the row label (`as("#w<k>")`, `as("#r")` for `RETURN`, set before `gql:order` only when read) |
//! | `OFFSET n` / `LIMIT m` | `skip(n)` / `limit(m)`; a `$param` value must be a non-negative integer (checked before the run); without aggregation, `DISTINCT` and `ORDER BY` they come before `gql:project` (issue #39: one row per row, so the same slice; directly after a node scan they bound it, `v(labels: ["L"]) [stops after m]`, so the scan stops early) |
//! | `LET x = expr`, a `WITH` that only projects | no step: the binder substitutes the definition, so the query lowers like the same query written without it (pushdown included) |
//! | `FILTER cond`, the `WHERE` of a projecting `WITH` | conjuncts like `WHERE`: `has()` / `gql:filter` where their bindings are bound |
//! | materializing `WITH` (aggregate, `DISTINCT`, `ORDER BY`, `OFFSET`, `LIMIT`; decision C2) | its result pipeline as for `RETURN` (`gql:project`, `gql:distinct()`, `gql:order`, `skip`, `limit`), then its `WHERE` as `gql:filter` on the row map (after `LIMIT`), then `as("#w<k>")` only when a later step reads the row after leaving it |
//! | a later `MATCH` continuing from a `WITH` column | `gql:bind("a")` (moves to the element the column holds; `NULL` or not an element: no row); a join, edge join or trail check against a column is `gql:filter` comparing the current element with the column |
//! | `OPTIONAL MATCH` | `optional(__.<part>)`, the part's own `WHERE` inside; a row it does not match continues unchanged and its variables read `NULL` (absent labels); after it every read goes through a label (no `Binding::Current`) |
//! | a leading `OPTIONAL MATCH` | `inject(0).optional(__.v()...)`: one unit row (decision C13) |
//! | a query that starts with `FOR`, `LET`, `WITH`, `FILTER` or `RETURN` (design M1, E4) | `inject(0)` first: one unit row that holds no binding (`RETURN 1 AS x` is `inject(0).gql:project("x")`); a leading `LET` / projecting `WITH` followed by `MATCH` needs none (substituted, the `MATCH` starts the query) |
//! | `FOR x IN list` (Cypher `UNWIND list AS x`; design mechanism 2) | `gql:for("x IN list")`: one derived traverser per item, the item itself the current object (`Binding::Current` on its row, `as("x")` only when read after a later step left it, read as that label); `NULL` list no row, a non-list one row (E1) |
//! | `FOR x IN list WITH ORDINALITY i` / `WITH OFFSET i` | `gql:for(".. WITH ORDINALITY i")`: the record `{x, i}`, read like a materializing `WITH` row (`Binding::Column`, `Binding::RowColumn` through `as("#f<k>")` only when read after leaving it) |
//! | a later `MATCH` continuing from a `FOR` item (design E3) | `gql:bind("x")` (an item that is not an element of the pattern's kind, `NULL` included: no row; never a bare `out()` on the item); a join or trail check against it is `gql:filter` as for a `WITH` column |
//! | a component that is not the root scan, with an equality an id or index serves (design M3, E5: `FOR id IN $ids MATCH (n) WHERE element_id(n) = id`, `MATCH (n:person {name: x})` with an index on `person.name`, a second component `(b:person) WHERE b.name = a.boss`) | `gql:lookup("(n:person)", "name: x") [index: vertex person.name]` (`[id]` for `element_id`) in place of the mid-traversal `v()`: per row the other side of the equality is evaluated where the row stands (no label for it), then the vertex of that id, or the index slice of every scan label, each kept when GQL `=` holds (`1 = 1.0`); a value no index serves, or a storage answering no index, scans the scan labels with the same check. Then `has_label(..)` of the scan labels, the node's other conjuncts and `as()` as after a scan; the equality is not repeated as `gql:filter` |
//! | quantified edge `-[e:T]->{m,n}` (also `{m,}`, `{,n}`, `{n}`, `*`, `+`, Cypher `[e*m..n]`; plan mechanism 5) | `repeat(B)` with the bounds as modulators: `{m,n}` `repeat(B).emit(__.loops().is(P.gte(m))).times(n)` (`emit()` for `m = 1`), `{n}` `repeat(B).times(n)`, `{0,n}` `emit().repeat(B).times(n)` (the zero-length match first), no upper bound: no `times()` (trail ends the loop; `repeat.max_loops` and `traversal.max_traversers` are errors, never a cut result, design D14); an upper bound beyond `u32::MAX` is no bound; `{0}` emits no step (the far node is the near one); Cypher's empty interval `[e*2..1]` / `[e*..0]` (P0 U7) is `{0}` followed by `discard()`: no row. The body `B` is the edge hop above (`out_e(T)`, the pushed `has()`, the inline `WHERE` as `gql:filter`, either direction as the `union`) with `gql:trail([e, ..])` before `as("e")`: the edge differs from every earlier iteration and every earlier edge of the clause |
//! | path search over a quantified edge `p = ANY SHORTEST (a)-[e:T]->+(b)` (also `ALL SHORTEST`, `SHORTEST k`, `SHORTEST k GROUP`, `ANY [k]`, Neo4j-style `shortestPath()` / `allShortestPaths()`; issue #41) | `gql:shortest("ANY SHORTEST", out("T"), {1,}[, target])` in place of the `repeat()` (`Lowered::searched` at emission): the edge's direction and labels, its own conditions as an edge traversal (`__.out_e("T").has(..)`), the bounds, the far node's binding when the planner bound it before (two pinned endpoints, `Planner::pinned`: the join after it stays), and the labels the `repeat()` would set (the edge's, the inner vertices' `#gv<id>`), which the step pushes per selected trail so `Binding::Group` / `Binding::Path` read it unchanged; no merge point after it |
//! | top-level `[NOT] EXISTS { .. }` / `EXISTS ( .. )` conjunct, a Cypher pattern predicate `(a)-[:T]->()` (design M2, the 2b fast path) | `filter(__.<body>)` / `not(__.<body>)` where the planner placed the conjunct, after the element's pushed `has()`, `gql:filter` residuals and `as()` (E11); the body is the subquery's plan for the host's current element lowered onto the child from the host's site: a start at the current element needs no step (`MATCH (p:person) WHERE NOT (p)-[:created]->()` is `v(labels: ["person"]).not(__.out("created"))`, no label), a start at another import `select("a")` / `gql:bind`, a join to an import `where(P.eq("a"))`, an unanchored first component a child-leading `v()`, or `gql:lookup` when the id or an index serves an equality of it reading an import (stage 2d.T5c, as in a `CALL` body); no merge point of the lowering inside a child; an absent (`NULL`) import matches nothing (E9). At most `MAX_LOWERED_SUBQUERIES` bodies per query (a `LET` holding one is copied into every reader) |
//! | `EXISTS` / a pattern predicate anywhere else in an expression: under `OR` / `XOR` / `CASE`, in a `RETURN` / `WITH` column, an `ORDER BY` key, an aggregate's argument, a `FOR` list (design M2, the 2b hook) | no step of its own: the evaluator node `Subquery(i)` reads `Env::subquery(i)`, answered by the `gql:*` step evaluating the expression (`gql:filter`, `gql:project`, `gql:order`, `gql:aggregate`, `gql:for`), which holds the body as its child `i` (`runtime::SubqueryHost`; the profile lists it under the step as `\>` lines). A `gql:filter` hosting one on an element runs after the element's `as()` and its plain residuals (E11), so a body reading the element through its label finds it. The body is lowered from the step's site as for the fast path (an `ORDER BY` key from the row map: imports through `select()`; after an aggregation an import a column holds through `gql:bind` from the row, `Site::ordered`). A row runs a child only when its evaluation reaches it (`a OR EXISTS {..}` runs nothing when `a` is TRUE), at most once per row, on one unit of the row (short-circuiting at the first match); `EXISTS` is TRUE or FALSE, never `NULL`, and composes three-valued like any boolean |
//! | pattern comprehension `[q = (a)-->(b) WHERE cond \| expr]` (stage 2c, design M2, E13) | a hosted subquery like `EXISTS` anywhere in an expression (same hosts, same site rules, `MAX_LOWERED_SUBQUERIES`), whose body ends with `gql:value(expr)` (the `\|` part evaluated where the body ends: `Instr::Value`, hosting its own nested subqueries); the host runs the child to its end on one unit of the row and collects the values in arrival order, bulk expanded, checked against `bulk.max_expansion`, `traversal.max_materialized_bytes` and the memory budget before the list is built (`runtime::SubqueryHost`); an absent (`NULL`) import gives `[]`. `MATCH (p:person) RETURN [(p)-[:knows]->(f) \| f.name] AS l` is `v(labels: ["person"]).gql:project("l")` with the child `out("knows").gql:value("f.name")` |
//! | `COUNT { body }` (stage 2d, user decision D23, openCypher) anywhere an expression stands | a hosted subquery like a pattern comprehension (same hosts, site rules and bounds) whose child ends with `count()`: the host runs it on one unit of the row and answers its one result, the number of the body's matches (rows of a whole-query body), bulk counted, `0` for none or an absent import, never `NULL`; the optimizer's count fusions apply (`MATCH (p:person) RETURN COUNT { (p)-[:created]->() } AS c` is `v(labels: ["person"]).gql:project("c")` with the child `out("created").count()`; an uncorrelated `COUNT { MATCH (s:software) }` the child `v(labels: ["software"]).count()`) |
//! | `COLLECT { body RETURN x }` (stage 2d, D23) | a hosted subquery whose whole-query body ends with `gql:value("x")` reading its one returned column (`Binding::Column(0)` of the `RETURN` record): collected like a pattern comprehension (order of the body, its `ORDER BY` kept; `NULL` values kept; the list's limits); `[]` for an absent import |
//! | whole-query subquery body: `EXISTS { .. RETURN .. }`, `COUNT { }` / `COLLECT { }` with clauses other than `MATCH` (stage 2d) | the body (stages, `UNION`, `NEXT`, `CALL`) lowered onto the subquery's child from the host's site like a `CALL` body (`Lowering::composite`, `Start::At(site)`: no unit row, an import read where it is), without the merge points of its match pipeline; a top-level `[NOT] EXISTS` conjunct keeps the fast path (`filter(__.<body>)` / `not(__.<body>)`), everywhere else the 2b hook. Its aggregation, `DISTINCT`, `ORDER BY` / `LIMIT` run per row (an aggregating body gives a row even for no match: `EXISTS` of it is TRUE, `COUNT` 1) |
//! | trail of a single edge against a group variable | `gql:trail(["e"])` on the edge traverser (every iteration); single edges among themselves keep `where(P.neq(..))` |
//! | path variable `p = (a)-[e]->(b)` (plan mechanism 6, decision C11) | no step of its own: every node and edge of the pattern of a read path variable gets `as()` (a `WITH` column node after its `gql:bind` or join), a quantified edge also `as("#gv<id>")` on the vertex each iteration reaches (after `in_v()` / `out_v()` in the `repeat()` body); the slot reads `Binding::Path`, which assembles the path value in text order from those labels (a group reversed when walked from its far end), whichever node the planner starts at. Never `path()` (it needs full paths on every step). In an `OPTIONAL MATCH` part the path is anchored like a group variable, so a part not matched reads `NULL` |
//! | `q1 UNION [DISTINCT] q2`, `q1 UNION ALL q2` (stage 2d, design E15) | `union(__.<q1>, __.<q2>)`, each operand lowered onto its child like a query of its own (its own root scan, so its leading `v()` keeps the source pushdown and the property index; a unit operand `__.inject(0)`; its own `ORDER BY` / `OFFSET` / `LIMIT`; columns of a later operand projected in the first operand's order by the binder), the start step `g.union(..)` at the start of the query; then `gql:distinct()` for `UNION` / `UNION DISTINCT` (GQL equality, decision C3), nothing for `UNION ALL`. Each operand's `RETURN` row is a result pipeline of its own (`segments.len() + p`, row label `#r` for the first linear query, `#r<p>` for the others) |
//! | `q1 NEXT q2` (stage 2d, design E19) | after a linear query: the `WITH` it desugars to (the binder makes one pipeline). After a `UNION` block, or a `UNION` block after `NEXT`: each operand starts from the records ([`Stage::Rows`], read like the row of a materializing `WITH`: `Binding::Column` on the row, `RowColumn` through `as("#n<k>")` only when read after leaving it, `gql:bind` to continue a pattern from an element column); several operands are a mid-traversal `union()`, whose children each see every record (an aggregation in an operand reads the whole table) |
//! | `CALL (a) { body }`, `CALL (*) { .. }`, `CALL { .. }`, Cypher `CALL { WITH a .. }` (stage 2d, design mechanism 6, E16) | `flat_map(__.<body>)`: the body (a whole query: stages, `UNION`, `NEXT`) lowered onto the child from the site of the `CALL`, so it starts on the incoming row (no unit row): an import that is the current element needs no step (`Op::Resume` from it), another import is read where it is (`select("a")`, `gql:bind` from a `WITH` column, `Binding::Label` / `RowColumn` in expressions), an unanchored first component is a child-leading `v()` with its pushdown and index, or `gql:lookup` when its equality reads an import; the body's aggregation, `DISTINCT`, `ORDER BY`, `OFFSET` / `LIMIT` and `UNION` run per incoming row (`flat_map` runs the child once per traverser and multiplies its records by the bulk); an uncorrelated body runs per row too (E16). Its records continue the incoming path (outer labels stay readable); its `RETURN` row is the current object after it (`Binding::Column`), labelled `as("#c<k>")` only when a later step reads a column after leaving it; no `Binding::Current` of an outer binding after it. `MATCH (p:person) CALL (p) { MATCH (p)-->(f) RETURN f ORDER BY f.age DESC LIMIT 2 } RETURN p.name, f.name` is `v(labels: ["person"]).as("p").flat_map(__.out().gql:order("f.age DESC").limit(2).gql:project("f")).gql:project(..)` (the body's `RETURN` sorts before it projects; the `top_k` rule does not bound a sort inside a child) |
//! | `OPTIONAL CALL (a) { body }` | `optional(__.flat_map(__.<body>).as("#c<k>"))`: the row label inside, so a row the body gives no record continues unchanged and reads the returned names `NULL` (absent label); every later read of a returned name goes through `#c<k>` |
//! | `CALL folder.name(args) [YIELD ..]`, a call of a saved query (stage 3h, 3h.P0 D7) | `gql:call_query("folder/name", __.<body>)`: the saved query lowered on its own (its own text, labels and parameters, the argument values) onto the child from one fresh row (`Start::At` the default site: no `inject(0)`, the step's seed is the unit row), per incoming row its records under the yielded names (`Binding::Column` on the row, `as("#c<k>")` only when read after leaving it), as for a `CALL { }`; `OPTIONAL CALL` inside `optional(..)` with the row label; a saved query without `RETURN` (VOID) `optional(__.gql:call_query(..))`, the step emitting nothing, so each row passes on once. The resolution replaced the call by a `CALL () { RETURN NULL AS <name>, .. }` that only gives the binder and the planner its shape; its body is never lowered |
//! | parenthesized path pattern `(a) ((x)-[e:T]->(y)-[f]->(z) WHERE cond){m,n} (b)` (stage 2e, design item 9 and M5; also `*`, `+`, `?`, no quantifier) | `repeat(B)` with the modulators of a quantified edge (`?` is `{0,1}`: `emit().repeat(B).times(1)`; `{0}` no step, `b` is `a`; without a quantifier `B` inline, once). `B` is one iteration in walk order from the current element, which is the node the iteration before ended on (the merge rule: `a` for the first): `x`'s label factors, filters and `as("x")` (when read), then per body edge its 1a hop with `gql:trail([e, f, ..])` before `as("e")` (its own earlier iterations, every other body edge, the clause's other edges; without a repeating body a single edge is compared by `where(P.neq(..))`, a `?` edge always by `gql:trail`, which an absent edge passes), the node reached with its filters and `as()`, and the body conditions over several body elements as `gql:filter` right after the last of them, reading this iteration's elements (the latest occurrence of each label). Walked from `b` the body runs from its last node, hop by hop reversed. After the loop `b`'s filters and `as("b")`, or a join when `b` was bound earlier (`(a) ((x)-->(y))+ (a)`). No merge point of the lowering (every iteration labels its edges). A body variable read outside the body is a group list (`Binding::Group`, reversed when walked from `b`); with `?` a singleton, `NULL` after zero iterations; a path variable assembles the iterations from the body labels (`PathPart::Body`) |
//! | `INSERT pattern, ..` / Cypher `CREATE` (stage 3a, design W-d, W13) | per new node in text order `gql:insert_node(labels, "{k: expr, ..}")`, then per new edge in text order `gql:insert_edge(label, from, to, "{..}")`, each followed by its element's `as()` only when read later (D11): the first step reads the row before the clause, each later one runs on the element created just before (an edge's end inserted right before it is `Binding::Current`, another end a label, a `WITH` column or a `FOR` item as for any read); per row and per unit of bulk one element, emitted with bulk 1; the values' subqueries hosted by the step (`runtime::SubqueryHost`). `MATCH (p:person) INSERT (p)-[:R]->(:Q)` is `v(labels: ["person"]).as("p").gql:insert_node(["Q"]).gql:insert_edge("R", "p", "(#2)").discard()`. A leading `INSERT` starts from the unit row `inject(0)` (M1). After the clause the last element created is the current element; later clauses (`MATCH`, `RETURN`, ...) see the writes (the step-at-a-time executor: each step consumes its whole input before the next runs, so a clause never reads its own writes, W13) |
//! | `FINISH`, a query ending in a write clause (design W2) | `discard()` in place of the result pipeline: no row |
//! | `CALL { .. }` whose body ends in `FINISH` or a write (a unit subquery, design W3), also `OPTIONAL CALL` | `optional(__.<body>.discard())`: the body runs per row, the row passes on unchanged with its current element |
//! | a query that writes (design W15) | no merge point of the lowering (the executor never merges a mutating plan); the optimizer's general `lazy_barrier` rule still places its pass-through `lazy_barrier()` between adjacent vertex steps, as in a Gremlin write |
//! | group variable `e` read outside its element | `Binding::Group`: every occurrence of `as("e")` as a list in text order (reversed when walked from the far end), `[]` for a zero-length match; inside an `OPTIONAL MATCH` part anchored on the part's witness node, or on `as("#o<k>")` at the end of a part without a new node, so a part not matched reads `NULL` |
//!
//! # Path labels (design D11)
//!
//! A binding gets `as()` only when something reads it while it is not the current element: a
//! filter over several bindings, a `RETURN` column after a later scan moved on, an `ORDER BY`
//! key (which runs on the row map), or a reason of the plan (join, trail, branch). An
//! expression reading the current element reads it directly (`Binding::Current`), with no path
//! label at all, so `MATCH (p:person) RETURN p.name` records no path and keeps bulk merging.
//!
//! # Merge points (Phase 0 outcome 1)
//!
//! `LazyBarrierRule` never places a merge point across an `as()` or a filter, so the lowering
//! places its own `lazy_barrier()` between two hops (the global rule stays unchanged, so Gremlin
//! plans do not move). Merging is sound there: the merge key keeps traversers with different path
//! labels apart, the step passes everything through under full paths, a sack merge operator or
//! `bulk.one`, and it merges only where the next hop's fan-out pays for it. It pays off where the
//! middle node is not read and no edge before it is labelled; a trail check against an earlier
//! edge of the same `MATCH` (edges with overlapping label sets) labels that edge and keeps the
//! traversers apart, unless the hops become one `gql:chain` (issue #38: the edges then live on
//! the step's stack, never on a path).
//!
//! A materializing `WITH` column is read from its row: `Binding::Column` while the row is the
//! current object, `Binding::RowColumn` through the row label after a later step left it.
//!
//! # Not yet
//!
//! The phase 2 anchor ([`Op::Anchor`], a `gql()` continuing a traversal) fails with
//! [`GqlErrorKind::NotYet`]; stage 1a never plans one. The constructs still out of scope are
//! refused by the parser (`EXCEPT`, the E17 forms of a parenthesized path pattern, the path
//! search forms other than one edge, ...) and the binder. Every construct the binder accepts lowers (stage 2d.T5c
//! lowered `COUNT { }`, `COLLECT { }` and whole-query subquery bodies, stage 2e.T4
//! parenthesized path patterns). A component that is not the
//! root scan and has no equality an id or index serves stays a mid-traversal `v()` plus filters
//! per row (design E5).
//!
//! # Aggregation
//!
//! An aggregating `RETURN` / `WITH` ([`ResultOp::Aggregate`]) is `gql:aggregate` in place of
//! `gql:project`: its columns are compiled by `aggregate::compile_aggregating` (a column without
//! an aggregate call is a grouping key), and `DISTINCT`, `ORDER BY`, `OFFSET` and `LIMIT` follow
//! it as after `gql:project`. Its output rows are generated traversers (fresh paths), so an
//! aggregating `WITH` row read later is labelled `#w<k>` like any materializing `WITH` row.
//!
//! Whole-pattern counts (issue #20). The binder writes `count(x)` of a never-`NULL` variable as
//! `count(*)` (`bind::Binder::count_rows`), so the aggregation reads no label for `x`. At the
//! top of a read query, an aggregation whose every column is `count(*)` ([`counts_rows`])
//! right after a node scan and its filters (`has_label`, pushed `has()`) is emitted as
//! `count()` followed by `gql:project` of the count ([`Instr::CountRow`],
//! [`Lowered::whole_count`]), which the optimizer's `count_pushdown` answers from the
//! statistics or an index: `MATCH (n:L) RETURN count(n)` is
//! `v(labels: ["L"]).count().gql:project("..")`. After a scan of an unconstrained node, one
//! directed hop with nothing on the edge but pushed `has()` conditions and an unconstrained node
//! reached, the scan and the hop become `e()` plus the edge labels and those conditions:
//! `MATCH ()-[r:T]->() RETURN count(r)` is `e(labels: ["T"]).count().gql:project("..")`, and
//! `MATCH ()-[r:T]->() WHERE r.w > 90 RETURN count(r)` is
//! `e(labels: ["T"]).has("w", P.gt(90)).count().gql:project("..")` (issue #37: a paged scan of
//! edges, `traversal/source/paged.rs`); it reads edges only (`Read` on edges, like
//! `g.e().count()`), never the endpoints. Every other aggregation stays `gql:aggregate`
//! (either direction: a self-loop counts once, every other edge twice; longer patterns,
//! subquery and `CALL` bodies, writing queries).

use std::sync::Arc;

use super::aggregate::{AggregateCall, Aggregating, compile_aggregating};
use super::ast::{
    BinaryOp, CallArgs, EdgeDirection, Expr, ExprKind, Identifier, LabelExpr, Literal, MapEntry,
    PathSearch, PathSelector, ProjectionItem, Quantifier, QueryEnd, SearchForm, SortDirection,
    SubqueryKind,
};
use super::bind::{
    BindingId, BindingKind, BoundCall, BoundComposite, BoundInsert, BoundLinear, BoundMerge,
    BoundQuery, BoundRemoveKind, BoundSetItem, BoundSetKind, BoundStep, BoundWrite, Column,
    ColumnRef, Conjunct, Count, DeleteKind, InsertProperty, Predicate, Segment, SortKey,
    TargetKind, WriteTarget, bind_with_parameters,
};
use super::eval::{Kind, Scope, Value, check_condition, compile};
use super::lexer::Span;
use super::parser::parse;
use super::plan::{
    CallStage, CompositePlan, ElementFilters, Expand, ForStage, GroupExpand, Labelling,
    LogicalPlan, Lookup, LookupBy, Materialize, Op, PipelinePlan, PushOp, PushOperand, Pushdown,
    ResultOp, Stage, SubqueryUse, UnionPlan, WriteStage, and_factors, exists_conjunct,
    label_disjuncts,
};
#[cfg(feature = "script")]
use super::planner::NoFacts;
use super::planner::{StorageFacts, plan};
#[cfg(any(test, feature = "script"))]
use super::procedure::NoProcedures;
use super::procedure::{
    Procedures, ResolvedCall, Resolver, StorageProcedures, has_procedures, resolve,
};
use super::runtime::{Binding, GqlElement, MAX_HOSTED_SUBQUERIES, PathPart, RowExpr, eval_error};
use super::template::{self as slots, parameter};
use crate::error::{GqlErrorBuilder, GqlErrorKind, GqlHelpTopic, TraverserError};
use crate::graph::GraphStorage;
use crate::traversal::step::GraphStep;
use crate::traversal::step::flatbarrier_steps::step_barrier::lazy_barrier_step;
use crate::traversal::step::flatbarrier_steps::step_gql_aggregate::GqlAggregateColumn;
use crate::traversal::step::flatbarrier_steps::step_gql_delete::GqlDeleteTarget;
use crate::traversal::step::flatbarrier_steps::step_gql_order::GqlSortKey;
use crate::traversal::step::flatmap_steps::step_gql_bind::GqlBindCheck;
use crate::traversal::step::flatmap_steps::step_gql_call_query::GqlCallQuery;
use crate::traversal::step::flatmap_steps::step_gql_chain::{
    GqlChainHop, MAX_CHAIN_HOPS, gql_chain_step,
};
use crate::traversal::step::flatmap_steps::step_gql_for::GqlOrdinal;
use crate::traversal::step::flatmap_steps::step_gql_lookup::{GqlLookup, GqlLookupKey};
use crate::traversal::step::flatmap_steps::step_gql_shortest::{
    GqlSearchSelector, GqlShortest, gql_shortest_step,
};
use crate::traversal::step::map_steps::step_gql_project::GqlColumn;
use crate::traversal::step::sideeffect_steps::step_gql_insert_edge::GqlEndpoint;
use crate::traversal::step::sideeffect_steps::step_gql_insert_node::GqlInsertProperty;
use crate::traversal::step::sideeffect_steps::step_gql_merge::GqlMerge;
use crate::traversal::step::sideeffect_steps::step_gql_remove::GqlRemoveItem;
use crate::traversal::step::sideeffect_steps::step_gql_set::{GqlSetItem, GqlWriteTarget};
use crate::traversal::workload_key::WorkloadKey;
use crate::value::predicate::TextRegex;
use crate::value::{Number, P, PValue};
use crate::{
    AnonymousTraversal, ArgStrings, CompactString, ElementKind, ElementProperty,
    GraphTraversalSource,
};

impl<'g, S: GraphStorage + 'g> GraphTraversalSource<'g, S> {
    /// Runs a GQL query (ISO/IEC 39075, feature `gql`): `MATCH` and `OPTIONAL MATCH`
    /// patterns, `WHERE`, the linear pipeline `LET`, `FILTER`, `WITH` (Cypher) and `FOR x IN
    /// list [WITH ORDINALITY i]` (Cypher `UNWIND list AS x`), a query that starts without
    /// `MATCH` (`RETURN 1 + 2 AS x`, `FOR id IN $ids MATCH ..`), `RETURN`
    /// (mandatory; `RETURN *` returns every named variable), `ORDER BY`, `OFFSET` (Cypher `SKIP`)
    /// and `LIMIT`, and the aggregates `count`, `sum`, `avg`, `min`, `max` and `collect_list`
    /// (Cypher `collect`) in `RETURN` and `WITH`, grouped by the items without an aggregate
    /// (NULL skipped except by `count(*)`), and quantified edges (`-[e:knows]->{1,3}`, `*`, `+`,
    /// Cypher `[e:knows*1..3]`) with trail semantics (no edge twice in one match; the edge
    /// variable is the list of the edges), and path variables (`MATCH p = (a)-->(b) RETURN p`,
    /// `path_length(p)`, Cypher `length(p)`; a path is the Gremlin path value), and the write
    /// clauses `INSERT` (Cypher `CREATE`) of node and directed edge patterns, `SET` (a property
    /// `n.k = expr`, all properties `n = {..}`, Cypher's merge `n += {..}`, labels `n:A`) and
    /// `REMOVE` (`n.k`, `n:A`), each once per incoming row; a `NULL` value removes the
    /// property; `DELETE` of nodes, edges, paths and lists of them (a node with edges only
    /// with `DETACH DELETE` or with its edges in the same clause, checked per clause); Cypher's
    /// `MERGE` (a compatibility form: per row every match of its one pattern, or the whole
    /// pattern created, each row seeing the earlier rows' creations, with `ON CREATE SET` /
    /// `ON MATCH SET` items); a query
    /// may end with its write clause or `FINISH` (no rows) or `RETURN` what it wrote. Reading
    /// an element deleted earlier in the query is an error, and so is returning it: a
    /// deliberate deviation from Neo4j, which returns it (book `gql/semantics.md`, section DELETE).
    /// Use [`Self::gql_with`] for a query with `$parameters`.
    ///
    /// A writing query runs on a writable source (`graph.traversal_mut()`), as one unit like
    /// any traversal: a failing row leaves nothing. On a read source (`graph.traversal()`) it
    /// fails exactly like a Gremlin write does there. It asks `Create` on the labels it inserts,
    /// like `add_v()` / `add_e()`, `Update` on the elements `SET` / `REMOVE` change, like
    /// `property()` / `add_label()`, and `Delete` on what `DELETE` removes, like `drop()`; a
    /// `MERGE` asks `Create` for what it can create, `Update` for its `ON` items and `Read` for
    /// its search, whether a row finds or creates.
    ///
    /// Every result is one map per row: the keys are the column names (the `AS` alias, else the
    /// expression as written) in written order, a missing property is a `null` value (never a
    /// missing key), and a returned node or edge stays the live element, so Gremlin steps may
    /// follow (`select("p").out("knows")`). `WHERE` uses three-valued logic: a row passes only
    /// when the condition is TRUE (a missing property, a stored `null` and a comparison across
    /// types are NULL). Without `ORDER BY` the row order is unspecified. `ORDER BY` sorts `NULL`
    /// last ascending and first descending.
    ///
    /// The query is compiled into ordinary steps (`.profile()` shows them, with internal
    /// `gql:*` steps where Gremlin has no equivalent), so property indexes, the optimizer,
    /// limits and permissions apply as to a Gremlin traversal. A query that does not parse or
    /// bind fails before the traversal runs, with a [`TraverserError::Gql`] carrying the
    /// GQLSTATUS code and a caret under the offending text; building the traversal itself never
    /// fails. `gql()` starts a traversal: called after other steps, the traversal fails the
    /// same way.
    ///
    /// ```
    /// use graphersal::prelude::*;
    ///
    /// let graph = TraversalGraph::tinkerpop_modern();
    /// let rows = graph
    ///     .traversal()
    ///     .gql("MATCH (p:person) WHERE p.age > 30 RETURN p.name AS name ORDER BY name")
    ///     .select("name")
    ///     .to_list()
    ///     .unwrap();
    /// assert_eq!(rows, ["josh".into(), "peter".into()]);
    ///
    /// // An error fails the traversal before it runs, even on an empty graph.
    /// let empty = TraversalGraph::new();
    /// let error = empty.traversal().gql("MATCH (p) RETRUN p").to_list().unwrap_err();
    /// assert!(matches!(error.root_cause(), TraverserError::Gql { .. }));
    ///
    /// // A write: one fruit per matched person, then read back.
    /// let mut graph = TraversalGraph::tinkerpop_modern();
    /// graph
    ///     .traversal_mut()
    ///     .gql("MATCH (p:person {name: 'marko'}) INSERT (p)-[:likes]->(:fruit {name: 'apple'})")
    ///     .iterate()
    ///     .unwrap();
    /// let liked = graph
    ///     .traversal()
    ///     .gql("MATCH (:person)-[:likes]->(f:fruit) RETURN f.name AS fruit")
    ///     .select("fruit")
    ///     .to_list()
    ///     .unwrap();
    /// assert_eq!(liked, ["apple".into()]);
    /// ```
    pub fn gql(self, query: &str) -> Self {
        self.gql_with(
            query,
            std::iter::empty::<(CompactString, ElementProperty)>(),
        )
    }

    /// Runs a GQL query with parameter values: `$name` in the query reads the value given
    /// for `name` (a value, never query text). A parameter the query reads but `params` lacks
    /// fails the traversal before it runs; unused parameters are ignored. Otherwise as
    /// [`Self::gql`].
    ///
    /// ```
    /// use graphersal::prelude::*;
    ///
    /// let graph = TraversalGraph::tinkerpop_modern();
    /// let ages = graph
    ///     .traversal()
    ///     .gql_with(
    ///         "MATCH (p:person {name: $name}) RETURN p.age AS age",
    ///         [("name", ElementProperty::from("marko"))],
    ///     )
    ///     .select("age")
    ///     .to_list()
    ///     .unwrap();
    /// assert_eq!(ages, [ElementProperty::from(29)]);
    /// ```
    pub fn gql_with<I, K, V>(self, query: &str, params: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<CompactString>,
        V: Into<ElementProperty>,
    {
        let params: Vec<(CompactString, ElementProperty)> = params
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
        self.gql_in_catalog(query, &params, None)
    }

    /// [`Self::gql_with`] whose calls of saved queries (stage 3h) are looked up in `catalog`
    /// instead of this source's own storage (the script layer lowers a query on a scratch
    /// graph to see whether it writes, with the real graph's catalog).
    pub(crate) fn gql_in_catalog(
        self,
        query: &str,
        params: &[(CompactString, ElementProperty)],
        catalog: Option<&dyn Procedures>,
    ) -> Self {
        if !self.steps.is_empty() {
            return self.gql_error(not_at_start(query));
        }
        let lowered = (|| {
            let facts = StorageFacts::from_storage(&self.storage)?;
            let own = StorageProcedures::new(&self.storage);
            let procedures = catalog.unwrap_or(&own);
            let resolver = Resolver::new(procedures, &facts);
            // Debug builds with `GRAPHERSAL_GQL_CACHE_CHECK` set: prepare cold first, so the
            // form that runs is the warm one (`cache` module docs).
            #[cfg(debug_assertions)]
            if super::cache::check_mode() {
                let _ = prepare_cached::<S>(query, params, &resolver);
                let _ = own.take_error();
            }
            let lowered = prepare_cached::<S>(query, params, &resolver);
            // A catalog read that failed: the storage's error, not a "no such query".
            match own.take_error() {
                Some(err) => Err(TraverserError::from(err)),
                None => lowered,
            }
        })();
        match lowered {
            Ok((lowered, key)) => {
                let columns = Arc::clone(&lowered.result_columns);
                let mut source = lowered.emit(self);
                source.gql_columns = Some(columns);
                // The plan is the template's: its query-statistics key is kept with it.
                source.workload_key = key;
                source
            }
            Err(error) => self.v(None).gql_error(error),
        }
    }
}

/// The error of `gql()` called after other steps (a start step in this version, design D4).
fn not_at_start(query: &str) -> TraverserError {
    GqlErrorBuilder::new(
        GqlErrorKind::NotYet,
        0..query.len(),
        "gql() starts a traversal in this version; it cannot follow other steps",
    )
    .alternative(start_with_gql(query))
    .into_error(query)
}

/// The advice of a `gql()` that does not start the traversal, built from its `query`: start
/// with it, express what the steps before it selected in the pattern, and continue with Gremlin
/// steps after it.
pub(crate) fn start_with_gql(query: &str) -> String {
    format!(
        "start the traversal with it, as in g.gql({}), and write what the steps before it \
         selected as the MATCH pattern and its WHERE condition; Gremlin steps may follow it, as \
         in g.gql(\"MATCH (p:person) RETURN p\").select(\"p\").out(\"created\")",
        crate::value::literal::rhai_string(query)
    )
}

/// `name` as the key of a Rhai object map literal: bare when it is an identifier, quoted
/// otherwise (a back-quoted GQL parameter name may hold any character).
pub(crate) fn rhai_map_key(name: &str) -> String {
    let identifier = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if identifier {
        name.to_string()
    } else {
        crate::value::literal::rhai_string(name)
    }
}

/// Where a step runs: the binding the traverser stands on (read as `Binding::Current`) and the
/// materializing `WITH` or `FOR` whose row is the current object (its columns read as
/// `Binding::Column`; the item of a `FOR` without an ordinal, which is the row itself, as
/// `Binding::Current`). Every other binding is read through its path label, a column of a row
/// left behind through the row's label (`Binding::RowColumn`; the item of a `FOR` without an
/// ordinal as `Binding::Label` of its row label).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Site {
    /// The binding the traverser stands on.
    current: Option<BindingId>,
    /// The segment of the materializing `WITH` or `FOR` whose row is the current object (the
    /// `RETURN` row: `segments.len()`, see [`Site::ordered`]).
    row: Option<usize>,
    /// The `OPTIONAL MATCH` segment whose part the step runs in: a group variable of that part
    /// reads its list there without the part's anchor (the part matched so far).
    part: Option<usize>,
    /// The aggregating result pipeline (a materializing `WITH` segment, or `segments.len()`
    /// for `RETURN`) whose `ORDER BY` the step serves, a key or a subquery body the key holds.
    /// `gql:aggregate` starts every output on a fresh path, so the labels of the bindings
    /// before it are gone: a binding one of its columns holds (`WITH p, count(*) AS c ORDER
    /// BY p.name`) is read from that column, `Binding::Column` on the row
    /// (`row == ordered`), `Binding::RowColumn` through the row label after leaving it.
    ordered: Option<usize>,
    /// Inside the body of a parenthesized path pattern (stage 2e): a body variable is one
    /// element there (this iteration's, `Binding::Label` of its latest occurrence), not the
    /// list it is outside the body.
    body: bool,
    /// Inside the create child of the `MERGE` of this segment (stage 3e): the clause's record
    /// columns are the elements its insert chain creates, read through their own path labels
    /// (the one the traverser stands on `Binding::Current`), its path variable assembled from
    /// the labels of the pattern's elements ([`Lowered::created_paths`]).
    creating: Option<usize>,
}

impl Site {
    /// On the element of binding `id`.
    fn on(id: BindingId) -> Self {
        Site {
            current: Some(id),
            row: None,
            part: None,
            ordered: None,
            body: false,
            creating: None,
        }
    }

    /// On the element of body binding `id` inside the body of a parenthesized path pattern
    /// (see [`Site::body`]).
    fn in_body(id: BindingId) -> Self {
        Site {
            body: true,
            ..Site::on(id)
        }
    }

    /// On the row of the materializing `WITH` or `FOR` of segment `segment`.
    fn row(segment: usize) -> Self {
        Site {
            current: None,
            row: Some(segment),
            part: None,
            ordered: None,
            body: false,
            creating: None,
        }
    }

    /// On the row of the aggregating result pipeline `result` (see [`Site::ordered`]): its
    /// `ORDER BY`.
    fn ordered(result: usize) -> Self {
        Site {
            current: None,
            row: Some(result),
            part: None,
            ordered: Some(result),
            body: false,
            creating: None,
        }
    }

    /// Away from the row of `ORDER BY` of `site` (a step of a subquery body it holds, a row
    /// check): keeps only [`Site::ordered`].
    fn away(site: Site) -> Self {
        Site {
            ordered: site.ordered,
            ..Site::default()
        }
    }

    /// On the element of binding `id` inside the create child of a `MERGE` (`creating`, see
    /// [`Site::creating`]); [`Site::on`] outside one.
    fn created(id: BindingId, creating: Option<usize>) -> Self {
        Site {
            creating,
            ..Site::on(id)
        }
    }
}

/// One step of the lowered plan, every fallible part already done.
enum Instr<S: GraphStorage> {
    /// `v()`.
    Scan,
    /// `gql:lookup(..)` with its value read at `site` (an [`Op::Lookup`], design M3).
    Lookup { lookup: GqlLookup<S>, site: Site },
    /// `inject(0)`: the one unit row a query that does not start with `MATCH` starts from
    /// (decision C13, design M1).
    Unit,
    /// `has_label(labels)`.
    HasLabel(Vec<String>),
    /// `has_id(id)` right after a scan: an `element_id(n) = 'id'` equality to a string constant
    /// or parameter, which `has_id_pushdown` folds into `v("id")` (a point lookup); the
    /// conjunct's own `gql:filter` still follows. In a template (perf wave 3 E3) the id of a
    /// `$parameter` is a slot: the parameter's name.
    HasId(String, Option<CompactString>),
    /// `has_id(ids)` right after the scan for an `element_id(n) IN e` conjunct (`e` a list of
    /// string constants or a `$parameter` holding such a list, read exactly by a template); the
    /// conjunct's own `gql:filter` still follows.
    HasIds(Vec<String>),
    /// `has(key, predicate)`; in a template a predicate of a `$parameter` is a slot
    /// ([`PushSlot`]).
    Has(String, P<PValue>, Option<PushSlot>),
    /// `gql:filter(condition)` at `site`, hosting the bodies of the subqueries the condition
    /// holds (the 2b hook: `EXISTS` under `OR`, `CASE`, ...).
    Filter {
        condition: RowExpr<S>,
        site: Site,
        subqueries: Bodies<S>,
    },
    /// `gql:filter(condition)` comparing the current element (the extra slot after the
    /// bindings) with a materializing `WITH` column binding: a join, an edge join or a trail
    /// check against an element the row holds, which has no path label of its own (or, at a
    /// site with [`Site::ordered`], a binding an aggregating projection's column holds).
    RowCheck(RowExpr<S>, Site),
    /// `as(label)` of the binding, emitted only when a label is needed.
    Label(BindingId),
    /// `as("#w<k>")` of the row of the materializing `WITH` of segment `k` (of a `FOR`:
    /// `as("#f<k>")` on its record, `as("x")` on the item itself without an ordinal), emitted
    /// only when a later step reads the row after leaving it (`Binding::RowColumn`).
    RowLabel(usize),
    /// `gql:for(variable IN list)` at `site` (`FOR` / `UNWIND`, design mechanism 2).
    For {
        list: RowExpr<S>,
        site: Site,
        variable: CompactString,
        ordinal: Option<GqlOrdinal>,
        subqueries: Bodies<S>,
    },
    /// `gql:project(columns)` at `site`; `returning` for the `RETURN` that ends a query
    /// holding a `DELETE` (a column holding a removed element is the W28 error, stage 3d).
    Project {
        columns: Vec<GqlColumn<S>>,
        site: Site,
        subqueries: Bodies<S>,
        returning: bool,
    },
    /// `gql:aggregate(keys, aggregates, columns)` at `site`: an aggregating `RETURN` / `WITH`;
    /// `returning` as for [`Instr::Project`].
    Aggregate {
        columns: Vec<GqlAggregateColumn<S>>,
        calls: Vec<AggregateCall<GqlElement<S>>>,
        site: Site,
        subqueries: Bodies<S>,
        returning: bool,
        /// When every column is `count(*)` (issue #20): the columns of the
        /// [`Instr::CountRow`] that stands for it in a whole-pattern count
        /// ([`Lowered::whole_count`]).
        counting: Option<Vec<GqlColumn<S>>>,
    },
    /// `gql:distinct()` (GQL equality, decision C3).
    Distinct,
    /// `gql:order(keys)`, on the row map of the `gql:project` / `gql:aggregate` before it
    /// (`columns` columns), at `site` (`Site::default()`, or [`Site::ordered`] after an
    /// aggregation).
    Order {
        keys: Vec<GqlSortKey<S>>,
        columns: usize,
        site: Site,
        subqueries: Bodies<S>,
    },
    /// `skip(n)`.
    Skip(usize),
    /// `limit(n)`.
    Limit(usize),
    /// One pattern edge walked from the current vertex ([`Op::Expand`]); see [`Hop`].
    Hop(Hop<S>),
    /// `gql:chain(hops)`: a run of single hops walked in one step, with their trail checks and
    /// the join closing a cycle back to the run's first node (issue #38,
    /// [`Lowering::fuse_chains`]); `original` is what it replaced, emitted instead when the
    /// step cannot be built.
    Chain {
        hops: Vec<GqlChainHop>,
        closed: bool,
        original: Vec<Instr<S>>,
    },
    /// `repeat(__.<body>)` with the modulators of `quantifier` (as for a quantified edge,
    /// [`Lowered::looped`]): the body of a quantified parenthesized path pattern (stage 2e,
    /// [`Op::Group`]), one iteration from the node the iteration before ended on.
    Repeat {
        body: Vec<Instr<S>>,
        quantifier: Quantifier,
    },
    /// `select(label)`: back to a binding labelled earlier (a branch of the pattern, a later
    /// segment starting at a node bound before it).
    Select(BindingId),
    /// `gql:bind(name)`: moves to the element a materializing `WITH` column binding holds, read
    /// at `site` (a later segment starting at it, a branch back to it).
    Bind {
        id: BindingId,
        site: Site,
        name: CompactString,
        kind: ElementKind,
        /// The run-time kind check of a value column written as a pattern element
        /// ([`bind::Binding::checked`](crate::gql::bind::Binding)).
        check: Option<Arc<GqlBindCheck>>,
    },
    /// `where(P.eq(label))`: the current element is the one bound earlier to the binding (a
    /// join: a cycle closing, a node or edge variable repeated).
    Same(BindingId),
    /// `where(P.neq(label))`: the current edge differs from an earlier edge (trail).
    Differs(BindingId),
    /// `gql:trail(labels)`: the current edge differs from every occurrence of these bindings'
    /// labels (trail against a group variable, or the trail check in the body of a quantified
    /// edge, its own label included; plan mechanism 5).
    Trail(Vec<BindingId>),
    /// `as("#o<k>")` at the end of the part of `OPTIONAL MATCH` segment `k` that binds no new
    /// node: the anchor that tells a part not matched (its group variables `NULL`) from a
    /// zero-length match (`[]`); emitted only when a group variable of the part is read.
    PartLabel(usize),
    /// A merge point (`lazy_barrier()`) right after a hop whose next hop walks `direction`
    /// over `labels` (the step the merge point judges its fan-out with).
    Merge {
        direction: EdgeDirection,
        labels: Option<Vec<String>>,
    },
    /// `optional(__.<steps>)`: the part of an `OPTIONAL MATCH` (plan mechanism 4).
    Optional(Vec<Instr<S>>),
    /// `union(__.<operand>, ..)`: the operands of a `UNION` block (stage 2d, design E15), each
    /// lowered onto its child like a query of its own; the start step `g.union(..)` when the
    /// block starts the query.
    Union(Vec<Vec<Instr<S>>>),
    /// `flat_map(__.<body>)`: the body of a `CALL { }` (stage 2d, design mechanism 6), lowered
    /// onto the child from the site of the `CALL`; per incoming row its records, which continue
    /// the incoming path. An `OPTIONAL CALL` is this inside an [`Instr::Optional`].
    Call(Vec<Instr<S>>),
    /// `gql:call_query("folder/name")` (stage 3h): a call of a saved query, its body lowered
    /// on its own ([`CallQuery`]). The passes over the caller's instructions never enter it:
    /// it reads nothing of the caller's row.
    CallQuery(Box<CallQuery<S>>),
    /// `filter(__.<body>)` (`not(__.<body>)` when `negated`): a top-level `[NOT] EXISTS`
    /// conjunct or pattern predicate, the subquery body lowered onto the child from the host's
    /// site (design M2, the 2b fast path); the child short-circuits at its first match.
    Exists { negated: bool, body: Vec<Instr<S>> },
    /// `gql:value(expr)` at `site`: the last step of a pattern comprehension's body, its `|`
    /// part (stage 2c); the host collects the values into the list.
    Value {
        expr: RowExpr<S>,
        site: Site,
        subqueries: Bodies<S>,
    },
    /// `count()`: the last step of a `COUNT { }` body (stage 2d): the host answers the count of
    /// the body's matches or rows, bulk counted.
    Count,
    /// `gql:project(columns)` right after a [`Instr::Count`] standing for an aggregating
    /// projection whose every column is `count(*)` (issue #20, [`Lowered::whole_count`]): each
    /// column reads the count, the current object (the extra slot after the bindings);
    /// `returning` as for [`Instr::Project`].
    CountRow {
        columns: Vec<GqlColumn<S>>,
        returning: bool,
    },
    /// `gql:value(column)`: the last step of a `COLLECT { }` body (stage 2d), the one column of
    /// the body's `RETURN` record (the current object, `Binding::Column(0)`, `expr` its slot
    /// 0); the host collects the values into the list.
    Collect(RowExpr<S>),
    /// `gql:insert_node(labels, properties)` at `site` (stage 3a): one new node of an `INSERT`
    /// per row, its values read at `site`, hosting the subqueries they hold.
    InsertNode {
        labels: Vec<CompactString>,
        properties: Vec<GqlInsertProperty<S>>,
        site: Site,
        subqueries: Bodies<S>,
    },
    /// `gql:insert_edge(label, from, to, properties)` at `site` (stage 3a): one new edge of an
    /// `INSERT` per row, its ends and values read at `site`.
    InsertEdge {
        label: CompactString,
        from: InsertEnd,
        to: InsertEnd,
        properties: Vec<GqlInsertProperty<S>>,
        site: Site,
        subqueries: Bodies<S>,
    },
    /// `gql:set(items)` at `site` (stage 3c): the items of one `SET` clause on every row, their
    /// targets (`targets`, item order) and values read at `site`, hosting the subqueries the
    /// values hold. The targets' bindings are set at emission ([`set_targets`]).
    Set {
        items: Vec<GqlSetItem<S>>,
        targets: Vec<BindingId>,
        site: Site,
        subqueries: Bodies<S>,
    },
    /// `gql:remove(items)` at `site` (stage 3c): the items of one `REMOVE` clause on every row,
    /// their targets (`targets`, item order) read at `site`.
    Remove {
        items: Vec<GqlRemoveItem>,
        targets: Vec<BindingId>,
        site: Site,
    },
    /// `gql:delete(targets)` at `site` (stage 3d): one `DELETE` clause (`keyword` its keywords
    /// as written, `detach` for `DETACH`) on all rows at once, its targets read at `site`,
    /// hosting the subqueries they hold; the rows pass on unchanged.
    Delete {
        keyword: Span,
        detach: bool,
        targets: Vec<GqlDeleteTarget<S>>,
        site: Site,
        subqueries: Bodies<S>,
    },
    /// `gql:merge(..)` (stage 3e): one `MERGE` clause ([`Upsert`]).
    Upsert(Box<Upsert<S>>),
    /// `discard()`: the end of a pipeline ending in `FINISH` or a write clause (stage 3a, design
    /// W2): every row has done its work, none is returned. Also the edge of Cypher's empty
    /// interval `*2..1` (P0 U7): no row passes.
    Discard,
}

/// The slot of a pushed comparison with a `$parameter` ([`Instr::Has`]): the predicate is
/// made again from each call's value ([`pushed_predicate`]).
#[derive(Debug, Clone)]
struct PushSlot {
    /// The parameter.
    name: CompactString,
    /// The comparison.
    op: PushOp,
}

/// A lowered call of a saved query ([`Instr::CallQuery`], stage 3h, design D7 of 3h.P0).
struct CallQuery<S: GraphStorage> {
    /// The saved query's name (`Execute` names it).
    name: CompactString,
    /// Its folder and name, for the profile.
    path: CompactString,
    /// Its body, lowered on its own from one fresh row ([`Start::At`] the default site).
    callee: Lowered<S>,
    /// Per yielded column: its name in the caller and the callee's column it holds.
    outputs: Vec<(CompactString, usize)>,
    /// The callee returns no record: the step runs it and emits nothing (it stands inside
    /// `optional()`, which passes the row on).
    unit: bool,
}

/// A lowered `MERGE` ([`Instr::Upsert`], stage 3e, design W30-W37): per incoming row the
/// records of the match child, else the one record of the create child, then the `ON MATCH` /
/// `ON CREATE` items on each record; the rows after it are the records.
struct Upsert<S: GraphStorage> {
    /// The match child: the synthesized body lowered from [`Upsert::site`], ending in the
    /// `gql:project` of the record.
    matcher: Vec<Instr<S>>,
    /// The create child: the create template's insert chain from [`Upsert::site`], ending in a
    /// `gql:project` of the same columns.
    creator: Vec<Instr<S>>,
    /// Every value of the pattern (nodes, then edges, in create order), checked on the
    /// incoming row before matching (P0 E1: a `NULL` value is 22004).
    checks: Vec<GqlInsertProperty<S>>,
    /// Where the clause runs (the incoming row): the checks read there.
    site: Site,
    /// The `ON CREATE` items in written order.
    on_create: Vec<GqlSetItem<S>>,
    /// Their targets in item order (their row bindings are set at emission).
    on_create_targets: Vec<BindingId>,
    /// The `ON MATCH` items in written order.
    on_match: Vec<GqlSetItem<S>>,
    /// Their targets in item order.
    on_match_targets: Vec<BindingId>,
    /// The record (the row of the clause's segment): the `ON` items read there.
    record: Site,
    /// The bodies of the subqueries the `ON` items' values hold, lowered from the record.
    subqueries: Bodies<S>,
    /// The path pattern as written.
    pattern: Span,
    /// Every element the create child can make, as an access request names it (P0 C7).
    create_labels: Vec<(ElementKind, Option<CompactString>)>,
}

/// One end of an edge an `INSERT` creates ([`Instr::InsertEdge`]): the node binding, its
/// variable as written (`None`: anonymous, shown by its path label) and the node pattern at
/// that end.
#[derive(Debug, Clone)]
struct InsertEnd {
    id: BindingId,
    name: Option<CompactString>,
    span: Span,
}

/// Where a linear query starts ([`Lowering::linear`]).
#[derive(Debug, Clone, Copy)]
enum Start {
    /// It starts the query: one unit row first unless it starts with `MATCH`.
    Query,
    /// It starts at this site: on the incoming row of a `CALL` body, or (`Site::default()`)
    /// with the [`Stage::Rows`] of the block before `NEXT`.
    At(Site),
}

/// The subquery bodies a `gql:*` step hosts (the 2b hook, `runtime::SubqueryHost`): body `i`
/// answers the step's subquery `i`, each lowered from the step's site.
type Bodies<S> = Vec<Vec<Instr<S>>>;

/// One walked pattern edge. The form is chosen at emission, once the labels are known: the
/// vertex step (`out(labels)`, `in(labels)`) when nothing runs on the edge traverser, else the
/// edge step, `steps` on the edge, then the vertex at the other end (`out_e(labels)..in_v()`,
/// `in_e(labels)..out_v()`). Either direction is a `union` of both, the incoming branch without
/// self-loops, so a self-loop matches once.
struct Hop<S: GraphStorage> {
    /// The node the hop starts from (`None` in the body of a parenthesized path pattern).
    from: Option<BindingId>,
    /// The direction as seen from the current vertex.
    direction: EdgeDirection,
    /// The labels of the adjacency step (`None`: any edge).
    labels: Option<Vec<String>>,
    /// The steps on the edge traverser: label factors, pushed `has()`, join and trail checks,
    /// `gql:filter`s, the edge's `as()` placeholder.
    steps: Vec<Instr<S>>,
    /// The quantifier of a quantified edge: the hop is the body of a `repeat()` (see
    /// [`Lowered::quantified`]).
    quantifier: Option<Quantifier>,
    /// The group variable of a quantified edge: the vertex each iteration reaches gets its
    /// inner label (`as("#gv<id>")`) when a path variable reads the group.
    inner: Option<BindingId>,
    /// The path search of a quantified edge written with one (issue #41): the hop is one
    /// `gql:shortest` step in place of the `repeat()`.
    search: Option<HopSearch>,
}

/// The path search of a [`Hop`] (issue #41).
#[derive(Clone)]
struct HopSearch {
    /// The search as written.
    search: PathSearch,
    /// The far node when it was bound before the search, with the site the search starts at
    /// (its binding is read there, away from the current element).
    target: Option<(BindingId, Site)>,
}

/// What a whole-pattern count scans ([`Lowered::whole_count`], issue #20).
enum CountScan {
    /// The instructions before the aggregation as lowered (a node scan and its filters, hops,
    /// joins, `OPTIONAL MATCH`, `UNWIND`, `WITH`, ...).
    Walk,
    /// `e()` with these labels (`None`: any edge) in place of the scan and the hop, then the
    /// hop's pushed `has()` conditions on the edge (issue #37), from the instruction at this
    /// position (the hop).
    Edges(Option<Vec<String>>, usize),
}

/// The lowered query, ready to be emitted onto a source. The tables beside the instructions
/// are shared (`Arc`): an instantiated template (perf wave 3 E3) copies only its instructions.
struct Lowered<S: GraphStorage> {
    query: Arc<str>,
    instrs: Vec<Instr<S>>,
    /// The path label of each binding.
    labels: Arc<[CompactString]>,
    /// Whether each binding gets `as()`.
    labelled: Arc<[bool]>,
    /// The materializing `WITH` column each binding stands for (`None`: a pattern binding).
    columns: Arc<[Option<ColumnRef>]>,
    /// The row label of each segment (`#w<k>`; used only for a materializing `WITH`), then
    /// the one of the `RETURN` row (`#r`, read only by an aggregating `RETURN`'s `ORDER BY`).
    row_labels: Arc<[CompactString]>,
    /// Whether the row of each segment (then the `RETURN` row) gets its row label.
    rows_labelled: Arc<[bool]>,
    /// Per result pipeline (each segment, then `RETURN`): the binding each column holds, when
    /// the column is a bare variable (see [`Site::ordered`]); empty for the other segments.
    ordered: Arc<[Vec<Option<BindingId>>]>,
    /// Per segment: a `FOR` without an ordinal, whose row is the item itself (its item reads
    /// `Binding::Current` on the row, `Binding::Label` of the row label after it).
    items: Arc<[bool]>,
    /// Per binding: the `OPTIONAL MATCH` part and the anchor of a group variable (`None`: not a
    /// group variable).
    groups: Arc<[Option<GroupRead>]>,
    /// The part label of each `OPTIONAL MATCH` segment that needs one (`#o<k>`, see
    /// [`Instr::PartLabel`]); empty for the others.
    part_labels: Arc<[CompactString]>,
    /// Per binding: the inner label of a group variable a path variable reads (`#gv<id>`, set
    /// on the vertex each iteration reaches); empty for the others.
    inner_labels: Arc<[CompactString]>,
    /// Per binding: how a path variable is assembled (`None`: not a path variable).
    paths: Arc<[Option<PathRead>]>,
    /// Per binding: the path variable of a `MERGE` as its create child assembles it, from the
    /// labels of the pattern's elements in path order (stage 3e, [`Site::creating`]); `None`
    /// for the others. Outside the create child it is a record column like the others.
    created_paths: Arc<[Option<Vec<PathPart>>]>,
    /// The query writes (stage 3a): no merge point of the lowering (design W15; the executor
    /// never merges a mutating plan, so its `lazy_barrier()` would be a no-op in the profile).
    /// The optimizer's general `lazy_barrier` rule may still place its pass-through
    /// `lazy_barrier()` between adjacent vertex steps, as in a Gremlin write.
    writes: bool,
    /// The names of the `RETURN` columns of the query's last block, in order (empty for a query
    /// that ends in a write or `FINISH`).
    result_columns: Arc<[CompactString]>,
}

/// How a path variable is read (`Binding::Path`, plan mechanism 6).
#[derive(Debug, Clone)]
struct PathRead {
    /// The segment that binds it.
    segment: usize,
    /// The parts in text order: the labels of the pattern's nodes and edges, a quantified
    /// edge as its edges' label and its inner vertices' label.
    parts: Vec<PathPart>,
    /// The label the path holds whenever its `OPTIONAL MATCH` part matched (as for a group
    /// variable); `None` outside an `OPTIONAL MATCH`.
    anchor: Option<CompactString>,
}

/// What [`Lowering::groups`] finds: how each group variable is read, the part label of each
/// `OPTIONAL MATCH` segment that needs one, the anchor of each segment, and per binding
/// whether it was walked against the text direction (a quantified edge's edge, every variable
/// of a parenthesized path pattern's body).
struct GroupTables {
    groups: Vec<Option<GroupRead>>,
    part_labels: Vec<CompactString>,
    anchors: Vec<Option<CompactString>>,
    reversed: Vec<bool>,
}

/// How a group variable is read outside its element pattern (`Binding::Group`).
#[derive(Debug, Clone)]
struct GroupRead {
    /// The segment that binds it.
    segment: usize,
    /// The label the path holds whenever its `OPTIONAL MATCH` part matched (the part's witness
    /// node or its part label); `None` outside an `OPTIONAL MATCH`.
    anchor: Option<CompactString>,
    /// Walked from the node written after the edge ([`Expand::reversed`]): the list is the
    /// reverse of path order.
    reversed: bool,
}

impl<S: GraphStorage> Lowered<S> {
    /// Where variable `slot` reads from at `site` (see [`Site`]).
    fn binding(&self, slot: usize, site: Site) -> Binding {
        if let Some(segment) = site.creating
            && let Some(Some(column)) = self.columns.get(slot)
            && column.segment == segment
        {
            // A record column of the `MERGE` whose create child this is: the element it
            // creates (or the path over the pattern's elements).
            if let Some(Some(parts)) = self.created_paths.get(slot) {
                return Binding::Path(Arc::from(parts.as_slice()));
            }
            if site.current == Some(BindingId(slot)) {
                return Binding::Current;
            }
            return Binding::Label(self.labels.get(slot).cloned().unwrap_or_default());
        }
        if let Some(column) = ordered_column(&self.ordered, site, slot) {
            return match site.ordered {
                Some(result) if site.row != Some(result) => Binding::RowColumn {
                    label: self.row_label(result),
                    column,
                },
                _ => Binding::Column(column),
            };
        }
        if let Some(Some(path)) = self.paths.get(slot) {
            // Inside its own part the part matched so far: no anchor to check.
            let anchor = path
                .anchor
                .as_ref()
                .filter(|_| site.part != Some(path.segment));
            let parts = anchor
                .map(|label| PathPart::Anchor(label.clone()))
                .into_iter()
                .chain(path.parts.iter().cloned())
                .collect();
            return Binding::Path(parts);
        }
        if site.current == Some(BindingId(slot)) {
            return Binding::Current;
        }
        // Inside the body of a parenthesized path pattern a body variable is this iteration's
        // element (a body condition reads only the body's variables).
        if site.body && matches!(self.groups.get(slot), Some(Some(_))) {
            return Binding::Label(self.labels.get(slot).cloned().unwrap_or_default());
        }
        if let Some(Some(group)) = self.groups.get(slot) {
            return Binding::Group {
                label: self.labels.get(slot).cloned().unwrap_or_default(),
                // Inside its own part the part matched so far: no anchor to check.
                anchor: if site.part == Some(group.segment) {
                    None
                } else {
                    group.anchor.clone()
                },
                reversed: group.reversed,
            };
        }
        match self.columns.get(slot).copied().flatten() {
            Some(column) if self.items.get(column.segment).copied().unwrap_or(false) => {
                if site.row == Some(column.segment) {
                    Binding::Current
                } else {
                    Binding::Label(self.row_label(column.segment))
                }
            }
            Some(column) if site.row == Some(column.segment) => Binding::Column(column.column),
            Some(column) => Binding::RowColumn {
                label: self.row_label(column.segment),
                column: column.column,
            },
            None => Binding::Label(self.labels.get(slot).cloned().unwrap_or_default()),
        }
    }

    /// Where each variable slot reads from at `site`.
    fn bindings(&self, site: Site) -> Arc<[Binding]> {
        (0..self.labels.len())
            .map(|slot| self.binding(slot, site))
            .collect()
    }

    /// The slots of `ORDER BY` at `site` on a new row map of `columns` columns: every binding
    /// read away from its row (a binding a column of an aggregating projection holds from that
    /// column, [`Site::ordered`]), then the row's columns.
    fn order_bindings(&self, columns: usize, site: Site) -> Arc<[Binding]> {
        (0..self.labels.len())
            .map(|slot| self.binding(slot, site))
            .chain((0..columns).map(Binding::Column))
            .collect()
    }

    /// The slots of a [`Instr::RowCheck`] at `site`: every binding read away from its row,
    /// then the current element.
    fn check_bindings(&self, site: Site) -> Arc<[Binding]> {
        (0..self.labels.len())
            .map(|slot| self.binding(slot, Site::away(site)))
            .chain(std::iter::once(Binding::Current))
            .collect()
    }

    /// The row label of segment `segment`.
    fn row_label(&self, segment: usize) -> CompactString {
        self.row_labels.get(segment).cloned().unwrap_or_default()
    }

    fn emit<'g>(mut self, source: GraphTraversalSource<'g, S>) -> GraphTraversalSource<'g, S>
    where
        S: 'g,
    {
        let mut instrs = std::mem::take(&mut self.instrs);
        let Some((edge, at)) = self.whole_count(&instrs) else {
            return self.emit_into(source, instrs);
        };
        // A whole-pattern count (issue #20): `count()` and its row in place of the
        // aggregation, after the walk, or after `e()` for one edge.
        let mut rest = instrs.split_off(at);
        let (columns, returning) = match rest.first_mut() {
            Some(Instr::Aggregate {
                counting,
                returning,
                ..
            }) => (counting.take().unwrap_or_default(), *returning),
            _ => return self.emit_into(source, instrs.into_iter().chain(rest).collect()),
        };
        rest[0] = Instr::CountRow { columns, returning };
        rest.insert(0, Instr::Count);
        let source = match edge {
            CountScan::Edges(labels, hop_at) => {
                let source = source.e(ArgStrings::None);
                let source = match labels {
                    Some(labels) => source.has_label(labels),
                    None => source,
                };
                // The edge's own conditions, on the edge as in the hop.
                let conditions: Vec<Instr<S>> = match instrs.into_iter().nth(hop_at) {
                    Some(Instr::Hop(hop)) => hop
                        .steps
                        .into_iter()
                        .filter(|instr| matches!(instr, Instr::Has(..)))
                        .collect(),
                    _ => Vec::new(),
                };
                self.emit_into(source, conditions)
            }
            CountScan::Walk => self.emit_into(source, instrs),
        };
        self.emit_into(source, rest)
    }

    /// A whole-pattern count at the top of a read query (issue #20): the position of the
    /// first aggregation of the query when it only counts rows ([`Instr::Aggregate`] with
    /// `counting`). Every step before it passes one traverser per row (bulk counted), so the
    /// lazy `count()` gives the aggregation's number without building a row per match:
    /// - a scan of an unconstrained node, one directed hop with nothing on the edge but pushed
    ///   `has()` conditions and an unconstrained node reached (`MATCH ()-[r:T]->() RETURN
    ///   count(r)`, `MATCH ()-[r:T]->() WHERE r.w > 90 RETURN count(r)`): every edge of the
    ///   labels is counted exactly once (a self-loop too), so
    ///   `e().has_label(T).has("w", P.gt(90)).count()` gives the same number:
    ///   [`CountScan::Edges`] with the hop's labels (issue #37: the conditions on `e()`, so the
    ///   paged scan holds a page of edges, never a vertex's whole fan-out);
    /// - any other walk ([`CountScan::Walk`]): `count()` after it, answered from the
    ///   statistics or an index after a node scan and its filters (`count_pushdown`), counted
    ///   lazily after hops (G1 option E).
    ///
    /// Not a writing query (its plans stay as written, W15).
    fn whole_count(&self, instrs: &[Instr<S>]) -> Option<(CountScan, usize)> {
        if self.writes {
            return None;
        }
        let at = instrs
            .iter()
            .position(|instr| matches!(instr, Instr::Aggregate { .. }))?;
        let counting = |at: usize| {
            matches!(
                instrs.get(at),
                Some(Instr::Aggregate {
                    counting: Some(_),
                    ..
                })
            )
        };
        let unlabelled =
            |instr: &Instr<S>| matches!(instr, Instr::Label(id) if !self.is_labelled(*id));
        if !counting(at) {
            return None;
        }
        // The edge form: a scan, nothing but unset labels around one plain hop.
        if matches!(instrs.first(), Some(Instr::Scan)) {
            let mut hop_at = 1;
            while instrs.get(hop_at).is_some_and(unlabelled) {
                hop_at += 1;
            }
            if let Some(Instr::Hop(hop)) = instrs.get(hop_at) {
                // The edge may carry pushed `has()` conditions (`WHERE r.w > 90`, `{w: 5}`):
                // they read the edge only, so `e()` checks them on the same edges (issue #37).
                let plain = hop.quantifier.is_none()
                    && hop.inner.is_none()
                    && matches!(hop.direction, EdgeDirection::Right | EdgeDirection::Left)
                    && hop
                        .steps
                        .iter()
                        .all(|instr| unlabelled(instr) || matches!(instr, Instr::Has(..)))
                    && instrs[hop_at + 1..at].iter().all(unlabelled);
                if plain {
                    return Some((CountScan::Edges(hop.labels.clone(), hop_at), at));
                }
            }
        }
        Some((CountScan::Walk, at))
    }

    /// Emits `instrs` onto `g` (the source, or the child of an `optional()`).
    fn emit_into<'g, T: Sink<'g, S>>(&self, mut g: T, instrs: Vec<Instr<S>>) -> T
    where
        S: 'g,
    {
        for instr in instrs {
            g = match instr {
                Instr::Scan => g.v(ArgStrings::None),
                Instr::Lookup { lookup, site } => {
                    g.gql_lookup(Arc::clone(&self.query), lookup, self.bindings(site))
                }
                Instr::Unit => g.inject(vec![ElementProperty::from(0_i64)]),
                Instr::HasLabel(labels) => g.has_label(labels),
                Instr::HasId(id, _) => g.has_id(id),
                Instr::HasIds(ids) => g.has_ids(ids),
                Instr::Has(key, predicate, _) => g.has_p(key, predicate),
                Instr::Filter {
                    condition,
                    site,
                    subqueries,
                } => g.gql_filter(
                    Arc::clone(&self.query),
                    condition,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::RowCheck(condition, site) => g.gql_filter(
                    Arc::clone(&self.query),
                    condition,
                    self.check_bindings(site),
                    Vec::new(),
                ),
                Instr::Label(id) => {
                    if self.labelled.get(id.0).copied().unwrap_or(false)
                        && let Some(label) = self.labels.get(id.0)
                    {
                        g.as_(label.clone())
                    } else {
                        g
                    }
                }
                Instr::RowLabel(segment) => {
                    if self.rows_labelled.get(segment).copied().unwrap_or(false) {
                        g.as_(self.row_label(segment))
                    } else {
                        g
                    }
                }
                Instr::Project {
                    columns,
                    site,
                    subqueries,
                    returning: false,
                } => g.gql_project(
                    Arc::clone(&self.query),
                    columns,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::Project {
                    columns,
                    site,
                    subqueries,
                    returning: true,
                } => g.gql_project_returning(
                    Arc::clone(&self.query),
                    columns,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::For {
                    list,
                    site,
                    variable,
                    ordinal,
                    subqueries,
                } => g.gql_for(
                    Arc::clone(&self.query),
                    variable,
                    list,
                    self.bindings(site),
                    ordinal,
                    self.children(subqueries),
                ),
                Instr::Aggregate {
                    columns,
                    calls,
                    site,
                    subqueries,
                    returning: false,
                    counting: _,
                } => g.gql_aggregate(
                    Arc::clone(&self.query),
                    columns,
                    calls,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::Aggregate {
                    columns,
                    calls,
                    site,
                    subqueries,
                    returning: true,
                    counting: _,
                } => g.gql_aggregate_returning(
                    Arc::clone(&self.query),
                    columns,
                    calls,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::Distinct => g.gql_distinct(),
                Instr::Order {
                    keys,
                    columns,
                    site,
                    subqueries,
                } => g.gql_order(
                    Arc::clone(&self.query),
                    keys,
                    self.order_bindings(columns, site),
                    self.children(subqueries),
                ),
                Instr::Skip(n) => g.skip(n),
                Instr::Limit(n) => g.limit(n),
                Instr::Hop(hop) => match hop.quantifier {
                    Some(quantifier) => self.quantified(g, hop, quantifier),
                    None => self.hop(g, hop),
                },
                Instr::Chain {
                    hops,
                    closed,
                    original,
                } => match gql_chain_step(hops, closed) {
                    Some(step) => g.push_step(step),
                    None => self.emit_into(g, original),
                },
                Instr::Repeat { body, quantifier } => {
                    let body = self.emit_into(AnonymousTraversal::<'g, S>::new(), body);
                    self.looped(g, body, quantifier)
                }
                Instr::Select(id) => g.select(self.label(id)),
                Instr::Bind {
                    id,
                    site,
                    name,
                    kind,
                    check,
                } => g.gql_bind(name, self.binding(id.0, site), kind, check),
                Instr::Same(id) => g.where_p(P::Eq(PValue::String(self.label(id)))),
                Instr::Differs(id) => g.where_p(P::Neq(PValue::String(self.label(id)))),
                Instr::Trail(ids) => g.gql_trail(ids.iter().map(|&id| self.label(id)).collect()),
                Instr::PartLabel(segment) => match self.part_labels.get(segment) {
                    Some(label) if !label.is_empty() => g.as_(label.clone()),
                    _ => g,
                },
                Instr::Merge { .. } if self.writes => g,
                Instr::Merge { direction, labels } => {
                    let walk = AnonymousTraversal::<'g, S>::new();
                    let mut walk = match direction {
                        EdgeDirection::Right => walk.out(adjacency(&labels)),
                        EdgeDirection::Left => walk.in_(adjacency(&labels)),
                        EdgeDirection::Any => walk.both(adjacency(&labels)),
                    };
                    match walk.steps.pop() {
                        Some(GraphStep::FlatMap(_, next)) => g.push_step(lazy_barrier_step(next)),
                        _ => g,
                    }
                }
                Instr::Optional(steps) => {
                    let part = self.emit_into(AnonymousTraversal::new(), steps);
                    g.optional(part)
                }
                Instr::Union(operands) => g.union(self.children(operands)),
                Instr::Call(body) => {
                    let child = self.emit_into(AnonymousTraversal::new(), body);
                    g.flat_map(child)
                }
                Instr::CallQuery(call) => {
                    let CallQuery {
                        name,
                        path,
                        mut callee,
                        outputs,
                        unit,
                    } = *call;
                    let body = std::mem::take(&mut callee.instrs);
                    let child = callee.emit_into(AnonymousTraversal::<'g, S>::new(), body);
                    g.gql_call_query(GqlCallQuery::new(name, path, child, outputs, unit))
                }
                Instr::Exists { negated, body } => {
                    let child = self.emit_into(AnonymousTraversal::new(), body);
                    if negated {
                        g.not(child)
                    } else {
                        g.filter_t(child)
                    }
                }
                Instr::Value {
                    expr,
                    site,
                    subqueries,
                } => g.gql_value(
                    Arc::clone(&self.query),
                    expr,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::Count => g.count(),
                Instr::CountRow {
                    columns,
                    returning: false,
                } => g.gql_project(
                    Arc::clone(&self.query),
                    columns,
                    self.check_bindings(Site::default()),
                    Vec::new(),
                ),
                Instr::CountRow {
                    columns,
                    returning: true,
                } => g.gql_project_returning(
                    Arc::clone(&self.query),
                    columns,
                    self.check_bindings(Site::default()),
                    Vec::new(),
                ),
                Instr::Collect(expr) => g.gql_value(
                    Arc::clone(&self.query),
                    expr,
                    Arc::from([Binding::Column(0)]),
                    Vec::new(),
                ),
                Instr::InsertNode {
                    labels,
                    properties,
                    site,
                    subqueries,
                } => g.gql_insert_node(
                    Arc::clone(&self.query),
                    labels,
                    properties,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::InsertEdge {
                    label,
                    from,
                    to,
                    properties,
                    site,
                    subqueries,
                } => g.gql_insert_edge(
                    Arc::clone(&self.query),
                    label,
                    self.endpoint(from, site),
                    self.endpoint(to, site),
                    properties,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::Set {
                    mut items,
                    targets,
                    site,
                    subqueries,
                } => {
                    self.set_targets(&mut items, &targets, site);
                    g.gql_set(
                        Arc::clone(&self.query),
                        items,
                        self.bindings(site),
                        self.children(subqueries),
                    )
                }
                Instr::Remove {
                    mut items,
                    targets,
                    site,
                } => {
                    for (item, id) in items.iter_mut().zip(&targets) {
                        let binding = self.binding(id.0, site);
                        match item {
                            GqlRemoveItem::Property { target, .. }
                            | GqlRemoveItem::Labels { target, .. } => target.binding = binding,
                        }
                    }
                    g.gql_remove(Arc::clone(&self.query), items)
                }
                Instr::Delete {
                    keyword,
                    detach,
                    targets,
                    site,
                    subqueries,
                } => g.gql_delete(
                    Arc::clone(&self.query),
                    keyword,
                    detach,
                    targets,
                    self.bindings(site),
                    self.children(subqueries),
                ),
                Instr::Upsert(upsert) => self.upsert(g, *upsert),
                Instr::Discard => g.discard(),
            };
        }
        g
    }

    /// Emits a `MERGE` ([`Upsert`]) through the `gql:merge` builder.
    fn upsert<'g, T: Sink<'g, S>>(&self, g: T, upsert: Upsert<S>) -> T
    where
        S: 'g,
    {
        let Upsert {
            matcher,
            creator,
            checks,
            site,
            mut on_create,
            on_create_targets,
            mut on_match,
            on_match_targets,
            record,
            subqueries,
            pattern,
            create_labels,
        } = upsert;
        self.set_targets(&mut on_create, &on_create_targets, record);
        self.set_targets(&mut on_match, &on_match_targets, record);
        let matcher = self.emit_into(AnonymousTraversal::new(), matcher);
        let creator = self.emit_into(AnonymousTraversal::new(), creator);
        g.gql_merge(GqlMerge {
            query: Arc::clone(&self.query),
            pattern,
            matcher,
            creator,
            checks,
            check_bindings: self.bindings(site),
            on_create,
            on_match,
            item_bindings: self.bindings(record),
            item_children: self.children(subqueries),
            creates: create_labels,
        })
    }

    /// Sets the row binding of every item's target (`targets`, item order) read at `site`.
    fn set_targets(&self, items: &mut [GqlSetItem<S>], targets: &[BindingId], site: Site) {
        for (item, id) in items.iter_mut().zip(targets) {
            let binding = self.binding(id.0, site);
            match item {
                GqlSetItem::Property { target, .. }
                | GqlSetItem::Replace { target, .. }
                | GqlSetItem::Merge { target, .. }
                | GqlSetItem::Labels { target, .. } => target.binding = binding,
            }
        }
    }

    /// The child traversals of hosted subquery bodies (see [`Bodies`]).
    fn children<'g>(&self, bodies: Bodies<S>) -> Vec<AnonymousTraversal<'g, S>>
    where
        S: 'g,
    {
        bodies
            .into_iter()
            .map(|body| self.emit_into(AnonymousTraversal::new(), body))
            .collect()
    }

    /// The endpoint of an inserted edge read at `site` (the node inserted just before is the
    /// current object there).
    fn endpoint(&self, end: InsertEnd, site: Site) -> GqlEndpoint {
        GqlEndpoint {
            name: end
                .name
                .unwrap_or_else(|| CompactString::from(format!("({})", self.label(end.id)))),
            binding: self.binding(end.id.0, site),
            span: end.span,
        }
    }

    /// The path label of binding `id`.
    fn label(&self, id: BindingId) -> CompactString {
        self.labels.get(id.0).cloned().unwrap_or_default()
    }

    /// Whether binding `id` gets `as()`.
    fn is_labelled(&self, id: BindingId) -> bool {
        self.labelled.get(id.0).copied().unwrap_or(false)
    }

    /// Emits a hop (see [`Hop`]).
    fn hop<'g, T: Sink<'g, S>>(&self, g: T, hop: Hop<S>) -> T
    where
        S: 'g,
    {
        let labels = || adjacency(&hop.labels);
        let on_edge = hop
            .steps
            .iter()
            .any(|instr| !matches!(instr, Instr::Label(id) if !self.is_labelled(*id)));
        if !on_edge {
            return match hop.direction {
                EdgeDirection::Right => g.out(labels()),
                EdgeDirection::Left => g.in_(labels()),
                EdgeDirection::Any => g.union(vec![
                    AnonymousTraversal::new().out(labels()),
                    AnonymousTraversal::new()
                        .in_e(labels())
                        .gql_not_self_loop()
                        .out_v(),
                ]),
            };
        }
        let mut edge = AnonymousTraversal::<'g, S>::new();
        for instr in hop.steps {
            edge = self.edge_step(edge, instr);
        }
        let append = |mut t: AnonymousTraversal<'g, S>, steps: &[GraphStep<'g, S>]| {
            for step in steps {
                t = t.push_step(step.clone());
            }
            t
        };
        match hop.direction {
            EdgeDirection::Right => {
                let mut g = g.out_e(labels());
                for step in edge.steps {
                    g = g.push_step(step);
                }
                g.in_v()
            }
            EdgeDirection::Left => {
                let mut g = g.in_e(labels());
                for step in edge.steps {
                    g = g.push_step(step);
                }
                g.out_v()
            }
            EdgeDirection::Any => {
                let outgoing =
                    append(AnonymousTraversal::new().out_e(labels()), &edge.steps).in_v();
                let incoming = append(
                    AnonymousTraversal::new().in_e(labels()).gql_not_self_loop(),
                    &edge.steps,
                )
                .out_v();
                g.union(vec![outgoing, incoming])
            }
        }
    }

    /// Emits a quantified edge (plan mechanism 5): the single hop is the body of a `repeat()`
    /// whose modulators give the bounds. `{m,n}`: `repeat(B).emit(__.loops().is(P.gte(m)))
    /// .times(n)` (`emit()` for `m = 1`); `{n}`: `repeat(B).times(n)`; `{0,n}`:
    /// `emit().repeat(B).times(n)` (the zero-length match first); no upper bound: no `times()`,
    /// the loop ends when trail leaves no unused edge, or fails with `repeat.max_loops` (D14:
    /// an error, never a cut result). An upper bound beyond `u32::MAX` is no bound (the loop
    /// counter is a `u32`); `{0}` emits no step at all (see [`Lowering::ops`]).
    fn quantified<'g, T: Sink<'g, S>>(&self, g: T, hop: Hop<S>, quantifier: Quantifier) -> T
    where
        S: 'g,
    {
        if hop.search.is_some() {
            return self.searched(g, hop, quantifier);
        }
        let inner = hop
            .inner
            .and_then(|id| self.inner_labels.get(id.0))
            .filter(|label| !label.is_empty())
            .cloned();
        let body = self.hop(AnonymousTraversal::<'g, S>::new(), hop);
        let body = match inner {
            Some(label) => body.as_(label),
            None => body,
        };
        self.looped(g, body, quantifier)
    }

    /// Emits a quantified edge with a path search (issue #41) as one `gql:shortest`: the edge's
    /// direction and labels, its own conditions as an edge traversal (`__.out_e("T").has(..)`,
    /// the native expansion when it has none), the bounds, the far node when bound before, and
    /// the labels the `repeat()` would have set (the edge's, the inner vertices').
    fn searched<'g, T: Sink<'g, S>>(&self, g: T, hop: Hop<S>, quantifier: Quantifier) -> T
    where
        S: 'g,
    {
        let Some(HopSearch { search, target }) = hop.search else {
            return g;
        };
        let edge_label = hop
            .inner
            .filter(|&id| self.is_labelled(id))
            .map(|id| self.label(id));
        let vertex_label = hop
            .inner
            .and_then(|id| self.inner_labels.get(id.0))
            .filter(|label| !label.is_empty())
            .cloned();
        let labels = hop.labels.clone();
        let conditions: Vec<Instr<S>> = hop
            .steps
            .into_iter()
            .filter(|instr| !matches!(instr, Instr::Trail(_) | Instr::Label(_)))
            .collect();
        let edges = (!conditions.is_empty()).then(|| {
            let mut edge = AnonymousTraversal::<'g, S>::new();
            for instr in conditions {
                edge = self.edge_step(edge, instr);
            }
            let adjacency = || adjacency(&labels);
            let append = |mut t: AnonymousTraversal<'g, S>| {
                for step in &edge.steps {
                    t = t.push_step(step.clone());
                }
                t
            };
            match hop.direction {
                EdgeDirection::Right => append(AnonymousTraversal::new().out_e(adjacency())),
                EdgeDirection::Left => append(AnonymousTraversal::new().in_e(adjacency())),
                EdgeDirection::Any => AnonymousTraversal::new().union(vec![
                    append(AnonymousTraversal::new().out_e(adjacency())),
                    append(
                        AnonymousTraversal::new()
                            .in_e(adjacency())
                            .gql_not_self_loop(),
                    ),
                ]),
            }
        });
        let selector = match search.selector {
            PathSelector::Paths(k) => GqlSearchSelector::Paths(k),
            PathSelector::Groups(k) => GqlSearchSelector::Groups(k),
        };
        let max = quantifier.max.filter(|&n| u32::try_from(n).is_ok());
        let step = gql_shortest_step(GqlShortest {
            text: CompactString::new(
                self.query
                    .get(search.span.start..search.span.end)
                    .unwrap_or(""),
            ),
            selector,
            direction: match hop.direction {
                EdgeDirection::Right => crate::Direction::Out,
                EdgeDirection::Left => crate::Direction::In,
                EdgeDirection::Any => crate::Direction::Both,
            },
            labels,
            edges,
            min: quantifier.min,
            max,
            cycles: search.form == SearchForm::Iso,
            target: target.map(|(id, site)| self.binding(id.0, Site::away(site))),
            edge_label,
            vertex_label,
        });
        g.push_step(step)
    }

    /// Emits `repeat(body)` with the modulators of `quantifier` (see [`Self::quantified`]): the
    /// loop of a quantified edge, and of a quantified parenthesized path pattern (stage 2e).
    fn looped<'g, T: Sink<'g, S>>(
        &self,
        g: T,
        body: AnonymousTraversal<'g, S>,
        quantifier: Quantifier,
    ) -> T
    where
        S: 'g,
    {
        let max = quantifier.max.and_then(|n| u32::try_from(n).ok());
        let at_least = || {
            let min = i64::try_from(quantifier.min).unwrap_or(i64::MAX);
            AnonymousTraversal::<'g, S>::new()
                .loops()
                .is(P::Gte(PValue::Number(Number::from_i64(min))))
        };
        let walk = AnonymousTraversal::<'g, S>::new();
        let walk = match (quantifier.min, max) {
            (0, Some(0)) => return g,
            (0, Some(n)) => walk.emit().repeat(body).times(n),
            (0, None) => walk.emit().repeat(body),
            (m, Some(n)) if u64::from(n) == m => walk.repeat(body).times(n),
            (1, Some(n)) => walk.repeat(body).emit().times(n),
            (1, None) => walk.repeat(body).emit(),
            (_, Some(n)) => walk.repeat(body).emit_with(at_least()).times(n),
            (_, None) => walk.repeat(body).emit_with(at_least()),
        };
        let mut g = g;
        for step in walk.steps {
            g = g.push_step(step);
        }
        g
    }

    /// Emits one step on the edge traverser of a hop.
    fn edge_step<'g>(
        &self,
        t: AnonymousTraversal<'g, S>,
        instr: Instr<S>,
    ) -> AnonymousTraversal<'g, S>
    where
        S: 'g,
    {
        match instr {
            Instr::HasLabel(labels) => t.has_label(labels),
            Instr::HasId(id, _) => t.has_id(id),
            Instr::HasIds(ids) => t.has_ids(ids),
            Instr::Has(key, predicate, _) => t.gql_has(key, predicate),
            Instr::Filter {
                condition,
                site,
                subqueries,
            } => t.gql_filter_hosted(
                Arc::clone(&self.query),
                condition,
                self.bindings(site),
                self.children(subqueries),
            ),
            Instr::RowCheck(condition, site) => t.gql_filter(
                Arc::clone(&self.query),
                condition,
                self.check_bindings(site),
            ),
            Instr::Label(id) if self.is_labelled(id) => t.as_(self.label(id)),
            Instr::Same(id) => t.where_p(P::Eq(PValue::String(self.label(id)))),
            Instr::Differs(id) => t.where_p(P::Neq(PValue::String(self.label(id)))),
            Instr::Trail(ids) => t.gql_trail(ids.iter().map(|&id| self.label(id)).collect()),
            Instr::Exists { negated, body } => {
                let child = self.emit_into(AnonymousTraversal::new(), body);
                if negated {
                    t.not(child)
                } else {
                    t.filter_t(child)
                }
            }
            Instr::Label(_)
            | Instr::PartLabel(_)
            | Instr::Scan
            | Instr::Lookup { .. }
            | Instr::Unit
            | Instr::RowLabel(_)
            | Instr::Project { .. }
            | Instr::For { .. }
            | Instr::Aggregate { .. }
            | Instr::Distinct
            | Instr::Order { .. }
            | Instr::Skip(_)
            | Instr::Limit(_)
            | Instr::Hop(_)
            | Instr::Chain { .. }
            | Instr::Repeat { .. }
            | Instr::Select(_)
            | Instr::Bind { .. }
            | Instr::Merge { .. }
            | Instr::Value { .. }
            | Instr::Count
            | Instr::CountRow { .. }
            | Instr::Collect(_)
            | Instr::Optional(_)
            | Instr::Union(_)
            | Instr::Call(_)
            | Instr::CallQuery(_)
            | Instr::InsertNode { .. }
            | Instr::InsertEdge { .. }
            | Instr::Set { .. }
            | Instr::Remove { .. }
            | Instr::Delete { .. }
            | Instr::Upsert(_)
            | Instr::Discard => t,
        }
    }
}

/// The traversal the lowering emits onto: the source (`g`), or a child traversal (`__`: the
/// part inside `optional()`). The same builders on both, so one emission serves both.
trait Sink<'g, S: GraphStorage + 'g>: Sized {
    fn v(self, ids: ArgStrings) -> Self;
    fn inject(self, values: Vec<ElementProperty>) -> Self;
    fn has_label(self, labels: Vec<String>) -> Self;
    fn has_id(self, id: String) -> Self;
    fn has_ids(self, ids: Vec<String>) -> Self;
    fn has_p(self, key: String, predicate: P<PValue>) -> Self;
    fn gql_filter(
        self,
        query: Arc<str>,
        condition: RowExpr<S>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    fn as_(self, label: CompactString) -> Self;
    fn gql_project(
        self,
        query: Arc<str>,
        columns: Vec<GqlColumn<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    fn gql_aggregate(
        self,
        query: Arc<str>,
        columns: Vec<GqlAggregateColumn<S>>,
        calls: Vec<AggregateCall<GqlElement<S>>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    #[allow(clippy::too_many_arguments)]
    fn gql_for(
        self,
        query: Arc<str>,
        variable: CompactString,
        list: RowExpr<S>,
        bindings: Arc<[Binding]>,
        ordinal: Option<GqlOrdinal>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    fn gql_lookup(self, query: Arc<str>, lookup: GqlLookup<S>, bindings: Arc<[Binding]>) -> Self;
    fn gql_value(
        self,
        query: Arc<str>,
        expr: RowExpr<S>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    fn gql_distinct(self) -> Self;
    fn discard(self) -> Self;
    fn gql_insert_node(
        self,
        query: Arc<str>,
        labels: Vec<CompactString>,
        properties: Vec<GqlInsertProperty<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    #[allow(clippy::too_many_arguments)]
    fn gql_insert_edge(
        self,
        query: Arc<str>,
        label: CompactString,
        from: GqlEndpoint,
        to: GqlEndpoint,
        properties: Vec<GqlInsertProperty<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    /// `gql:set(items)`: one `SET` clause (stage 3c); the values read the slots `bindings`
    /// and host the subqueries `children`.
    fn gql_set(
        self,
        query: Arc<str>,
        items: Vec<GqlSetItem<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    /// `gql:remove(items)`: one `REMOVE` clause (stage 3c).
    fn gql_remove(self, query: Arc<str>, items: Vec<GqlRemoveItem>) -> Self;
    /// `gql:delete(targets)`: one `DELETE` clause (stage 3d); `keyword` the clause keyword(s)
    /// as written (`DELETE`, `DETACH DELETE`, `NODETACH DELETE`), `detach` for `DETACH`; the
    /// targets read the slots `bindings` and host the subqueries `children`.
    #[allow(clippy::too_many_arguments)]
    fn gql_delete(
        self,
        query: Arc<str>,
        keyword: Span,
        detach: bool,
        targets: Vec<GqlDeleteTarget<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    /// `gql:project(columns)` as the `RETURN` that ends the query: a column holding an element
    /// a `DELETE` removed earlier is the W28 error (stage 3d).
    fn gql_project_returning(
        self,
        query: Arc<str>,
        columns: Vec<GqlColumn<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    /// `gql:aggregate(..)` as the `RETURN` that ends the query (W28, stage 3d).
    fn gql_aggregate_returning(
        self,
        query: Arc<str>,
        columns: Vec<GqlAggregateColumn<S>>,
        calls: Vec<AggregateCall<GqlElement<S>>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    fn gql_order(
        self,
        query: Arc<str>,
        keys: Vec<GqlSortKey<S>>,
        bindings: Arc<[Binding]>,
        children: Vec<AnonymousTraversal<'g, S>>,
    ) -> Self;
    fn skip(self, n: usize) -> Self;
    fn limit(self, n: usize) -> Self;
    fn select(self, label: CompactString) -> Self;
    fn gql_bind(
        self,
        name: CompactString,
        binding: Binding,
        kind: ElementKind,
        check: Option<Arc<GqlBindCheck>>,
    ) -> Self;
    fn where_p(self, predicate: P<PValue>) -> Self;
    fn gql_trail(self, labels: Vec<CompactString>) -> Self;
    fn out(self, labels: ArgStrings) -> Self;
    fn in_(self, labels: ArgStrings) -> Self;
    fn out_e(self, labels: ArgStrings) -> Self;
    fn in_e(self, labels: ArgStrings) -> Self;
    fn in_v(self) -> Self;
    fn out_v(self) -> Self;
    fn union(self, branches: Vec<AnonymousTraversal<'g, S>>) -> Self;
    fn optional(self, part: AnonymousTraversal<'g, S>) -> Self;
    fn flat_map(self, child: AnonymousTraversal<'g, S>) -> Self;
    fn filter_t(self, child: AnonymousTraversal<'g, S>) -> Self;
    fn not(self, child: AnonymousTraversal<'g, S>) -> Self;
    fn count(self) -> Self;
    fn push_step(self, step: GraphStep<'g, S>) -> Self;
    /// `gql:merge(..)`: one `MERGE` clause (stage 3e): its match and create children, the
    /// E1 checks and the `ON` items.
    fn gql_merge(self, merge: GqlMerge<'g, S>) -> Self;
    fn gql_call_query(self, call: GqlCallQuery<'g, S>) -> Self;
}

/// [`Sink`] for a traversal type with the builders of the same names (inherent methods take
/// precedence over the trait's, so each body calls the builder).
macro_rules! sink {
    ($traversal:ident) => {
        impl<'g, S: GraphStorage + 'g> Sink<'g, S> for $traversal<'g, S> {
            fn v(self, ids: ArgStrings) -> Self {
                self.v(ids)
            }
            fn inject(self, values: Vec<ElementProperty>) -> Self {
                self.inject(values)
            }
            fn has_label(self, labels: Vec<String>) -> Self {
                self.has_label(labels)
            }
            fn has_id(self, id: String) -> Self {
                self.has_id(id)
            }
            fn has_ids(self, ids: Vec<String>) -> Self {
                self.has_id(ids)
            }
            fn has_p(self, key: String, predicate: P<PValue>) -> Self {
                self.gql_has(key, predicate)
            }
            fn gql_filter(
                self,
                query: Arc<str>,
                condition: RowExpr<S>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_filter_hosted(query, condition, bindings, children)
            }
            fn as_(self, label: CompactString) -> Self {
                self.as_(label)
            }
            fn gql_project(
                self,
                query: Arc<str>,
                columns: Vec<GqlColumn<S>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_project_hosted(query, columns, bindings, children)
            }
            fn gql_aggregate(
                self,
                query: Arc<str>,
                columns: Vec<GqlAggregateColumn<S>>,
                calls: Vec<AggregateCall<GqlElement<S>>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_aggregate_hosted(query, columns, calls, bindings, children)
            }
            fn gql_for(
                self,
                query: Arc<str>,
                variable: CompactString,
                list: RowExpr<S>,
                bindings: Arc<[Binding]>,
                ordinal: Option<GqlOrdinal>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_for_hosted(query, variable, list, bindings, ordinal, children)
            }
            fn gql_lookup(
                self,
                query: Arc<str>,
                lookup: GqlLookup<S>,
                bindings: Arc<[Binding]>,
            ) -> Self {
                self.gql_lookup(query, lookup, bindings)
            }
            fn gql_value(
                self,
                query: Arc<str>,
                expr: RowExpr<S>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_value_hosted(query, expr, bindings, children)
            }
            fn gql_distinct(self) -> Self {
                self.gql_distinct()
            }
            fn discard(self) -> Self {
                self.discard()
            }
            fn gql_insert_node(
                self,
                query: Arc<str>,
                labels: Vec<CompactString>,
                properties: Vec<GqlInsertProperty<S>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_insert_node(query, labels, properties, bindings, children)
            }
            fn gql_insert_edge(
                self,
                query: Arc<str>,
                label: CompactString,
                from: GqlEndpoint,
                to: GqlEndpoint,
                properties: Vec<GqlInsertProperty<S>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_insert_edge(query, label, from, to, properties, bindings, children)
            }
            fn gql_set(
                self,
                query: Arc<str>,
                items: Vec<GqlSetItem<S>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_set(query, items, bindings, children)
            }
            fn gql_remove(self, query: Arc<str>, items: Vec<GqlRemoveItem>) -> Self {
                self.gql_remove(query, items)
            }
            fn gql_delete(
                self,
                query: Arc<str>,
                keyword: Span,
                detach: bool,
                targets: Vec<GqlDeleteTarget<S>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_delete(query, keyword, detach, targets, bindings, children)
            }
            fn gql_project_returning(
                self,
                query: Arc<str>,
                columns: Vec<GqlColumn<S>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_project_returning(query, columns, bindings, children)
            }
            fn gql_aggregate_returning(
                self,
                query: Arc<str>,
                columns: Vec<GqlAggregateColumn<S>>,
                calls: Vec<AggregateCall<GqlElement<S>>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_aggregate_returning(query, columns, calls, bindings, children)
            }
            fn gql_order(
                self,
                query: Arc<str>,
                keys: Vec<GqlSortKey<S>>,
                bindings: Arc<[Binding]>,
                children: Vec<AnonymousTraversal<'g, S>>,
            ) -> Self {
                self.gql_order_hosted(query, keys, bindings, children)
            }
            fn skip(self, n: usize) -> Self {
                self.skip(n)
            }
            fn limit(self, n: usize) -> Self {
                self.limit(n)
            }
            fn select(self, label: CompactString) -> Self {
                self.select(label)
            }
            fn gql_bind(
                self,
                name: CompactString,
                binding: Binding,
                kind: ElementKind,
                check: Option<Arc<GqlBindCheck>>,
            ) -> Self {
                self.gql_bind_checked(name, binding, kind, check)
            }
            fn where_p(self, predicate: P<PValue>) -> Self {
                self.where_p(predicate)
            }
            fn gql_trail(self, labels: Vec<CompactString>) -> Self {
                self.gql_trail(labels)
            }
            fn out(self, labels: ArgStrings) -> Self {
                self.out(labels)
            }
            fn in_(self, labels: ArgStrings) -> Self {
                self.in_(labels)
            }
            fn out_e(self, labels: ArgStrings) -> Self {
                self.out_e(labels)
            }
            fn in_e(self, labels: ArgStrings) -> Self {
                self.in_e(labels)
            }
            fn in_v(self) -> Self {
                self.in_v()
            }
            fn out_v(self) -> Self {
                self.out_v()
            }
            fn union(self, branches: Vec<AnonymousTraversal<'g, S>>) -> Self {
                self.union(branches)
            }
            fn optional(self, part: AnonymousTraversal<'g, S>) -> Self {
                self.optional(part)
            }
            fn flat_map(self, child: AnonymousTraversal<'g, S>) -> Self {
                self.flat_map(child)
            }
            fn filter_t(self, child: AnonymousTraversal<'g, S>) -> Self {
                self.filter_t(child)
            }
            fn not(self, child: AnonymousTraversal<'g, S>) -> Self {
                self.not(child)
            }
            fn count(self) -> Self {
                self.count()
            }
            fn push_step(self, step: GraphStep<'g, S>) -> Self {
                self.push_step(step)
            }
            fn gql_merge(self, merge: GqlMerge<'g, S>) -> Self {
                self.gql_merge(merge)
            }
            fn gql_call_query(self, call: GqlCallQuery<'g, S>) -> Self {
                self.gql_call_query(call)
            }
        }
    };
}

sink!(GraphTraversalSource);
sink!(AnonymousTraversal);

/// The labels argument of an adjacency step.
fn adjacency(labels: &Option<Vec<String>>) -> ArgStrings {
    match labels {
        Some(labels) => ArgStrings::List(labels.clone()),
        None => ArgStrings::None,
    }
}

/// Parses, binds, plans and lowers `query`; every error is the [`TraverserError::Gql`] the
/// marker raises.
fn prepare<S: GraphStorage>(
    query: &str,
    params: &[(CompactString, ElementProperty)],
    resolver: &Resolver<'_>,
) -> Result<Lowered<S>, TraverserError> {
    prepare_parsed(parse(query)?, query, params, resolver)
}

/// [`prepare`] through this thread's cache of prepared queries (issue #43, [`super::cache`]):
/// the parse and the binding of a text seen before are reused, its plan while the facts it
/// was planned from hold, and the plan's lowering while the call's values pass the tests of a
/// kept template ([`lower_planned`], perf wave 3 E3). Only `gql()` itself comes here, never
/// the placeholder analyses.
fn prepare_cached<S: GraphStorage>(
    query: &str,
    params: &[(CompactString, ElementProperty)],
    resolver: &Resolver<'_>,
) -> Result<(Lowered<S>, Option<WorkloadKey>), TraverserError> {
    let fresh = |lowered: Result<Lowered<S>, TraverserError>| lowered.map(|l| (l, None));
    if query.len() > super::cache::MAX_CACHED_TEXT {
        return fresh(prepare(query, params, resolver));
    }
    if let Some(prepared) = super::cache::get(query) {
        if !prepared.supplied_by(|name| params.iter().any(|(n, _)| n == name)) {
            // The binder's error, with its suggestion of a supplied name.
            return fresh(prepare(query, params, resolver));
        }
        #[cfg(debug_assertions)]
        debug_check_bound(query, &prepared.bound);
        let planned = prepared.plan(resolver.facts);
        return lower_planned(query, &prepared.bound, &planned, params);
    }
    let parsed = parse(query)?;
    if has_procedures(&parsed.body) {
        // Resolved against the catalog with the parameter values: never cached.
        return fresh(prepare_parsed(parsed, query, params, resolver));
    }
    let bound = bind_with_parameters(&parsed, params.iter().map(|(name, _)| name.as_str()))?;
    let prepared = std::rc::Rc::new(super::cache::Prepared::new(bound));
    super::cache::insert(query, std::rc::Rc::clone(&prepared));
    let planned = prepared.plan(resolver.facts);
    lower_planned(query, &prepared.bound, &planned, params)
}

/// The lowering of the cached plan `planned` for a call with `params` (perf wave 3 E3): a kept
/// template whose tests the values pass, instantiated with them (no lowering); else the plan
/// lowered as a template over the call's values (`template` module docs), kept for the calls
/// after it, and instantiated. A plan whose lowering cannot be kept is lowered afresh on every
/// call, as before.
fn lower_planned<S: GraphStorage>(
    query: &str,
    bound: &BoundQuery,
    planned: &super::cache::Planned,
    params: &[(CompactString, ElementProperty)],
) -> Result<(Lowered<S>, Option<WorkloadKey>), TraverserError> {
    if let Some(kept) = planned.template(params)
        && let Ok(lowered) = kept.instantiate::<S>(params)
    {
        return Ok((lowered, kept.workload_key(params)));
    }
    #[cfg(test)]
    super::cache::stats::count(super::cache::stats::Event::Lower);
    let fresh = || {
        Lowering::new(query, bound, &planned.plan, params)
            .run::<S>(Start::Query)
            .map(|lowered| (lowered, None))
    };
    if planned.refused() {
        return fresh();
    }
    let recording = template::record_lowering();
    let lowered = Lowering::new(query, bound, &planned.plan, params)
        .run::<crate::graph::TraversalGraph>(Start::Query);
    let recording = recording.finish();
    // A lowering error is the same over every storage (the lowering never reads it).
    let lowered = lowered?;
    let kept = if recording.oversized {
        None
    } else {
        template::Template::keep(&lowered, recording.conditions)
    };
    let key = match kept {
        Some(kept) => planned.keep(kept).workload_key(params),
        None => {
            planned.refuse();
            None
        }
    };
    match lowered.instantiate::<S>(&super::template::Binder::new(params)) {
        Ok(lowered) => Ok((lowered, key)),
        Err(_) => fresh(),
    }
}

/// Debug builds: a cached binding must be the one a fresh parse and bind of `query` gives.
#[cfg(debug_assertions)]
fn debug_check_bound(query: &str, cached: &BoundQuery) {
    let fresh = parse(query).and_then(|parsed| super::bind::bind(&parsed));
    debug_assert!(
        fresh.as_ref().is_ok_and(|fresh| fresh == cached),
        "the cached binding of a GQL query differs from a fresh one: {query}"
    );
}

/// [`prepare`] of a parsed query.
fn prepare_parsed<S: GraphStorage>(
    mut parsed: super::ast::Query,
    query: &str,
    params: &[(CompactString, ElementProperty)],
    resolver: &Resolver<'_>,
) -> Result<Lowered<S>, TraverserError> {
    // Stage 3h: every call of a saved query resolved against the catalog first.
    let calls = resolve(&mut parsed, Some(params), resolver)?;
    let bound = bind_with_parameters(&parsed, params.iter().map(|(name, _)| name.as_str()))?;
    let plan = plan(&bound, resolver.facts, None);
    Lowering::new(query, &bound, &plan, params)
        .with_calls(&calls)
        .run(Start::Query)
}

/// The data writes the plan of `query` asks the authorization check for (each once, in plan
/// order, child traversals depth first) and the [`AccessFlow`] the plan states after its last
/// step: what a saved query's body calling `g.gql(query)` may write (`script/effects.rs`).
/// `query` is lowered exactly as `gql()` lowers it, on an empty scratch graph (the write steps
/// do not depend on the planner's statistics), each parameter it reads standing for a
/// placeholder value (labels never come from parameters, so the requests do not depend on
/// them). A query that does not parse or bind writes nothing (it fails before it runs);
/// `None` when no placeholder lowers (a parameter whose value the plan itself needs, such as
/// `LIMIT $n`), which the caller treats as "may write anything".
#[cfg(feature = "script")]
pub(crate) fn planned_writes(query: &str) -> Option<PlannedWrites> {
    let nothing = || {
        Some(PlannedWrites {
            writes: Vec::new(),
            flow: Default::default(),
            calls: Vec::new(),
        })
    };
    let Ok(mut parsed) = parse(query) else {
        return nothing();
    };
    let Ok(calls) = resolve(&mut parsed, None, &deferred_resolver()) else {
        return nothing();
    };
    let Ok(bound) = super::bind::bind(&parsed) else {
        return nothing();
    };
    let (writes, flow) = lower_with_placeholders(query, &bound).ok()?;
    Some(PlannedWrites {
        writes,
        flow,
        calls: called(&calls),
    })
}

/// What [`planned_writes`] finds: the data writes of the plan itself, the flow after its last
/// step, and the saved queries it calls (stage 3h), whose effects the caller adds.
#[cfg(feature = "script")]
pub(crate) struct PlannedWrites {
    /// The data writes of the plan, without those of the saved queries it calls.
    pub(crate) writes: Vec<crate::graph::AccessRequestBuf>,
    /// The flow after its last step.
    pub(crate) flow: crate::traversal::step::AccessFlow,
    /// The names of the saved queries it calls, each once, in text order.
    pub(crate) calls: Vec<String>,
}

/// The resolver of the analysis of a query's own plan (stage 3h, [`Resolver::deferred`]): no
/// catalog, the calls not looked up.
#[cfg(feature = "script")]
fn deferred_resolver() -> Resolver<'static> {
    let mut resolver = Resolver::new(&NoProcedures, &NoFacts);
    resolver.deferred = true;
    resolver
}

/// The names of the saved queries `calls` call, each once, in order.
#[cfg(feature = "script")]
fn called(calls: &[ResolvedCall]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for call in calls {
        if !names.contains(&call.name) {
            names.push(call.name.clone());
        }
    }
    names
}

/// `query` (bound as `bound`) lowered on an empty scratch graph with each parameter it reads
/// standing for a placeholder value (first `1`, then `NULL`): the data writes its plan asks the
/// authorization check for and the flow after its last step ([`planned_writes`]), or the error
/// of the first placeholder when none lowers.
#[cfg(feature = "script")]
fn lower_with_placeholders(
    query: &str,
    bound: &super::bind::BoundQuery,
) -> Result<
    (
        Vec<crate::graph::AccessRequestBuf>,
        crate::traversal::step::AccessFlow,
    ),
    TraverserError,
> {
    use crate::graph::TraversalGraph;
    let scratch = TraversalGraph::new();
    let mut first_error = None;
    for placeholder in [ElementProperty::from(1), ElementProperty::Null] {
        let params: Vec<(CompactString, ElementProperty)> = bound
            .parameters
            .iter()
            .map(|p| (CompactString::new(&p.name), placeholder.clone()))
            .collect();
        let source = GraphTraversalSource::new(&scratch);
        let lowered = {
            let facts = StorageFacts::from_storage(&source.storage)?;
            // The calls of saved queries add no step here (their effects are added by name,
            // `PlannedWrites::calls`); their arguments are placeholders too.
            let mut resolver = Resolver::new(&NoProcedures, &facts);
            resolver.deferred = true;
            resolver.placeholders = true;
            prepare::<&TraversalGraph>(query, &params, &resolver)
        };
        match lowered {
            Ok(lowered) => {
                let mut steps = lowered.emit(source).steps;
                let mut writes = Vec::new();
                let flow = crate::traversal::permission_check::plan_write_requests(
                    &mut steps,
                    &mut writes,
                );
                return Ok((writes, flow));
            }
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.unwrap_or_else(|| {
        GqlErrorBuilder::new(
            GqlErrorKind::Semantic,
            0..query.len(),
            "the query does not lower",
        )
        .into_error(query)
    }))
}

/// What the script layer checks when a saved query written in GQL is stored or called
/// (`script/saved_query_gql.rs`): the parameters the query reads (each once, in the order of
/// their first `$name`) and the data writes its plan asks for ([`planned_writes`], exact per
/// label). `query` is parsed, bound and lowered as `gql()` lowers it, on an empty scratch graph
/// with placeholder parameter values; `Err` is the first error (parse, bind or lowering) with
/// its GQLSTATUS and caret.
#[cfg(feature = "script")]
pub(crate) fn saved_query_plan(
    query: &str,
    catalog: Option<&dyn Procedures>,
) -> Result<SavedQueryPlan, TraverserError> {
    let first_use = |bound: &super::bind::BoundQuery| {
        let mut parameters: Vec<String> = Vec::new();
        for parameter in &bound.parameters {
            if !parameters.contains(&parameter.name) {
                parameters.push(parameter.name.clone());
            }
        }
        parameters
    };
    // Stage 3h (3h.P0 D12): with the catalog every call is checked as a call of the query
    // resolves it (its parameter values not known yet), and an implicit argument names the
    // parameter it reads.
    let checked = match catalog {
        Some(catalog) => {
            let mut parsed = parse(query)?;
            resolve(&mut parsed, None, &Resolver::new(catalog, &NoFacts))?;
            Some(first_use(&super::bind::bind(&parsed)?))
        }
        None => None,
    };
    let mut parsed = parse(query)?;
    let calls = resolve(&mut parsed, None, &deferred_resolver())?;
    let bound = super::bind::bind(&parsed)?;
    let unknown_parameters = checked.is_none() && calls.iter().any(|c| c.implicit_arguments);
    let parameters = checked.unwrap_or_else(|| first_use(&bound));
    let (writes, _) = lower_with_placeholders(query, &bound)?;
    Ok(SavedQueryPlan {
        parameters,
        writes,
        calls: called(&calls),
        unknown_parameters,
    })
}

/// What [`saved_query_plan`] finds.
#[cfg(feature = "script")]
pub(crate) struct SavedQueryPlan {
    /// The parameters the query reads, each once, in the order of their first `$name`.
    pub(crate) parameters: Vec<String>,
    /// The data writes of its plan, without those of the saved queries it calls.
    pub(crate) writes: Vec<crate::graph::AccessRequestBuf>,
    /// The saved queries it calls (stage 3h), each once, in text order: their effects are its
    /// effects too (`script/effects.rs`, transitively).
    pub(crate) calls: Vec<String>,
    /// Without the catalog: a call without parentheses reads parameters of the query that
    /// [`SavedQueryPlan::parameters`] cannot name (they are the called query's), so a declared
    /// parameter missing from it may still be read.
    pub(crate) unknown_parameters: bool,
}

/// The most subquery bodies one query lowers (module docs, "Subqueries"): each host of a
/// subquery gets its own child, and a `LET` value holding one puts it into every expression
/// that reads the name, also inside other bodies, so nested bodies multiply. Far beyond any
/// written query; it keeps a query fast to prepare.
pub(crate) const MAX_LOWERED_SUBQUERIES: usize = 1024;

/// The names a compiled expression resolves (slot `i` < bindings: binding `i`; then the
/// `RETURN` columns for `ORDER BY`).
struct LowerScope<'a> {
    /// The key of each binding ([`Binding::key`](super::bind::Binding), the name stored
    /// expressions use; `None`: anonymous).
    names: &'a [Option<String>],
    /// The slot the reserved empty name stands for: the element a synthesized expression
    /// (an inline property of an anonymous node, a label factor) is about, or an `ORDER BY`
    /// key that is a whole column. No query can write the empty name.
    this: Option<usize>,
    /// The aliased `RETURN` columns `ORDER BY` may name, with their slots (an alias shadows a
    /// variable of the same name).
    aliases: &'a [(String, usize)],
    params: &'a [(CompactString, ElementProperty)],
    bound: &'a BoundQuery,
    /// The subqueries the step being compiled hosts, in hosting order (the 2b hook); `None`:
    /// no subquery can run here.
    hooks: Option<&'a Hooks>,
}

/// The subqueries (indexes into `BoundQuery::subqueries`) one step hosts, in the order its
/// compiled expressions number them ([`Scope::subquery`]); each once.
type Hooks = std::cell::RefCell<Vec<usize>>;

impl Scope for LowerScope<'_> {
    fn subquery(&self, span: Span) -> Option<Result<usize, super::eval::EvalError>> {
        let hooks = self.hooks?;
        let k = self.bound.subquery_at(span)?;
        let mut hooks = hooks.borrow_mut();
        if let Some(index) = hooks.iter().position(|&h| h == k) {
            return Some(Ok(index));
        }
        if hooks.len() >= MAX_HOSTED_SUBQUERIES {
            return Some(Err(super::eval::EvalError::new(
                super::eval::status::LIMIT,
                format!("one expression step holds more than {MAX_HOSTED_SUBQUERIES} subqueries"),
                span,
            )));
        }
        hooks.push(k);
        Some(Ok(hooks.len() - 1))
    }

    fn variable(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return self.this;
        }
        if let Some((_, slot)) = self.aliases.iter().find(|(alias, _)| alias == name) {
            return Some(*slot);
        }
        self.names.iter().position(|n| n.as_deref() == Some(name))
    }

    fn parameter(&self, name: &str) -> Option<ElementProperty> {
        parameter(self.params, name).cloned()
    }

    fn kind(&self, name: &str) -> Kind {
        if name.is_empty() || self.aliases.iter().any(|(alias, _)| alias == name) {
            return Kind::ANY;
        }
        self.names
            .iter()
            .position(|n| n.as_deref() == Some(name))
            .and_then(|slot| self.bound.bindings.get(slot))
            .map_or(Kind::ANY, |binding| {
                binding_kind(binding, &self.bound.segments)
            })
    }
}

/// The kinds a binding certainly holds for the static kind check (stage 3f): a node, edge or
/// path variable of a pattern or of a `WITH` column holding one; any kind for a value, a group
/// variable (inside a quantified body it is one element, outside it the list), a `FOR` item
/// or a `CALL` / `MERGE` column, and a value written as a node that is checked at run time.
fn binding_kind(binding: &super::bind::Binding, segments: &[Segment]) -> Kind {
    if binding.group || binding.checked {
        return Kind::ANY;
    }
    if let Some(column) = binding.column
        && !matches!(segments.get(column.segment), Some(Segment::With(_)))
    {
        return Kind::ANY;
    }
    match binding.kind {
        BindingKind::Node => Kind::NODE,
        BindingKind::Edge => Kind::EDGE,
        BindingKind::Path => Kind::PATH,
        BindingKind::Value => Kind::ANY,
    }
}

/// The labels for the step that reaches an element (`None`: no label restriction there), the
/// steps that run on the element before its `as()`, and the conjuncts holding a subquery (the
/// hooked `gql:filter`s, then the fast-path `EXISTS` children) that run after it (design E11:
/// last; after the `as()`, so a body reading the element through its label, a path variable for
/// one, finds it).
type ElementSteps<S> = (Option<Vec<String>>, Vec<Instr<S>>, Vec<Instr<S>>);

struct Lowering<'q> {
    query: &'q str,
    shared: Arc<str>,
    bound: &'q BoundQuery,
    plan: &'q LogicalPlan,
    params: &'q [(CompactString, ElementProperty)],
    names: Vec<Option<String>>,
    /// The subquery bodies lowered so far (bounded by [`MAX_LOWERED_SUBQUERIES`]).
    children: std::cell::Cell<usize>,
    /// Every linear query of the bound query (stage 2d): the top-level ones in text order
    /// first (the first one is the query when it is linear), then those of `CALL` bodies and
    /// whole-query subquery bodies. The `RETURN` row of linear query `p` is result pipeline
    /// `segments.len() + p` ([`Site::ordered`], [`Lowering::result_of`]).
    linears: Vec<&'q BoundLinear>,
    /// Per binding: a variable of the body of a parenthesized path pattern quantified by `?`
    /// (stage 2e, ISO conditional singletons): absent (`NULL`) after zero iterations, so a
    /// trail check against it reads every occurrence (`gql:trail`, none passes) instead of
    /// `where(P.neq(..))`, which would drop the row.
    conditional: Vec<bool>,
    /// The calls of saved queries the resolution found (stage 3h), by
    /// `ProcedureRef::index`.
    calls: &'q [ResolvedCall],
}

impl<'q> Lowering<'q> {
    fn new(
        query: &'q str,
        bound: &'q BoundQuery,
        plan: &'q LogicalPlan,
        params: &'q [(CompactString, ElementProperty)],
    ) -> Self {
        Lowering {
            query,
            shared: Arc::from(query),
            bound,
            plan,
            params,
            names: bound.bindings.iter().map(|b| b.key.clone()).collect(),
            children: std::cell::Cell::new(0),
            linears: linears(bound),
            conditional: conditional_bindings(bound),
            calls: &[],
        }
    }

    /// The calls of saved queries the resolution found (stage 3h).
    fn with_calls(mut self, calls: &'q [ResolvedCall]) -> Self {
        self.calls = calls;
        self
    }

    /// The result pipeline index of the `RETURN` row of `linear` (see [`Self::linears`]).
    fn result_of(&self, linear: &BoundLinear) -> usize {
        let p = self
            .linears
            .iter()
            .position(|l| std::ptr::eq(*l, linear))
            .unwrap_or(0);
        self.bound.segments.len() + p
    }

    /// The `RETURN` columns of result pipeline `result` when it is a `RETURN` row.
    fn return_columns(&self, result: usize) -> Option<&'q [Column]> {
        let p = result.checked_sub(self.bound.segments.len())?;
        self.linears.get(p).map(|l| l.columns.as_slice())
    }

    /// Every pipeline of the plan, those of `CALL` bodies and whole-query subquery bodies
    /// included (in no particular order).
    fn pipelines(&self) -> Vec<&'q PipelinePlan> {
        let plan: &'q LogicalPlan = self.plan;
        let mut work: Vec<&'q CompositePlan> = vec![&plan.body];
        work.extend(plan.subqueries.iter().filter_map(|s| s.query.as_deref()));
        let mut pipelines = Vec::new();
        while let Some(composite) = work.pop() {
            for pipeline in composite.blocks().flat_map(UnionPlan::operands) {
                pipelines.push(pipeline);
                for stage in &pipeline.stages {
                    match stage {
                        Stage::Call(call) => work.push(&call.plan),
                        Stage::Write(write) => work.extend(write.merge.as_deref()),
                        Stage::Match { .. }
                        | Stage::Optional { .. }
                        | Stage::Materialize(_)
                        | Stage::For(_)
                        | Stage::Rows(_) => {}
                    }
                }
            }
        }
        pipelines
    }

    fn scope<'s>(
        &'s self,
        this: Option<usize>,
        aliases: &'s [(String, usize)],
        hooks: Option<&'s Hooks>,
    ) -> LowerScope<'s> {
        LowerScope {
            names: &self.names,
            this,
            aliases,
            params: self.params,
            bound: self.bound,
            hooks,
        }
    }

    /// Compiles `expr` where no subquery can run (the binder or planner keeps them away).
    fn compile<S: GraphStorage>(
        &self,
        expr: &Expr,
        this: Option<usize>,
        aliases: &[(String, usize)],
    ) -> Result<RowExpr<S>, TraverserError> {
        self.compile_in(expr, this, aliases, None)
    }

    /// Compiles `expr` for a step hosting the subqueries it holds in `hooks` (the 2b hook).
    fn compile_in<S: GraphStorage>(
        &self,
        expr: &Expr,
        this: Option<usize>,
        aliases: &[(String, usize)],
        hooks: Option<&Hooks>,
    ) -> Result<RowExpr<S>, TraverserError> {
        compile(expr, &self.scope(this, aliases, hooks))
            .map_err(|error| eval_error(self.query, error))
    }

    /// The bodies of the subqueries a step at `site` hosts (`hooks`, in hosting order), each
    /// the body's plan for the site's current element lowered from the site (as for the fast
    /// path, [`Self::body`]).
    fn bodies<S: GraphStorage>(
        &self,
        hooks: Hooks,
        site: Site,
    ) -> Result<Bodies<S>, TraverserError> {
        hooks
            .into_inner()
            .into_iter()
            .map(|k| match self.bound.subqueries.get(k) {
                Some(sub) => self.body(k, sub.span, site),
                None => Err(self.unlowered()),
            })
            .collect()
    }

    /// Lowers the whole query from `start`: [`Start::Query`] for a query of its own,
    /// `Start::At(Site::default())` for the body of a called saved query (stage 3h), which runs
    /// on one fresh row (that row is its unit row).
    fn run<S: GraphStorage>(self, start: Start) -> Result<Lowered<S>, TraverserError> {
        let mut instrs = Vec::new();
        let bound = self.bound;
        // The `RETURN` ending a query that deletes checks for removed elements (W28).
        let returning = bound.segments.iter().any(|segment| {
            matches!(segment, Segment::Write(write) if matches!(**write, BoundWrite::Delete(_)))
        });
        self.composite(&self.plan.body, &bound.body, start, returning, &mut instrs)?;
        let labels = self.labels();
        let row_labels = self.row_labels(&labels);
        let columns: Vec<Option<ColumnRef>> = bound.bindings.iter().map(|b| b.column).collect();
        let ordered = self.ordered_tables();
        let (mut labelled, rows_labelled) = self.labelled(&instrs, &columns, &ordered);
        let items: Vec<bool> = self
            .bound
            .segments
            .iter()
            .map(|segment| matches!(segment, Segment::For(f) if f.ordinal.is_none()))
            .collect();
        let GroupTables {
            groups,
            part_labels,
            anchors,
            reversed,
        } = self.groups(&labels, &mut labelled);
        let inner_labels = self.inner_labels(&labels);
        let paths = self.paths(&labels, &inner_labels, &reversed, &anchors);
        let created_paths = self.created_paths(&labels);
        if !bound.writes() {
            self.fuse_chains(&mut instrs, &labels, &labelled, &columns, &ordered);
        }
        Ok(Lowered {
            query: self.shared,
            instrs,
            labels: labels.into(),
            labelled: labelled.into(),
            columns: columns.into(),
            row_labels: row_labels.into(),
            rows_labelled: rows_labelled.into(),
            ordered: ordered.into(),
            items: items.into(),
            groups: groups.into(),
            part_labels: part_labels.into(),
            inner_labels: inner_labels.into(),
            paths: paths.into(),
            created_paths: created_paths.into(),
            writes: bound.writes(),
            result_columns: bound
                .body
                .last()
                .first
                .columns
                .iter()
                .map(|c| CompactString::new(&c.name))
                .collect(),
        })
    }

    /// Lowers a composite query (stage 2d, design item 8), the whole query or the body of a
    /// `CALL` (`start`: where its first block starts): its blocks in `NEXT` order, each one
    /// operand inline or several as `union(__.<op>, ..)` (the start step `g.union(..)` for the
    /// first block of the query, a mid-traversal `union()` after `NEXT` or in a `CALL` body,
    /// whose operands each read every record of the block before, or the incoming row: the
    /// children of `union()` see the whole input), then `gql:distinct()` for `UNION` /
    /// `UNION DISTINCT`. `returning`: the `RETURN` of its last block ends a query that deletes
    /// (its operands' result pipelines use the returning builders, W28 of stage 3d).
    #[inline(never)]
    fn composite<S: GraphStorage>(
        &self,
        plan: &'q CompositePlan,
        bound: &'q BoundComposite,
        start: Start,
        returning: bool,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<(), TraverserError> {
        let last = bound.next.len();
        let blocks = std::iter::once(&bound.first).chain(&bound.next);
        if plan.blocks().count() != bound.next.len() + 1 {
            return Err(self.unlowered());
        }
        for (k, (block_plan, block)) in plan.blocks().zip(blocks).enumerate() {
            if block_plan.operands().count() != block.operands().count() {
                return Err(self.unlowered());
            }
            // A block after `NEXT` starts with the `Stage::Rows` of the block before.
            let start = if k == 0 {
                start
            } else {
                Start::At(Site::default())
            };
            let returning = returning && k == last;
            if block_plan.unions.is_empty() {
                self.linear(&block_plan.first, &block.first, start, returning, instrs)?;
            } else {
                let mut branches = Vec::with_capacity(block_plan.unions.len() + 1);
                for (pipeline, linear) in block_plan.operands().zip(block.operands()) {
                    let mut branch = Vec::new();
                    self.linear(pipeline, linear, start, returning, &mut branch)?;
                    branches.push(branch);
                }
                instrs.push(Instr::Union(branches));
            }
            if block_plan.distinct {
                instrs.push(Instr::Distinct);
            }
        }
        Ok(())
    }

    /// Lowers one linear query: its match pipeline, its later stages, its result pipeline,
    /// from `start` (see [`Start`]); `returning` as for [`Self::composite`].
    fn linear<S: GraphStorage>(
        &self,
        plan: &'q PipelinePlan,
        linear: &BoundLinear,
        start: Start,
        returning: bool,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<(), TraverserError> {
        let site = match start {
            Start::Query => {
                // A query that does not start with `MATCH` (`OPTIONAL MATCH`, `FOR`, `WITH`,
                // `RETURN`, `CALL`, or the conjuncts of a leading `LET` / `FILTER` pipeline)
                // starts from one unit row.
                if !matches!(plan.ops.first(), Some(Op::Scan(_) | Op::Anchor(_))) {
                    instrs.push(Instr::Unit);
                }
                Site::default()
            }
            Start::At(site) => site,
        };
        let mut site = self.ops(&plan.ops, site, instrs)?;
        for stage in &plan.stages {
            site = match stage {
                Stage::Match { ops, .. } => self.ops(ops, site, instrs)?,
                Stage::Optional { ops, segment, .. } => {
                    let mut part = Vec::new();
                    self.ops(ops, site, &mut part)?;
                    part.push(Instr::PartLabel(*segment));
                    in_part(&mut part, *segment);
                    instrs.push(Instr::Optional(part));
                    // The current object differs per row (matched or not): every later read
                    // goes through a label.
                    Site::default()
                }
                Stage::Materialize(m) => self.materialize(m, site, instrs)?,
                Stage::For(f) => self.for_stage(f, site, instrs)?,
                // The records of the block before are the rows (design E19): read like the row
                // of a materializing `WITH` (`#n<k>` only when read after leaving it).
                Stage::Rows(rows) => {
                    instrs.push(Instr::RowLabel(rows.segment));
                    Site::row(rows.segment)
                }
                Stage::Call(call) => self.call(call, site, instrs)?,
                Stage::Write(write) => self.write(write, site, instrs)?,
            };
        }
        if linear.end == QueryEnd::Return {
            self.pipeline(
                &plan.result,
                &linear.columns,
                &linear.order_by,
                (site, self.result_of(linear)),
                returning,
                instrs,
            )?;
        } else {
            // `FINISH` or a write ending (design W2): the rows did their work, none returns.
            instrs.push(Instr::Discard);
        }
        Ok(())
    }

    /// Lowers a write clause at `site` (stage 3a, [`WriteStage`]): an `INSERT` as one insert
    /// step per new node in text order, then one per new edge in text order (design W-d),
    /// each followed by its element's `as()` (emitted only when read later, D11). The first
    /// step reads the row at `site`; each later one runs on the element created just before
    /// (the current object), so an edge's end inserted right before it is `Binding::Current`.
    /// Returns the site on the last element created.
    fn write<S: GraphStorage>(
        &self,
        stage: &WriteStage,
        mut site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        let Some(Segment::Write(write)) = self.bound.segments.get(stage.segment) else {
            return Err(self.unlowered());
        };
        match &**write {
            BoundWrite::Insert(insert) => site = self.insert_chain(insert, site, None, instrs)?,
            // `SET` (stage 3c): one step on the row; it emits the row unchanged, the site stays.
            BoundWrite::Set(set) => {
                let hooks = Hooks::default();
                let (items, targets) = self.set_items(&set.items, &hooks)?;
                instrs.push(Instr::Set {
                    items,
                    targets,
                    site,
                    subqueries: self.bodies(hooks, site)?,
                });
            }
            // `REMOVE` (stage 3c): as `SET`, without values.
            BoundWrite::Remove(remove) => {
                let mut items = Vec::with_capacity(remove.items.len());
                let mut targets = Vec::with_capacity(remove.items.len());
                for item in &remove.items {
                    let target = self.write_target(&item.target);
                    let span = item.span;
                    items.push(match &item.kind {
                        BoundRemoveKind::Property(key) => GqlRemoveItem::Property {
                            target,
                            key: CompactString::from(key.name.as_str()),
                            span,
                        },
                        BoundRemoveKind::Labels(labels) => GqlRemoveItem::Labels {
                            target,
                            labels: label_names(labels),
                            span,
                        },
                    });
                    targets.push(item.target.binding);
                }
                instrs.push(Instr::Remove {
                    items,
                    targets,
                    site,
                });
            }
            // `MERGE` (stage 3e): one `gql:merge` step; its rows are its records.
            BoundWrite::Merge(merge) => return self.merge(stage, merge, site, instrs),
            // `DELETE` (stage 3d): one step on all rows at once (it collects every target, checks
            // `NODETACH`, then removes); it emits the rows unchanged, the site stays.
            BoundWrite::Delete(delete) => {
                let hooks = Hooks::default();
                let mut targets = Vec::with_capacity(delete.targets.len());
                for target in &delete.targets {
                    let (element, labels) = match &target.kind {
                        DeleteKind::Node => (Some(ElementKind::Vertex), Vec::new()),
                        DeleteKind::Edge { labels } => (
                            Some(ElementKind::Edge),
                            labels.as_deref().map(label_names).unwrap_or_default(),
                        ),
                        DeleteKind::Path
                        | DeleteKind::List
                        | DeleteKind::Null
                        | DeleteKind::Unknown => (None, Vec::new()),
                    };
                    targets.push(GqlDeleteTarget {
                        value: self.compile_in(&target.value.expr, None, &[], Some(&hooks))?,
                        element,
                        labels,
                    });
                }
                instrs.push(Instr::Delete {
                    keyword: delete.keyword,
                    detach: delete.detach,
                    targets,
                    site,
                    subqueries: self.bodies(hooks, site)?,
                });
            }
        }
        Ok(site)
    }

    /// The insert chain of `insert` from `site` (stage 3a, see [`Self::write`]); `creating`:
    /// inside the create child of the `MERGE` of that segment ([`Site::creating`]). Returns
    /// the site on the last element created.
    fn insert_chain<S: GraphStorage>(
        &self,
        insert: &BoundInsert,
        mut site: Site,
        creating: Option<usize>,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        for node in &insert.nodes {
            let hooks = Hooks::default();
            let properties = self.insert_properties(&node.properties, &hooks)?;
            instrs.push(Instr::InsertNode {
                labels: node
                    .labels
                    .iter()
                    .map(|l| CompactString::from(l.name.as_str()))
                    .collect(),
                properties,
                site,
                subqueries: self.bodies(hooks, site)?,
            });
            instrs.push(Instr::Label(node.binding));
            site = Site::created(node.binding, creating);
        }
        for edge in &insert.edges {
            let hooks = Hooks::default();
            let properties = self.insert_properties(&edge.properties, &hooks)?;
            instrs.push(Instr::InsertEdge {
                label: CompactString::from(edge.label.name.as_str()),
                from: self.insert_end(insert, edge.source, edge.span),
                to: self.insert_end(insert, edge.target, edge.span),
                properties,
                site,
                subqueries: self.bodies(hooks, site)?,
            });
            instrs.push(Instr::Label(edge.binding));
            site = Site::created(edge.binding, creating);
        }
        Ok(site)
    }

    /// The items of a `SET` clause or of the `ON` parts of a `MERGE`, compiled for a step
    /// hosting the subqueries their values hold (`hooks`), and their targets in item order
    /// (their row bindings are set at emission, [`Instr::Set`]).
    fn set_items<S: GraphStorage>(
        &self,
        items: &[BoundSetItem],
        hooks: &Hooks,
    ) -> Result<(Vec<GqlSetItem<S>>, Vec<BindingId>), TraverserError> {
        let mut compiled = Vec::with_capacity(items.len());
        let mut targets = Vec::with_capacity(items.len());
        for item in items {
            let target = self.write_target(&item.target);
            let span = item.span;
            compiled.push(match &item.kind {
                BoundSetKind::Property { key, value } => GqlSetItem::Property {
                    target,
                    key: CompactString::from(key.name.as_str()),
                    value: self.compile_in(&value.expr, None, &[], Some(hooks))?,
                    span,
                },
                BoundSetKind::Replace(value) => GqlSetItem::Replace {
                    target,
                    value: self.compile_in(&value.expr, None, &[], Some(hooks))?,
                    span,
                },
                BoundSetKind::Merge(value) => GqlSetItem::Merge {
                    target,
                    value: self.compile_in(&value.expr, None, &[], Some(hooks))?,
                    span,
                },
                BoundSetKind::Labels(labels) => GqlSetItem::Labels {
                    target,
                    labels: label_names(labels),
                    span,
                },
            });
            targets.push(item.target.binding);
        }
        Ok((compiled, targets))
    }

    /// Lowers a `MERGE` at `site` (stage 3e, [`WriteStage::merge`], [`Upsert`]): the match
    /// child is its synthesized body lowered from `site` like a `CALL` body (ending in the
    /// `gql:project` of the record); the create child is the 3a insert chain of the create
    /// template from `site` (an element bound before the clause that the created path holds
    /// and that has no label of its own, a `WITH` column, is moved to first and labelled),
    /// ending in a `gql:project` of the same columns, where the created elements are read
    /// through their own labels ([`Site::creating`]); the checks are the pattern's values on
    /// `site`; the `ON` items run on the record. Then the row label `#m<k>` (emitted only when
    /// read later). Returns the site on the record. A thin frame: it recurses through
    /// [`Self::composite`].
    #[inline(never)]
    fn merge<S: GraphStorage>(
        &self,
        stage: &'q WriteStage,
        merge: &'q BoundMerge,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        let Some(plan) = stage.merge.as_deref() else {
            return Err(self.unlowered());
        };
        let segment = stage.segment;
        let create = &merge.create;
        // The checks (P0 E1): every value of the pattern, read on the incoming row.
        let checks = create
            .nodes
            .iter()
            .flat_map(|n| &n.properties)
            .chain(create.edges.iter().flat_map(|e| &e.properties))
            .map(|p| {
                Ok(GqlInsertProperty {
                    key: CompactString::from(p.key.name.as_str()),
                    value: self.compile(&p.value, None, &[])?,
                })
            })
            .collect::<Result<Vec<_>, TraverserError>>()?;
        // The match child.
        let mut matcher = Vec::new();
        self.composite(plan, &merge.body, Start::At(site), false, &mut matcher)?;
        // The create child.
        let mut creator = Vec::new();
        let creating = Some(segment);
        let mut at = Site { creating, ..site };
        if merge.path.is_some() {
            for &id in &merge.elements {
                if !merge.outputs.contains(&id) && self.is_column(id) {
                    creator.push(self.bind(id, at)?);
                    creator.push(Instr::Label(id));
                    at = Site::created(id, creating);
                }
            }
        }
        let at = self.insert_chain(create, at, creating, &mut creator)?;
        let names = merge
            .body
            .last()
            .first
            .columns
            .iter()
            .map(|c| c.name.as_str());
        let reserved = Expr {
            kind: ExprKind::Variable(Identifier {
                name: String::new(),
                span: merge.span,
            }),
            span: merge.span,
        };
        let mut columns = Vec::with_capacity(merge.outputs.len());
        for (&output, name) in merge.outputs.iter().zip(names) {
            columns.push(GqlColumn {
                name: CompactString::from(name),
                expr: self.compile(&reserved, Some(output.0), &[])?,
            });
        }
        if columns.len() != merge.outputs.len() {
            return Err(self.unlowered());
        }
        creator.push(Instr::Project {
            columns,
            site: at,
            subqueries: Vec::new(),
            returning: false,
        });
        // The `ON` items, on the record.
        let record = Site::row(segment);
        let hooks = Hooks::default();
        let (on_create, on_create_targets) = self.set_items(&merge.on_create, &hooks)?;
        let (on_match, on_match_targets) = self.set_items(&merge.on_match, &hooks)?;
        let create_labels = create
            .nodes
            .iter()
            .flat_map(|n| {
                let labels: Vec<Option<CompactString>> = if n.labels.is_empty() {
                    vec![None]
                } else {
                    n.labels
                        .iter()
                        .map(|l| Some(CompactString::from(l.name.as_str())))
                        .collect()
                };
                labels.into_iter().map(|l| (ElementKind::Vertex, l))
            })
            .chain(create.edges.iter().map(|e| {
                (
                    ElementKind::Edge,
                    Some(CompactString::from(e.label.name.as_str())),
                )
            }))
            .collect();
        instrs.push(Instr::Upsert(Box::new(Upsert {
            matcher,
            creator,
            checks,
            site,
            on_create,
            on_create_targets,
            on_match,
            on_match_targets,
            record,
            subqueries: self.bodies(hooks, record)?,
            // The synthesized body's span is the pattern's.
            pattern: merge.body.first.first.span,
            create_labels,
        })));
        instrs.push(Instr::RowLabel(segment));
        Ok(record)
    }

    /// The target of a `SET` / `REMOVE` item with the static facts the access requests are
    /// built from (design C6 of stage 3c); its row binding is set at emission (it depends on
    /// the labelling, [`Instr::Set`]).
    fn write_target(&self, target: &WriteTarget) -> GqlWriteTarget {
        let (element, labels) = match &target.kind {
            TargetKind::Node => (Some(ElementKind::Vertex), Vec::new()),
            TargetKind::Edge { labels } => (
                Some(ElementKind::Edge),
                labels.as_deref().map(label_names).unwrap_or_default(),
            ),
            TargetKind::Unknown => (None, Vec::new()),
        };
        GqlWriteTarget {
            name: CompactString::from(
                self.query
                    .get(target.span.start..target.span.end)
                    .unwrap_or_default(),
            ),
            binding: Binding::Current,
            span: target.span,
            element,
            labels,
        }
    }

    /// The values of an inserted element, compiled for a step hosting the subqueries they
    /// hold (`hooks`).
    fn insert_properties<S: GraphStorage>(
        &self,
        properties: &[InsertProperty],
        hooks: &Hooks,
    ) -> Result<Vec<GqlInsertProperty<S>>, TraverserError> {
        properties
            .iter()
            .map(|p| {
                Ok(GqlInsertProperty {
                    key: CompactString::from(p.key.name.as_str()),
                    value: self.compile_in(&p.value, None, &[], Some(hooks))?,
                })
            })
            .collect()
    }

    /// The end `id` of the edge of `insert` written at `edge`: its node pattern is the one of
    /// the clause nearest to the edge pattern (each occurrence of the node in the clause, the
    /// pattern of a new node included).
    fn insert_end(&self, insert: &BoundInsert, id: BindingId, edge: Span) -> InsertEnd {
        let binding = self.bound.binding(id);
        let created = insert
            .nodes
            .iter()
            .filter(|n| n.binding == id)
            .map(|n| n.span);
        let occurrences = binding
            .into_iter()
            .flat_map(|b| b.occurrences.iter().copied())
            .filter(|o| o.start >= insert.span.start && o.end <= insert.span.end);
        let distance = |o: &Span| {
            if o.end <= edge.start {
                edge.start - o.end
            } else {
                o.start.saturating_sub(edge.end)
            }
        };
        let span = created
            .chain(occurrences)
            .min_by_key(distance)
            .unwrap_or(edge);
        InsertEnd {
            id,
            name: binding
                .and_then(|b| b.name.as_ref())
                .map(|n| CompactString::from(n.name.as_str())),
            span,
        }
    }

    /// Lowers a `[OPTIONAL] CALL { }` at `site` (stage 2d, design mechanism 6): its body onto
    /// the child of `flat_map()`, from `site` (the body starts on the incoming row: at its
    /// current element, reading the imports where they are), then the row label `#c<k>`
    /// (emitted only when read later); `OPTIONAL CALL` is `optional(__.flat_map(__.<body>)
    /// .as("#c<k>"))`, the row label inside, so a row the body gives no record keeps going and
    /// reads its returned names `NULL` (absent label). Returns the site after it: the body's
    /// record is the current object (its columns read `Binding::Column`); after an
    /// `OPTIONAL CALL` nothing (every read through a label).
    #[inline(never)]
    fn call<S: GraphStorage>(
        &self,
        call: &'q CallStage,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        let Some(Segment::Call(bound_call)) = self.bound.segments.get(call.segment) else {
            return Err(self.unlowered());
        };
        if let Some(procedure) = &bound_call.procedure {
            return self.call_query(procedure.index, call, bound_call, site, instrs);
        }
        let mut body = Vec::new();
        self.composite(
            &call.plan,
            &bound_call.body,
            Start::At(site),
            false,
            &mut body,
        )?;
        if bound_call.unit() {
            // A unit subquery (stage 3a, design W3): the body (ending in `discard()`) runs per
            // row, and the row passes on unchanged: `optional(__.<body>.discard())`, also for
            // `OPTIONAL CALL`.
            instrs.push(Instr::Optional(body));
            return Ok(site);
        }
        if call.optional {
            instrs.push(Instr::Optional(vec![
                Instr::Call(body),
                Instr::RowLabel(call.segment),
            ]));
            Ok(Site::default())
        } else {
            instrs.push(Instr::Call(body));
            instrs.push(Instr::RowLabel(call.segment));
            Ok(Site::row(call.segment))
        }
    }

    /// Lowers a call of a saved query (stage 3h, the [`ResolvedCall`] `index`) at `site`:
    /// `gql:call_query("folder/name")` with the callee lowered onto its child from one fresh
    /// row, then the row label `#c<k>` (emitted only when read later), as for a `CALL { }`;
    /// `OPTIONAL CALL` inside `optional()`; a callee without `RETURN` inside `optional()` too,
    /// the step emitting nothing, so each incoming row passes on once.
    #[inline(never)]
    fn call_query<S: GraphStorage>(
        &self,
        index: usize,
        call: &'q CallStage,
        bound_call: &BoundCall,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        let Some(resolved) = self.calls.get(index) else {
            return Err(self.unlowered());
        };
        let Some(callee) = resolved.callee.as_deref() else {
            // Resolved without its catalog (`Resolver::deferred`, the analysis of a saved
            // query's own writes on a scratch graph, never run): the call adds no step.
            if resolved.unit || bound_call.unit() {
                return Ok(site);
            }
            return Ok(if call.optional {
                Site::default()
            } else {
                Site::row(call.segment)
            });
        };
        let lowered = Lowering::new(&callee.text, &callee.bound, &callee.plan, &callee.params)
            .with_calls(&callee.calls)
            .run::<S>(Start::At(Site::default()))?;
        let instr = Instr::CallQuery(Box::new(CallQuery {
            name: CompactString::new(&resolved.name),
            path: CompactString::new(&resolved.path),
            callee: lowered,
            outputs: resolved.outputs.clone(),
            unit: resolved.unit,
        }));
        if resolved.unit || bound_call.unit() {
            instrs.push(Instr::Optional(vec![instr]));
            return Ok(site);
        }
        if call.optional {
            instrs.push(Instr::Optional(vec![instr, Instr::RowLabel(call.segment)]));
            Ok(Site::default())
        } else {
            instrs.push(instr);
            instrs.push(Instr::RowLabel(call.segment));
            Ok(Site::row(call.segment))
        }
    }

    /// Lowers the match pipeline `ops` of one segment, starting at `site`; returns the site
    /// after it.
    fn ops<S: GraphStorage>(
        &self,
        ops: &[Op],
        mut site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        for (at, op) in ops.iter().enumerate() {
            match op {
                Op::Scan(scan) => {
                    instrs.push(Instr::Scan);
                    if let Some((id, slot)) = self.scan_id(scan) {
                        instrs.push(Instr::HasId(id, slot));
                    } else if let Some(ids) = self.scan_ids(scan) {
                        instrs.push(Instr::HasIds(ids));
                    }
                    let (labels, steps, exists) =
                        self.element(scan.binding, &scan.filters, Vec::new())?;
                    if let Some(labels) = labels {
                        instrs.push(Instr::HasLabel(labels));
                    }
                    instrs.extend(steps);
                    instrs.push(Instr::Label(scan.binding));
                    instrs.extend(exists);
                    site = Site::on(scan.binding);
                }
                Op::Filter(ids) => {
                    for &id in ids {
                        self.conjunct(id, site, instrs)?;
                    }
                }
                Op::Expand(expand) => {
                    if !expand.from_current {
                        self.move_to(expand.from, site, instrs)?;
                    }
                    let zero_only = expand.quantifier.is_some_and(|q| q.max == Some(0));
                    // `{0}` matches only the zero-length path: no step, the far node is the
                    // node the walk starts from (its filters and label run on it).
                    if !zero_only {
                        let mut hop = self.hop(expand)?;
                        if let Some(search) = hop.search.as_mut() {
                            self.check_search_hop(&hop.steps, search.search)?;
                            if expand.to_bound {
                                search.target = Some((expand.to, site));
                            }
                        }
                        instrs.push(Instr::Hop(hop));
                    }
                    // Cypher's empty interval `*2..1` (P0 U7): no path matches, no row passes.
                    if expand.quantifier.is_some_and(|q| q.empty) {
                        instrs.push(Instr::Discard);
                    }
                    // After a quantified edge every traverser carries its own edges' labels,
                    // so a merge point there would never merge.
                    if let Some(next) = next_hop(ops, at)
                        && expand.quantifier.is_none()
                    {
                        instrs.push(Instr::Merge {
                            direction: next.direction,
                            labels: self.edge_labels(next),
                        });
                    }
                    if !expand.to_bound {
                        let (labels, steps, exists) =
                            self.element(expand.to, &expand.to_filters, Vec::new())?;
                        if let Some(labels) = labels {
                            instrs.push(Instr::HasLabel(labels));
                        }
                        instrs.extend(steps);
                        instrs.push(Instr::Label(expand.to));
                        instrs.extend(exists);
                    }
                    site = Site::on(expand.to);
                }
                Op::Group(group) => site = self.group(group, site, instrs)?,
                Op::Join { binding } => {
                    instrs.push(self.same(*binding)?);
                    if self.is_column(*binding) {
                        // A column binding has no label of its own; a path variable reads it
                        // through one set here (emitted only then).
                        instrs.push(Instr::Label(*binding));
                    }
                    site = Site::on(*binding);
                }
                Op::Resume(resume) => {
                    if !resume.from_current && site.current != Some(resume.binding) {
                        self.move_to(resume.binding, site, instrs)?;
                    }
                    site = Site::on(resume.binding);
                }
                Op::Lookup(lookup) => {
                    let lookup_instr = self.lookup(lookup, site)?;
                    instrs.push(lookup_instr);
                    let scan = &lookup.scan;
                    let (labels, steps, exists) =
                        self.element(scan.binding, &scan.filters, Vec::new())?;
                    if let Some(labels) = labels {
                        instrs.push(Instr::HasLabel(labels));
                    }
                    instrs.extend(steps);
                    instrs.push(Instr::Label(scan.binding));
                    instrs.extend(exists);
                    site = Site::on(scan.binding);
                }
                Op::Anchor(scan) => return Err(self.anchor_not_yet(scan.binding)),
            }
        }
        Ok(site)
    }

    /// The id of a scan's `element_id(n) = e` equality when `e` is a string constant or a
    /// string `$parameter` (its value bound now, its name the template's slot): the scan
    /// becomes a point lookup. Any other value keeps the plain scan with the conjunct's
    /// `gql:filter` (GQL `=`).
    fn scan_id(&self, scan: &super::plan::Scan) -> Option<(String, Option<CompactString>)> {
        let key = self
            .bound
            .binding(scan.binding)
            .and_then(|b| b.key.as_deref());
        scan.filters
            .residual
            .iter()
            .chain(&scan.filters.pushed)
            .filter_map(|&c| self.bound.conjuncts.get(c))
            .find_map(|conjunct| {
                let (by, value) = super::plan::lookup_form(conjunct, scan.binding, key)?;
                if by != LookupBy::Id {
                    return None;
                }
                match &value.kind {
                    ExprKind::Literal(Literal::String(id)) => Some((id.clone(), None)),
                    ExprKind::Parameter(name) => {
                        let id = match parameter(self.params, name) {
                            Some(ElementProperty::String(id)) => Some(id.to_string()),
                            _ => None,
                        };
                        slots::test(name, slots::Test::IsString(id.is_some()));
                        id.map(|id| (id, Some(CompactString::from(name.as_str()))))
                    }
                    _ => None,
                }
            })
    }

    /// The ids of a scan's `element_id(n) IN e` conjunct when `e` is a list of string constants
    /// or a `$parameter` holding a list of strings: the scan becomes a point lookup of those
    /// ids (distinct, in order; other items never equal an element id). `None` for another
    /// value, and when no string is left (the scan and the conjunct's `gql:filter` answer).
    /// A parameter's list is read exactly, so a template is kept for that value only.
    fn scan_ids(&self, scan: &super::plan::Scan) -> Option<Vec<String>> {
        let key = self
            .bound
            .binding(scan.binding)
            .and_then(|b| b.key.as_deref());
        scan.filters
            .residual
            .iter()
            .chain(&scan.filters.pushed)
            .filter_map(|&c| self.bound.conjuncts.get(c))
            .find_map(|conjunct| {
                let value = super::plan::id_in_form(conjunct, scan.binding, key)?;
                let mut ids: Vec<String> = Vec::new();
                let mut add = |id: &str| {
                    if !ids.iter().any(|i| i == id) {
                        ids.push(id.to_string());
                    }
                };
                match &value.kind {
                    ExprKind::List(items) => {
                        for item in items {
                            match &item.kind {
                                ExprKind::Literal(Literal::String(id)) => add(id),
                                ExprKind::Literal(_) => {}
                                _ => return None,
                            }
                        }
                    }
                    ExprKind::Parameter(name) => {
                        let value = parameter(self.params, name)?;
                        slots::exact(name, value);
                        let ElementProperty::Array(items) = value else {
                            return None;
                        };
                        for item in items {
                            if let ElementProperty::String(id) = item {
                                add(id);
                            }
                        }
                    }
                    _ => return None,
                }
                (!ids.is_empty()).then_some(ids)
            })
    }

    /// The `gql:lookup` of `lookup` (design M3), its value read at `site` (the row before it).
    fn lookup<S: GraphStorage>(
        &self,
        lookup: &Lookup,
        site: Site,
    ) -> Result<Instr<S>, TraverserError> {
        let binding = self.bound.binding(lookup.scan.binding);
        let name = binding
            .and_then(|b| b.name.as_ref())
            .map_or("", |n| n.name.as_str());
        let labels = lookup.scan.scan_labels.clone().unwrap_or_default();
        let pattern = if labels.is_empty() {
            format!("({name})")
        } else {
            format!("({name}:{})", labels.join("|"))
        };
        let equality = self
            .bound
            .conjuncts
            .get(lookup.conjunct)
            .and_then(|c| self.query.get(c.span.start..c.span.end))
            .unwrap_or_default()
            .to_string();
        let key = match &lookup.by {
            LookupBy::Id => GqlLookupKey::Id,
            LookupBy::Index(key) => GqlLookupKey::Property(CompactString::from(key.as_str())),
        };
        Ok(Instr::Lookup {
            lookup: GqlLookup {
                pattern,
                equality,
                value: self.compile(&lookup.value, None, &[])?,
                key,
                labels,
                indexed: lookup.indexed,
                any_label: lookup.any_label,
            },
            site,
        })
    }

    /// Moves from `site` to node `id` bound earlier: `select(label)` for a pattern binding,
    /// `gql:bind` for a materializing `WITH` column binding (read from its row).
    fn move_to<S: GraphStorage>(
        &self,
        id: BindingId,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<(), TraverserError> {
        let Some(binding) = self.bound.binding(id) else {
            return Err(self.unlowered());
        };
        if binding.column.is_none() {
            instrs.push(Instr::Select(id));
            return Ok(());
        }
        instrs.push(self.bind(id, site)?);
        // A path variable reads the element through a label set here (emitted only then).
        instrs.push(Instr::Label(id));
        Ok(())
    }

    /// `gql:bind`: moves to the element binding `id` holds, read at `site` (a materializing
    /// `WITH` column binding, or a binding an aggregating projection's column holds,
    /// [`Site::ordered`]).
    fn bind<S: GraphStorage>(&self, id: BindingId, site: Site) -> Result<Instr<S>, TraverserError> {
        let Some(binding) = self.bound.binding(id) else {
            return Err(self.unlowered());
        };
        let kind = match binding.kind {
            BindingKind::Node => ElementKind::Vertex,
            BindingKind::Edge => ElementKind::Edge,
            BindingKind::Path | BindingKind::Value => return Err(self.unlowered()),
        };
        let name = binding
            .name
            .as_ref()
            .map(|n| n.name.as_str())
            .or(binding.key.as_deref())
            .unwrap_or_default();
        // A checked value reports its wrong kind under its first occurrence as an element.
        let check = binding
            .checked
            .then(|| binding.occurrences.get(1).or(binding.occurrences.first()))
            .flatten()
            .map(|span| {
                Arc::new(GqlBindCheck {
                    query: Arc::from(self.query),
                    span: span.start..span.end,
                })
            });
        Ok(Instr::Bind {
            id,
            site,
            name: CompactString::from(name),
            kind,
            check,
        })
    }

    /// The check that the current element is the one bound earlier to `id` (a join).
    fn same<S: GraphStorage>(&self, id: BindingId) -> Result<Instr<S>, TraverserError> {
        if self.is_column(id) {
            self.row_check(id, BinaryOp::Eq)
        } else {
            Ok(Instr::Same(id))
        }
    }

    /// The check that the current edge differs from the edge bound earlier to `id` (trail).
    fn differs<S: GraphStorage>(&self, id: BindingId) -> Result<Instr<S>, TraverserError> {
        if self.is_column(id) {
            self.row_check(id, BinaryOp::Ne)
        } else {
            Ok(Instr::Differs(id))
        }
    }

    /// Whether `id` is a materializing `WITH` column binding (no path label of its own).
    fn is_column(&self, id: BindingId) -> bool {
        self.bound.binding(id).is_some_and(|b| b.column.is_some())
    }

    /// `current <op> var` over the extra slot of [`Instr::RowCheck`], for column binding `id`.
    fn row_check<S: GraphStorage>(
        &self,
        id: BindingId,
        op: BinaryOp,
    ) -> Result<Instr<S>, TraverserError> {
        let Some(binding) = self.bound.binding(id) else {
            return Err(self.unlowered());
        };
        let (Some(key), Some(&span)) = (binding.key.clone(), binding.occurrences.last()) else {
            return Err(self.unlowered());
        };
        let variable = |name: String| Expr {
            kind: ExprKind::Variable(Identifier { name, span }),
            span,
        };
        let expr = Expr {
            kind: ExprKind::Binary {
                op,
                left: Box::new(variable(String::new())),
                right: Box::new(variable(key)),
            },
            span,
        };
        let extra = self.bound.bindings.len();
        Ok(Instr::RowCheck(
            self.compile(&expr, Some(extra), &[])?,
            Site::default(),
        ))
    }

    /// Lowers a materializing `WITH` (decision C2) at `site`: its result pipeline, its `WHERE`
    /// on the new row, the row label (emitted only when read later). Returns the row's site.
    fn materialize<S: GraphStorage>(
        &self,
        m: &Materialize,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        let Some(Segment::With(with)) = self.bound.segments.get(m.segment) else {
            return Err(self.unlowered());
        };
        let row_labelled = self.pipeline(
            &m.result,
            &with.columns,
            &with.order_by,
            (site, m.segment),
            false,
            instrs,
        )?;
        let row = Site::row(m.segment);
        for &c in &m.filters {
            self.conjunct(c, row, instrs)?;
        }
        if !row_labelled {
            instrs.push(Instr::RowLabel(m.segment));
        }
        Ok(row)
    }

    /// Lowers a `FOR` / `UNWIND` at `site`: `gql:for` over its list (read at `site`), then the
    /// row label (emitted only when read later). Returns the row's site: the item (or the
    /// record `{x, i}`) is the current object.
    fn for_stage<S: GraphStorage>(
        &self,
        f: &ForStage,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        let Some(Segment::For(bound_for)) = self.bound.segments.get(f.segment) else {
            return Err(self.unlowered());
        };
        let name = |id: BindingId| {
            self.bound
                .binding(id)
                .and_then(|b| b.name.as_ref())
                .map(|n| CompactString::from(n.name.as_str()))
                .unwrap_or_default()
        };
        let hooks = Hooks::default();
        let list = self.compile_in(&bound_for.list, None, &[], Some(&hooks))?;
        let subqueries = self.bodies(hooks, site)?;
        let ordinal = bound_for.ordinal.map(|(kind, id)| GqlOrdinal {
            name: name(id),
            kind,
        });
        instrs.push(Instr::For {
            list,
            site,
            variable: name(bound_for.variable),
            ordinal,
            subqueries,
        });
        instrs.push(Instr::RowLabel(f.segment));
        Ok(Site::row(f.segment))
    }

    /// The error of a plan part the lowering does not emit (the binder refuses those queries
    /// with their own messages first, so this is a guard only).
    fn unlowered(&self) -> TraverserError {
        GqlErrorBuilder::new(
            GqlErrorKind::NotYet,
            0..self.query.len(),
            "this query form is not yet supported in this version",
        )
        .alternative(
            "write the query as MATCH patterns with WHERE and RETURN, or chain Gremlin steps \
             after gql()",
        )
        .into_error(self.query)
    }

    /// The error of the phase 2 anchor (a mid-traversal `gql()`), which stage 1a never plans.
    fn anchor_not_yet(&self, id: BindingId) -> TraverserError {
        let span = self
            .bound
            .binding(id)
            .and_then(|b| b.occurrences.first().copied())
            .map_or(0..0, |s| s.start..s.end);
        GqlErrorBuilder::new(
            GqlErrorKind::NotYet,
            span,
            "gql() cannot continue a traversal yet",
        )
        .alternative(start_with_gql(self.query))
        .into_error(self.query)
    }

    /// The label factors and conjuncts of element `id` where it is bound: the first factor that
    /// is a label disjunction (the scan's `has_label`, folded into `v(labels: ..)` by the
    /// optimizer, or the labels of an edge's adjacency step), then the steps on the element: the
    /// other label disjunctions as `has_label`, the pushed conjuncts as `has(k, P..)`, `checks`
    /// (join and trail checks), the other label factors and the residual conjuncts as
    /// `gql:filter`; apart from them the residual conjuncts holding a subquery and the fast-path
    /// `EXISTS` children (the caller emits them after the element's `as()`).
    fn element<S: GraphStorage>(
        &self,
        id: BindingId,
        filters: &ElementFilters,
        checks: Vec<Instr<S>>,
    ) -> Result<ElementSteps<S>, TraverserError> {
        let mut instrs = Vec::new();
        let labels = self
            .bound
            .binding(id)
            .map(|b| b.labels.as_slice())
            .unwrap_or_default();
        let factors = and_factors(labels);
        let first_factor = factors.iter().position(|f| label_disjuncts(f).is_some());
        let first = first_factor
            .and_then(|at| factors.get(at))
            .and_then(|f| label_disjuncts(f));
        let mut label_filters = Vec::new();
        for (at, factor) in factors.iter().enumerate() {
            if Some(at) == first_factor {
                continue;
            }
            match label_disjuncts(factor) {
                Some(labels) => instrs.push(Instr::HasLabel(labels)),
                None => label_filters.push(*factor),
            }
        }
        let mut residual = filters.residual.clone();
        for &c in &filters.pushed {
            match self.pushed(c)? {
                Some((key, predicate, slot)) => instrs.push(Instr::Has(key, predicate, slot)),
                None => residual.push(c),
            }
        }
        residual.sort_unstable();
        // A residual holding a subquery (the hook) runs after the element's `as()` too: its
        // body may read the element through its label (a later body clause resuming at it, a
        // path variable for it), and it runs after the plain residuals (design E11).
        let (hooked, residual): (Vec<usize>, Vec<usize>) = residual.into_iter().partition(|&c| {
            self.bound
                .conjuncts
                .get(c)
                .is_some_and(|conjunct| SubqueryUse::of(conjunct) != SubqueryUse::None)
        });
        instrs.extend(checks);
        for factor in label_filters {
            let condition = self.compile(&is_labeled(factor), Some(id.0), &[])?;
            instrs.push(Instr::Filter {
                condition,
                site: Site::on(id),
                subqueries: Vec::new(),
            });
        }
        for c in residual {
            self.conjunct(c, Site::on(id), &mut instrs)?;
        }
        // The conjuncts holding a subquery last (design E11), after the element's `as()`: the
        // hooked ones, then the fast-path `EXISTS` children.
        let mut exists = Vec::new();
        for c in hooked {
            self.conjunct(c, Site::on(id), &mut exists)?;
        }
        for &c in &filters.exists {
            self.conjunct(c, Site::on(id), &mut exists)?;
        }
        Ok((first, instrs, exists))
    }

    /// Refuses what a path search cannot run on its edges (issue #41): a condition on the edge
    /// holding a subquery, or any step but label factors, pushed `has()` and `gql:filter`s
    /// reading the edge alone (the binder already refused conditions reading more).
    fn check_search_hop<S: GraphStorage>(
        &self,
        steps: &[Instr<S>],
        search: PathSearch,
    ) -> Result<(), TraverserError> {
        let runnable = steps.iter().all(|instr| match instr {
            Instr::HasLabel(_) | Instr::Has(..) | Instr::Trail(_) | Instr::Label(_) => true,
            Instr::Filter { subqueries, .. } => subqueries.is_empty(),
            _ => false,
        });
        if runnable {
            return Ok(());
        }
        let span = search.span.start..search.span.end;
        Err(GqlErrorBuilder::new(
            GqlErrorKind::NotYet,
            span,
            "a shortest path search whose edge condition holds a subquery is not yet supported \
             in this version",
        )
        .alternative(
            "keep the edge's conditions to its own labels and properties, as in \
             -[e:knows WHERE e.weight > 0.5]->+",
        )
        .into_error(self.query))
    }

    /// The hop of an expansion: the edge's labels, filters, join and trail checks (Phase 0 Q3,
    /// Q8) and its `as()` placeholder (none for an edge bound earlier, which is checked against
    /// its label instead).
    fn hop<S: GraphStorage>(&self, expand: &Expand) -> Result<Hop<S>, TraverserError> {
        let id = expand.edge;
        let mut checks = Vec::new();
        if expand.edge_join {
            if expand.quantifier.is_some() {
                // The binder refuses a group variable bound again; a guard only.
                return Err(self.unlowered());
            }
            checks.push(self.same(id)?);
        }
        // Trail (plan mechanism 5): a quantified edge checks its own earlier iterations and
        // every earlier edge of the clause with `gql:trail` (before its own `as()`, so it
        // compares with the earlier occurrences only); a single edge checks an earlier group
        // variable with `gql:trail` and an earlier single edge with `where(P.neq(..))`.
        let mut every = Vec::new();
        if expand.quantifier.is_some() {
            every.push(id);
        }
        for &other in &expand.trail {
            if expand.quantifier.is_some() || self.is_group(other) || self.is_conditional(other) {
                every.push(other);
            } else {
                checks.push(self.differs(other)?);
            }
        }
        if !every.is_empty() {
            checks.push(Instr::Trail(every));
        }
        let (labels, mut steps, exists) = if expand.edge_join {
            (None, checks, Vec::new())
        } else {
            self.element(id, &expand.edge_filters, checks)?
        };
        // An edge joined to a column binding has no label of its own: a path variable reads it
        // through one set here (emitted only then).
        if !expand.edge_join || self.is_column(id) {
            steps.push(Instr::Label(id));
        }
        steps.extend(exists);
        Ok(Hop {
            from: Some(expand.from),
            direction: expand.direction,
            labels,
            steps,
            quantifier: expand.quantifier,
            inner: expand.quantifier.map(|_| id),
            search: expand
                .quantifier
                .and_then(|q| q.search)
                .map(|search| HopSearch {
                    search,
                    target: None,
                }),
        })
    }

    /// Fuses each run of hops at the top of the query whose trail checks are its only reason
    /// to label anything into one [`Instr::Chain`] (`gql:chain`, issue #38): the run walks
    /// with its edges on a stack instead of the traversers' paths, so no traverser is built
    /// per intermediate vertex and the matches leave it as plain derived traversers.
    ///
    /// A run is [`MIN_CHAIN_HOPS`] or more consecutive single hops (no quantifier, a
    /// direction, at most [`MAX_CHAIN_HOPS`]) with at least one trail check between them, each
    /// node between two of them unlabelled and without a filter (`Hop, Merge, Label(n), Hop,
    /// ..`), each hop's edge steps nothing but its unset or trail-only label and
    /// `where(P.neq(..))` checks against edges of the same run. When the join back to the run's
    /// first node follows (a cycle, `where(P.eq("a"))`), the step emits only the matches that
    /// close it (`cycle`) and replaces the join too. Exact conditions on what it hides (the edges and the
    /// inner nodes), [`Self::hides_nothing_read`]. Not in a writing query, nor inside
    /// `OPTIONAL MATCH`, subquery, `CALL` or loop bodies (they keep the lowering's own form).
    fn fuse_chains<S: GraphStorage>(
        &self,
        instrs: &mut Vec<Instr<S>>,
        labels: &[CompactString],
        labelled: &[bool],
        columns: &[Option<ColumnRef>],
        ordered: &[Vec<Option<BindingId>>],
    ) {
        let mut at = 0;
        while at < instrs.len() {
            let Some(run) = self.chain_at(instrs, at, labels, labelled) else {
                at += 1;
                continue;
            };
            let ChainRun {
                end,
                hops,
                closed,
                hidden,
            } = run;
            let original: Vec<Instr<S>> = instrs.splice(at..end, std::iter::empty()).collect();
            instrs.insert(
                at,
                Instr::Chain {
                    hops,
                    closed,
                    original,
                },
            );
            if !self.hides_nothing_read(instrs, &hidden, columns, ordered) {
                // Something else reads a hidden binding: put the hops back as lowered.
                if let Some(Instr::Chain { original, .. }) = instrs.get_mut(at) {
                    let original = std::mem::take(original);
                    let len = original.len();
                    instrs.splice(at..=at, original);
                    at += len;
                    continue;
                }
            }
            at += 1;
        }
    }

    /// The run of hops starting at `instrs[at]` that [`Self::fuse_chains`] may fuse, if any.
    fn chain_at<S: GraphStorage>(
        &self,
        instrs: &[Instr<S>],
        at: usize,
        labels: &[CompactString],
        labelled: &[bool],
    ) -> Option<ChainRun> {
        let is_labelled = |id: BindingId| labelled.get(id.0).copied().unwrap_or(false);
        let mut hops: Vec<GqlChainHop> = Vec::new();
        let mut edges: Vec<BindingId> = Vec::new();
        let mut nodes: Vec<BindingId> = Vec::new();
        let mut first_from = None;
        let mut end = at;
        let mut i = at;
        while let Some(Instr::Hop(hop)) = instrs.get(i) {
            if hops.len() == MAX_CHAIN_HOPS
                || hop.quantifier.is_some()
                || hop.inner.is_some()
                || hop.from.is_none()
            {
                break;
            }
            let outgoing = match hop.direction {
                EdgeDirection::Right => true,
                EdgeDirection::Left => false,
                EdgeDirection::Any => break,
            };
            let mut edge = None;
            let mut distinct_from = Vec::new();
            let mut plain = true;
            for step in &hop.steps {
                match step {
                    Instr::Label(id) if edge.is_none() => edge = Some(*id),
                    Instr::Differs(other) => match edges.iter().position(|e| e == other) {
                        Some(index) => distinct_from.push(index),
                        None => plain = false,
                    },
                    _ => plain = false,
                }
            }
            let Some(edge) = edge.filter(|_| plain) else {
                break;
            };
            let on_edge = hop.steps.iter().any(|step| match step {
                Instr::Label(id) => is_labelled(*id),
                _ => true,
            });
            let path_label = is_labelled(edge)
                .then(|| labels.get(edge.0).cloned())
                .flatten()
                .map(|label| Arc::<[CompactString]>::from(vec![label]));
            if hops.is_empty() {
                first_from = hop.from;
            }
            hops.push(GqlChainHop {
                outgoing,
                labels: hop.labels.clone(),
                distinct_from,
                path_edge: on_edge.then_some(path_label),
            });
            edges.push(edge);
            end = i + 1;
            // The next hop of the run: after the merge point and the unlabelled node reached,
            // with nothing on that node.
            match (instrs.get(i + 1), instrs.get(i + 2), instrs.get(i + 3)) {
                (Some(Instr::Merge { .. }), Some(Instr::Label(node)), Some(Instr::Hop(_)))
                    if !is_labelled(*node) =>
                {
                    nodes.push(*node);
                    i += 3;
                }
                _ => break,
            }
        }
        // Inner nodes are those before the last hop accepted.
        nodes.truncate(hops.len().saturating_sub(1));
        if hops.len() < MIN_CHAIN_HOPS || hops.iter().all(|hop| hop.distinct_from.is_empty()) {
            return None;
        }
        // The join closing a cycle back to the run's first node: the step emits only the
        // matches whose last vertex is the vertex it started from, which is that node (the
        // first hop starts at the current element, `from`), so the join is redundant and goes.
        let closed = match (instrs.get(end), first_from) {
            (Some(Instr::Same(id)), Some(from)) if *id == from => {
                end += 1;
                true
            }
            _ => false,
        };
        // Exact conditions from the plan: an edge needs a label only for the run's own trail
        // checks, an inner node none at all, and neither is read by any expression or filter.
        let hidden_ok = edges.iter().all(|&e| {
            let l = self.plan.labelling.get(e.0).copied().unwrap_or_default();
            Labelling { trail: false, ..l } == Labelling::default() && self.unread(e)
        }) && nodes.iter().all(|&n| {
            self.plan.labelling.get(n.0).copied().unwrap_or_default() == Labelling::default()
                && self.unread(n)
        });
        if !hidden_ok {
            return None;
        }
        let hidden = edges.into_iter().chain(nodes).collect();
        Some(ChainRun {
            end,
            hops,
            closed,
            hidden,
        })
    }

    /// Whether binding `id` is a single-occurrence node or edge of the query's own pattern that
    /// no expression reads (no conjunct of its own, never read away from its position, not a
    /// group, column or subquery local).
    fn unread(&self, id: BindingId) -> bool {
        self.bound.binding(id).is_some_and(|b| {
            matches!(b.kind, BindingKind::Node | BindingKind::Edge)
                && !b.read
                && !b.group
                && b.column.is_none()
                && b.subquery.is_none()
                && b.predicates.is_empty()
                && b.occurrences.len() == 1
        })
    }

    /// Whether nothing outside the fused runs of `instrs` refers to the `hidden` bindings: no
    /// trail check, join, step label, `select()` or bind of one, and no expression reading one
    /// (the reads the labelling pass records, recomputed from scratch).
    fn hides_nothing_read<S: GraphStorage>(
        &self,
        instrs: &[Instr<S>],
        hidden: &[BindingId],
        columns: &[Option<ColumnRef>],
        ordered: &[Vec<Option<BindingId>>],
    ) -> bool {
        if mentions(instrs, hidden) {
            return false;
        }
        let mut labelled = vec![false; self.bound.bindings.len()];
        let mut rows = vec![false; self.bound.segments.len() + self.linears.len()];
        let mut marks = Marks {
            columns,
            ordered,
            labelled: &mut labelled,
            rows: &mut rows,
        };
        mark_reads_outside_chains(instrs, &mut marks);
        hidden
            .iter()
            .all(|id| !labelled.get(id.0).copied().unwrap_or(false))
    }

    /// Whether `id` is a group variable (the edge of a quantified edge, a variable of a
    /// quantified parenthesized path pattern's body).
    fn is_group(&self, id: BindingId) -> bool {
        self.bound.binding(id).is_some_and(|b| b.group)
    }

    /// Whether `id` is a conditional singleton (see [`Lowering::conditional`]).
    fn is_conditional(&self, id: BindingId) -> bool {
        self.conditional.get(id.0).copied().unwrap_or(false)
    }

    /// Lowers a parenthesized path pattern (stage 2e, [`Op::Group`]) at `site`: back to `from`
    /// when the walk does not continue from the current element, then the body
    /// ([`Self::group_body`]) once without a quantifier, as `repeat(__.<body>)` with the
    /// modulators of a quantified edge otherwise (`?` is `{0,1}`: `emit().repeat(B).times(1)`;
    /// `{0}` no step, the far node is the near one), then the outer node `to` with its filters
    /// and `as()` (a join follows when it was bound earlier). No merge point: every iteration
    /// labels its edges, so traversers never merge there. Returns the site after it.
    #[inline(never)]
    fn group<S: GraphStorage>(
        &self,
        group: &GroupExpand,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<Site, TraverserError> {
        if !group.from_current {
            self.move_to(group.from, site, instrs)?;
        }
        let zero_only = group.quantifier.is_some_and(|q| q.max == Some(0));
        if !zero_only {
            let body = self.group_body(group)?;
            match group.quantifier {
                None => instrs.extend(body),
                Some(quantifier) => instrs.push(Instr::Repeat { body, quantifier }),
            }
        }
        if !group.to_bound {
            let (labels, steps, exists) = self.element(group.to, &group.to_filters, Vec::new())?;
            if let Some(labels) = labels {
                instrs.push(Instr::HasLabel(labels));
            }
            instrs.extend(steps);
            instrs.push(Instr::Label(group.to));
            instrs.extend(exists);
        }
        Ok(Site::on(group.to))
    }

    /// One iteration of a parenthesized path pattern's body, in walk order from the current
    /// element (design item 9): the body conditions over no element, `first`'s label factors,
    /// filters and `as()`; per hop the edge in its 1a form with its trail check before its
    /// `as()` (`gql:trail` of its own label and of every other edge it must differ from when
    /// the body repeats, or against a group variable or a conditional singleton; else
    /// `where(P.neq(..))`), the node reached with its filters and `as()`, then the body
    /// conditions whose last element in walk order is bound there (`gql:filter`, reading this
    /// iteration's elements: [`Site::body`]).
    fn group_body<S: GraphStorage>(
        &self,
        group: &GroupExpand,
    ) -> Result<Vec<Instr<S>>, TraverserError> {
        let repeats = group.quantifier.is_some() && !group.conditional;
        let mut body = Vec::new();
        for &c in &group.first_conjuncts {
            self.conjunct(c, Site::in_body(group.first), &mut body)?;
        }
        let (labels, steps, exists) =
            self.element(group.first, &group.first_filters, Vec::new())?;
        if let Some(labels) = labels {
            body.push(Instr::HasLabel(labels));
        }
        body.extend(steps);
        body.push(Instr::Label(group.first));
        body.extend(exists);
        for hop in &group.hops {
            let mut checks = Vec::new();
            let mut every = Vec::new();
            if repeats {
                every.push(hop.edge);
            }
            for &other in &hop.trail {
                if self.is_column(other) {
                    checks.push(self.differs(other)?);
                } else if repeats || self.is_group(other) || self.is_conditional(other) {
                    every.push(other);
                } else {
                    checks.push(self.differs(other)?);
                }
            }
            if !every.is_empty() {
                checks.push(Instr::Trail(every));
            }
            let (labels, mut steps, exists) = self.element(hop.edge, &hop.edge_filters, checks)?;
            steps.push(Instr::Label(hop.edge));
            steps.extend(exists);
            body.push(Instr::Hop(Hop {
                from: None,
                direction: hop.direction,
                labels,
                steps,
                quantifier: None,
                inner: None,
                search: None,
            }));
            let (labels, steps, exists) = self.element(hop.to, &hop.to_filters, Vec::new())?;
            if let Some(labels) = labels {
                body.push(Instr::HasLabel(labels));
            }
            body.extend(steps);
            body.push(Instr::Label(hop.to));
            body.extend(exists);
            for &c in &hop.filters {
                self.conjunct(c, Site::in_body(hop.to), &mut body)?;
            }
        }
        Ok(body)
    }

    /// The adjacency labels of an expansion's edge (the first label disjunction factor), as
    /// [`Self::hop`] emits them.
    fn edge_labels(&self, expand: &Expand) -> Option<Vec<String>> {
        if expand.edge_join {
            return None;
        }
        let labels = self.bound.binding(expand.edge)?.labels.as_slice();
        and_factors(labels).into_iter().find_map(label_disjuncts)
    }

    /// `gql:filter` of conjunct `c` at `site` (skipped when it is constantly TRUE).
    fn conjunct<S: GraphStorage>(
        &self,
        c: usize,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<(), TraverserError> {
        let Some(conjunct) = self.bound.conjuncts.get(c) else {
            return Ok(());
        };
        if let Predicate::Expr(expr) = &conjunct.predicate
            && let Some((span, negated)) = exists_conjunct(expr)
        {
            return self.exists(span, negated, site, instrs);
        }
        let (expr, this) = self.condition(conjunct);
        let hooks = Hooks::default();
        let condition: RowExpr<S> = self.compile_in(&expr, this, &[], Some(&hooks))?;
        // A condition must be able to be a boolean (`WHERE (n)`, `WHERE 1`; stage 3f).
        check_condition(&expr, &self.scope(this, &[], None))
            .map_err(|error| eval_error(self.query, error))?;
        if matches!(
            condition.as_const(),
            Some(Value::Scalar(ElementProperty::Boolean(true)))
        ) {
            return Ok(());
        }
        let subqueries = self.bodies(hooks, site)?;
        instrs.push(Instr::Filter {
            condition,
            site,
            subqueries,
        });
        Ok(())
    }

    /// The child of a top-level `[NOT] EXISTS` conjunct whose subquery is written at `span`,
    /// run at `site` (design M2, the 2b fast path): the body's plan for the host's current
    /// element, lowered from `site` like a later segment (its start `Op::Resume` from the
    /// current element needs no step, a start at another import is `select()` / `gql:bind`, an
    /// unanchored component a child-leading `v()`), without merge points (a `lazy_barrier()`
    /// would defeat the short circuit).
    fn exists<S: GraphStorage>(
        &self,
        span: Span,
        negated: bool,
        site: Site,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<(), TraverserError> {
        let Some(k) = self.bound.subquery_at(span) else {
            return Err(self.unlowered());
        };
        let body = self.body(k, span, site)?;
        instrs.push(Instr::Exists { negated, body });
        Ok(())
    }

    /// The body of subquery `k` (written at `span`) run at `site`: its plan for the site's
    /// current element lowered from the site, without merge points of its match pipeline (a
    /// `lazy_barrier()` would defeat the short circuit); counted against
    /// [`MAX_LOWERED_SUBQUERIES`]. A whole-query body (stage 2d) is lowered like a `CALL` body
    /// ([`Self::composite`] from `site`). What closes it follows the kind: nothing for
    /// `EXISTS` (the host tests for a result), `count()` for `COUNT { }`, the `|` part of a
    /// pattern comprehension (`gql:value(expr)` where the body ends), the one returned column
    /// of `COLLECT { }` (`gql:value(column)` on the body's `RETURN` record).
    #[inline(never)]
    fn body<S: GraphStorage>(
        &self,
        k: usize,
        span: Span,
        site: Site,
    ) -> Result<Vec<Instr<S>>, TraverserError> {
        let (Some(body_plan), Some(sub)) = (
            self.plan.subquery_plan(self.bound, k, site.current),
            self.bound.subqueries.get(k),
        ) else {
            return Err(self.unlowered());
        };
        let lowered = self.children.get().saturating_add(1);
        if lowered > MAX_LOWERED_SUBQUERIES {
            return Err(self.too_many_children(span));
        }
        self.children.set(lowered);
        let mut body = Vec::new();
        let end = match (&body_plan.query, sub.query.as_deref()) {
            (Some(plan), Some(query)) => {
                self.composite(plan, query, Start::At(site), false, &mut body)?;
                None
            }
            (None, None) => Some(self.ops(&body_plan.ops, site, &mut body)?),
            _ => return Err(self.unlowered()),
        };
        body.retain(|instr| !matches!(instr, Instr::Merge { .. }));
        match (sub.kind, end, &sub.map, sub.query.as_deref()) {
            (SubqueryKind::Exists, ..) => {}
            (SubqueryKind::Count, ..) => body.push(Instr::Count),
            // A pattern comprehension ends with its `|` part, evaluated where the body ends.
            (SubqueryKind::Collect, Some(end), Some(map), None) => {
                let hooks = Hooks::default();
                let expr: RowExpr<S> = self.compile_in(map, None, &[], Some(&hooks))?;
                let subqueries = self.bodies(hooks, end)?;
                body.push(Instr::Value {
                    expr,
                    site: end,
                    subqueries,
                });
            }
            // `COLLECT { .. RETURN x }`: the one column of the `RETURN` record (the binder
            // checks there is exactly one; every operand of a `UNION` returns the same name).
            (SubqueryKind::Collect, None, None, Some(query)) => {
                let Some(column) = query.last().first.columns.first() else {
                    return Err(self.unlowered());
                };
                let written = column.expr.span;
                let read = Expr {
                    kind: ExprKind::Variable(Identifier {
                        name: String::new(),
                        span: written,
                    }),
                    span: written,
                };
                body.push(Instr::Collect(self.compile(&read, Some(0), &[])?));
            }
            (SubqueryKind::Collect, ..) => return Err(self.unlowered()),
        }
        Ok(body)
    }

    /// The error of a query that lowers more than [`MAX_LOWERED_SUBQUERIES`] subquery bodies.
    fn too_many_children(&self, span: Span) -> TraverserError {
        GqlErrorBuilder::new(
            GqlErrorKind::Limit,
            span.start..span.end,
            format!(
                "the query runs more than {MAX_LOWERED_SUBQUERIES} subquery bodies once its LET \
                 variables are substituted (each place that reads a LET holding EXISTS or a \
                 pattern comprehension runs its own copy), COUNT {{ }} and COLLECT {{ }} \
                 included"
            ),
        )
        .alternative(
            "write the EXISTS or the pattern comprehension where it is used instead of in a LET \
             that is read many times (the same holds for COUNT { } and COLLECT { }), or join \
             the patterns into fewer subqueries; a CALL (a) { .. } body is not copied: it runs \
             once per row, and later clauses read its columns, as in MATCH (p) CALL (p) { \
             OPTIONAL MATCH (p)-->(f) RETURN count(f) AS n } FILTER n > 0 RETURN p, n",
        )
        .topic(GqlHelpTopic::Subquery)
        .into_error(self.query)
    }

    /// The condition of a conjunct as an expression; an inline property `{k: v}` becomes
    /// `var.k = v` (over the reserved name when the element is anonymous).
    fn condition(&self, conjunct: &Conjunct) -> (Expr, Option<usize>) {
        match &conjunct.predicate {
            Predicate::Expr(expr) => (expr.clone(), None),
            Predicate::Property {
                binding,
                key,
                value,
            } => {
                let name = self
                    .names
                    .get(binding.0)
                    .cloned()
                    .flatten()
                    .unwrap_or_default();
                let this = name.is_empty().then_some(binding.0);
                let span = conjunct.span;
                let target = Expr {
                    kind: ExprKind::Variable(Identifier { name, span }),
                    span,
                };
                let property = Expr {
                    kind: ExprKind::Property {
                        target: Box::new(target),
                        key: key.clone(),
                    },
                    span,
                };
                let expr = Expr {
                    kind: ExprKind::Binary {
                        op: BinaryOp::Eq,
                        left: Box::new(property),
                        right: Box::new(value.clone()),
                    },
                    span,
                };
                (expr, this)
            }
        }
    }

    /// The `has(key, P)` of pushed conjunct `c` (with the template's slot when the operand is
    /// a `$parameter`); `None` when a parameter's value does not fit the form (the conjunct
    /// then stays in `gql:filter`).
    #[allow(clippy::type_complexity)]
    fn pushed(
        &self,
        c: usize,
    ) -> Result<Option<(String, P<PValue>, Option<PushSlot>)>, TraverserError> {
        let Some(Pushdown { key, op, operand }) =
            self.plan.pushdown.get(c).and_then(Option::as_ref)
        else {
            return Ok(None);
        };
        let predicate = match (op, operand) {
            (PushOp::NotNull, _) => Some(P::Neq(PValue::Null)),
            (PushOp::In, PushOperand::List(items)) => items
                .iter()
                .map(literal_pvalue)
                .collect::<Option<Vec<_>>>()
                .map(P::WithIn),
            (op, PushOperand::Value(literal)) => {
                literal_pvalue(literal).and_then(|v| single(*op, v))
            }
            (op, PushOperand::Parameter { name, .. }) => {
                let predicate =
                    parameter(self.params, name).and_then(|value| pushed_predicate(*op, value));
                slots::test(
                    name,
                    slots::Test::Pushable {
                        op: *op,
                        fits: predicate.is_some(),
                    },
                );
                return Ok(predicate.map(|p| {
                    let slot = PushSlot {
                        name: CompactString::from(name.as_str()),
                        op: *op,
                    };
                    (key.clone(), p, Some(slot))
                }));
            }
            (_, PushOperand::None | PushOperand::List(_)) => None,
        };
        Ok(predicate.map(|p| (key.clone(), p, None)))
    }

    /// A result pipeline (`RETURN`, or a materializing `WITH`) of `columns` at `site`; `result`
    /// is its index (the `WITH` segment, `segments.len()` for `RETURN`). Returns whether it
    /// already set its row label: an aggregating pipeline sets it before its `ORDER BY`
    /// (read only when a key or a body reads a column after leaving the row,
    /// [`Site::ordered`]).
    fn pipeline<S: GraphStorage>(
        &self,
        ops: &[ResultOp],
        columns: &[Column],
        order_by: &[SortKey],
        (site, result): (Site, usize),
        returning: bool,
        instrs: &mut Vec<Instr<S>>,
    ) -> Result<bool, TraverserError> {
        let n = self.bound.bindings.len();
        let aggregated = ops.contains(&ResultOp::Aggregate);
        let mut row_labelled = false;
        // Issue #39: without an aggregation, `DISTINCT` or `ORDER BY` the row projection maps
        // one row to one row, so `OFFSET` / `LIMIT` slice the same rows before it: they follow
        // the pattern directly, where they bound a leading scan (`v(labels: ["L"]) [stops
        // after k]`), which then stops early, and only the kept rows are projected.
        let slice_first = !ops.iter().any(|op| {
            matches!(
                op,
                ResultOp::Aggregate | ResultOp::Distinct | ResultOp::Order
            )
        });
        let is_slice = |op: &&ResultOp| matches!(op, ResultOp::Offset(_) | ResultOp::Limit(_));
        // Perf wave 3 E1 (provisional decision 2026-12-03): `ORDER BY .. [OFFSET n] LIMIT k`
        // without an aggregation or `DISTINCT` sorts the pattern rows, keys read from the
        // pattern variables, and projects only the rows the slice keeps (the sort is a bounded
        // top-k, the `top_k` rule), as the slice above does without `ORDER BY`.
        // Only the `RETURN` (`result` past the segments): a materializing `WITH` keeps its plan.
        // A key holding a subquery keeps the plan that projects first (its body is lowered for
        // the row map there).
        let sort_first = (result >= self.bound.segments.len())
            .then(|| self.sort_first(ops, order_by, columns))
            .flatten()
            .filter(|exprs| {
                let hooks = Hooks::default();
                exprs.iter().all(|expr| {
                    self.compile_in::<S>(expr, None, &[], Some(&hooks)).is_ok()
                        && hooks.borrow().is_empty()
                })
            });
        let ordered: Vec<&ResultOp> = if slice_first {
            ops.iter()
                .filter(is_slice)
                .chain(ops.iter().filter(|op| !is_slice(op)))
                .collect()
        } else if sort_first.is_some() {
            ops.iter()
                .filter(|op| !matches!(op, ResultOp::Project))
                .chain(ops.iter().filter(|op| matches!(op, ResultOp::Project)))
                .collect()
        } else {
            ops.iter().collect()
        };
        for op in ordered {
            match op {
                ResultOp::Project => {
                    let hooks = Hooks::default();
                    let mut compiled = Vec::with_capacity(columns.len());
                    for column in columns {
                        compiled.push(GqlColumn {
                            name: CompactString::from(column.name.as_str()),
                            expr: self.compile_in(&column.expr, None, &[], Some(&hooks))?,
                        });
                    }
                    instrs.push(Instr::Project {
                        columns: compiled,
                        site,
                        subqueries: self.bodies(hooks, site)?,
                        returning,
                    });
                }
                ResultOp::Aggregate => {
                    let hooks = Hooks::default();
                    let Aggregating { outputs, calls } = compile_aggregating(
                        columns.iter().map(|c| &c.expr),
                        &self.scope(None, &[], Some(&hooks)),
                    )
                    .map_err(|error| eval_error(self.query, error))?;
                    // Every column counts the rows (issue #20): the row of a `count()` in its
                    // place, used when the emission finds a whole-pattern count.
                    let counting = if counts_rows(columns) {
                        let mut compiled = Vec::with_capacity(columns.len());
                        for column in columns {
                            let count = Expr {
                                kind: ExprKind::Variable(Identifier {
                                    name: String::new(),
                                    span: column.written,
                                }),
                                span: column.written,
                            };
                            compiled.push(GqlColumn {
                                name: CompactString::from(column.name.as_str()),
                                expr: self.compile(&count, Some(n), &[])?,
                            });
                        }
                        Some(compiled)
                    } else {
                        None
                    };
                    let columns = columns
                        .iter()
                        .zip(outputs)
                        .map(|(column, expr)| GqlAggregateColumn {
                            name: CompactString::from(column.name.as_str()),
                            expr,
                            key: !column.aggregate,
                        })
                        .collect();
                    instrs.push(Instr::Aggregate {
                        columns,
                        calls,
                        site,
                        subqueries: self.bodies(hooks, site)?,
                        returning,
                        counting,
                    });
                }
                ResultOp::Distinct => instrs.push(Instr::Distinct),
                ResultOp::Order if sort_first.is_some() => {
                    // Before the projection: the keys read the pattern variables at the
                    // pipeline's site, as its columns do.
                    let hooks = Hooks::default();
                    let mut keys = Vec::with_capacity(order_by.len());
                    for (key, expr) in order_by.iter().zip(sort_first.iter().flatten()) {
                        keys.push(GqlSortKey {
                            expr: self.compile_in(expr, None, &[], Some(&hooks))?,
                            descending: key.direction == SortDirection::Desc,
                        });
                    }
                    instrs.push(Instr::Order {
                        keys,
                        columns: 0,
                        site,
                        subqueries: self.bodies(hooks, site)?,
                    });
                }
                ResultOp::Order => {
                    let hooks = Hooks::default();
                    let mut keys = Vec::with_capacity(order_by.len());
                    for key in order_by {
                        let expr = match key.column {
                            Some(i) => {
                                let reference = Expr {
                                    kind: ExprKind::Variable(Identifier {
                                        name: String::new(),
                                        span: key.expr.span,
                                    }),
                                    span: key.expr.span,
                                };
                                self.compile(&reference, Some(n + i), &[])?
                            }
                            None => self.sort_key(key, columns, n, &hooks)?,
                        };
                        keys.push(GqlSortKey {
                            expr,
                            descending: key.direction == SortDirection::Desc,
                        });
                    }
                    // The keys run on the row map: no current element; after an aggregation the
                    // bindings its columns hold are read from them (`Site::ordered`).
                    let site = if aggregated {
                        Site::ordered(result)
                    } else {
                        Site::default()
                    };
                    let mut subqueries = self.bodies(hooks, site)?;
                    if aggregated {
                        for body in &mut subqueries {
                            self.in_order(body, result)?;
                        }
                        instrs.push(Instr::RowLabel(result));
                        row_labelled = true;
                    }
                    instrs.push(Instr::Order {
                        keys,
                        columns: columns.len(),
                        site,
                        subqueries,
                    });
                }
                ResultOp::Offset(count) => instrs.push(Instr::Skip(self.count(count, "OFFSET")?)),
                ResultOp::Limit(count) => instrs.push(Instr::Limit(self.count(count, "LIMIT")?)),
            }
        }
        Ok(row_labelled)
    }

    /// The sort keys of a `RETURN` pipeline that sorts before its projection (see
    /// [`Self::pipeline`]), as expressions over the pattern variables; `None` when it projects
    /// first. It sorts first when its operations are the projection, `ORDER BY`, then only
    /// `OFFSET` / `LIMIT` with at least one `LIMIT` (no aggregation, no `DISTINCT`), and every
    /// key reads no column: a key naming no alias as written, or a key that is exactly an alias
    /// of a bare variable or of a property of one (`RETURN p.age AS age ORDER BY age`: the
    /// key reads `p.age`, the same value, never failing). A key computing over an alias
    /// (`ORDER BY age + 1`) reads the column after the projection, as before.
    fn sort_first<'k>(
        &self,
        ops: &[ResultOp],
        order_by: &'k [SortKey],
        columns: &'k [Column],
    ) -> Option<Vec<&'k Expr>> {
        let project = ops.iter().position(|op| matches!(op, ResultOp::Project))?;
        let order = ops.iter().position(|op| matches!(op, ResultOp::Order))?;
        let tail = ops.get(order + 1..)?;
        let slices_only = tail
            .iter()
            .all(|op| matches!(op, ResultOp::Offset(_) | ResultOp::Limit(_)));
        let limited = tail.iter().any(|op| matches!(op, ResultOp::Limit(_)));
        if project + 1 != order || project != 0 || !slices_only || !limited {
            return None;
        }
        order_by
            .iter()
            .map(|key| {
                if key.aliases.is_empty() {
                    return Some(&key.expr);
                }
                match (key.column, key.aliases.as_slice()) {
                    (Some(column), [alias]) if *alias == column => columns
                        .get(column)
                        .filter(|c| !c.aggregate && reads_one_value(&c.expr))
                        .map(|c| &c.expr),
                    _ => None,
                }
            })
            .collect()
    }

    /// Marks every site of `body` (a subquery body an `ORDER BY` key of the aggregating result
    /// pipeline `result` holds) with [`Site::ordered`], and reads the bindings that pipeline's
    /// columns hold from their columns instead of their path labels, which the aggregation
    /// dropped: `select()` becomes `gql:bind`, a join or trail check by label a row check.
    fn in_order<S: GraphStorage>(
        &self,
        body: &mut [Instr<S>],
        result: usize,
    ) -> Result<(), TraverserError> {
        let away = Site {
            ordered: Some(result),
            ..Site::default()
        };
        let held = |id: BindingId| self.ordered_column(result, id).is_some();
        for instr in body.iter_mut() {
            match instr {
                Instr::Filter {
                    site, subqueries, ..
                }
                | Instr::Project {
                    site, subqueries, ..
                }
                | Instr::For {
                    site, subqueries, ..
                }
                | Instr::Aggregate {
                    site, subqueries, ..
                }
                | Instr::Order {
                    site, subqueries, ..
                }
                | Instr::Value {
                    site, subqueries, ..
                }
                | Instr::InsertNode {
                    site, subqueries, ..
                }
                | Instr::InsertEdge {
                    site, subqueries, ..
                }
                | Instr::Set {
                    site, subqueries, ..
                }
                | Instr::Delete {
                    site, subqueries, ..
                } => {
                    site.ordered = Some(result);
                    for nested in subqueries.iter_mut() {
                        self.in_order(nested, result)?;
                    }
                }
                Instr::Lookup { site, .. }
                | Instr::Bind { site, .. }
                | Instr::Remove { site, .. }
                | Instr::RowCheck(_, site) => site.ordered = Some(result),
                Instr::Upsert(upsert) => {
                    upsert.site.ordered = Some(result);
                    upsert.record.ordered = Some(result);
                    self.in_order(&mut upsert.matcher, result)?;
                    self.in_order(&mut upsert.creator, result)?;
                    for nested in upsert.subqueries.iter_mut() {
                        self.in_order(nested, result)?;
                    }
                }
                Instr::Hop(hop) => self.in_order(&mut hop.steps, result)?,
                Instr::Chain { original, .. } => self.in_order(original, result)?,
                Instr::Optional(part)
                | Instr::Exists { body: part, .. }
                | Instr::Call(part)
                | Instr::Repeat { body: part, .. } => {
                    self.in_order(part, result)?;
                }
                Instr::Union(operands) => {
                    for operand in operands.iter_mut() {
                        self.in_order(operand, result)?;
                    }
                }
                Instr::Select(id) if held(*id) => *instr = self.bind(*id, away)?,
                Instr::Same(id) if held(*id) => {
                    *instr = self.row_check(*id, BinaryOp::Eq)?;
                    self.in_order(std::slice::from_mut(instr), result)?;
                }
                Instr::Differs(id) if held(*id) => {
                    *instr = self.row_check(*id, BinaryOp::Ne)?;
                    self.in_order(std::slice::from_mut(instr), result)?;
                }
                Instr::Scan
                | Instr::Unit
                | Instr::CallQuery(_)
                | Instr::HasLabel(_)
                | Instr::HasId(..)
                | Instr::HasIds(..)
                | Instr::Has(..)
                | Instr::Label(_)
                | Instr::RowLabel(_)
                | Instr::Distinct
                | Instr::Skip(_)
                | Instr::Limit(_)
                | Instr::Select(_)
                | Instr::Same(_)
                | Instr::Differs(_)
                | Instr::Trail(_)
                | Instr::PartLabel(_)
                | Instr::Merge { .. }
                | Instr::Count
                | Instr::CountRow { .. }
                | Instr::Collect(_)
                | Instr::Discard => {}
            }
        }
        Ok(())
    }

    /// The column of the aggregating result pipeline `result` that holds binding `id` (see
    /// [`Site::ordered`]).
    fn ordered_column(&self, result: usize, id: BindingId) -> Option<usize> {
        let columns = match self.bound.segments.get(result) {
            Some(Segment::With(with)) => &with.columns,
            Some(_) => return None,
            None => self.return_columns(result)?,
        };
        columns.iter().position(|c| c.variable == Some(id))
    }

    /// The column variables of each result pipeline ([`Lowered::ordered`]).
    fn ordered_tables(&self) -> Vec<Vec<Option<BindingId>>> {
        self.bound
            .segments
            .iter()
            .map(|segment| match segment {
                Segment::With(with) => with.columns.iter().map(|c| c.variable).collect(),
                Segment::Match(_)
                | Segment::Optional(_)
                | Segment::For(_)
                | Segment::Call(_)
                | Segment::Rows(_)
                | Segment::Write(_) => Vec::new(),
            })
            .chain(
                self.linears
                    .iter()
                    .map(|l| l.columns.iter().map(|c| c.variable).collect()),
            )
            .collect()
    }

    /// An `ORDER BY` key that is not a whole column. An identifier the key names as a column
    /// alias reads the column (slot `n + column`); every other variable is a binding, also one
    /// whose key equals an alias (a substituted `LET` / `WITH` name standing for a variable,
    /// T2 note): the binder's alias references are the identifiers of
    /// [`SortKey::aliases`] written inside the key, which are renamed to names no binding has.
    fn sort_key<S: GraphStorage>(
        &self,
        key: &SortKey,
        columns: &[Column],
        n: usize,
        hooks: &Hooks,
    ) -> Result<RowExpr<S>, TraverserError> {
        if key.aliases.is_empty() {
            return self.compile_in(&key.expr, None, &[], Some(hooks));
        }
        let mut renames: Vec<(&str, String)> = Vec::with_capacity(key.aliases.len());
        let mut aliases: Vec<(String, usize)> = Vec::with_capacity(key.aliases.len());
        for &i in &key.aliases {
            let Some(column) = columns.get(i) else {
                continue;
            };
            let mut reserved = format!("\u{0}{i}");
            while self
                .names
                .iter()
                .any(|n| n.as_deref() == Some(reserved.as_str()))
            {
                reserved.insert(0, '\u{0}');
            }
            renames.push((column.name.as_str(), reserved.clone()));
            aliases.push((reserved, n + i));
        }
        let mut expr = key.expr.clone();
        rename_aliases(&mut expr, key.span, &renames);
        self.compile_in(&expr, None, &aliases, Some(hooks))
    }

    /// The value of `OFFSET` / `LIMIT`: a literal (also a constant expression, evaluated by
    /// the binder), or a parameter whose value must be a non-negative integer (GQLSTATUS
    /// `22G02` negative, `22G03` not an integer). Parameters are bound here, when the query is
    /// compiled: a deliberate deviation from the TCK's run-time error (3f.P0 U8,
    /// `book/src/gql/semantics.md` "Parameters are bound when the query is compiled").
    fn count(&self, count: &Count, keyword: &str) -> Result<usize, TraverserError> {
        let (name, span) = match count {
            Count::Literal(n) => return Ok(usize::try_from(*n).unwrap_or(usize::MAX)),
            Count::Parameter { name, span } => (name, span),
        };
        let refused = |code: &'static str, what: &str| {
            GqlErrorBuilder::new(
                GqlErrorKind::Semantic,
                span.start..span.end,
                format!("{keyword} must be a non-negative integer, but ${name} is {what}"),
            )
            .gqlstatus(code)
            .alternative(format!(
                "give ${name} a value such as 10, as in g.gql({}, #{{{}: 10}})",
                crate::value::literal::rhai_string(self.query),
                rhai_map_key(name)
            ))
            .into_error(self.query)
        };
        let given = parameter(self.params, name);
        if let Some(value) = given {
            slots::exact(name, value);
        }
        match given.map(|v| v.clone().into_logical()) {
            Some(ElementProperty::Number(number)) => match number.as_i64() {
                Some(value) => match u64::try_from(value) {
                    Ok(value) => Ok(usize::try_from(value).unwrap_or(usize::MAX)),
                    Err(_) => Err(refused("22G02", "negative")),
                },
                None => Err(refused("22G03", "a float")),
            },
            Some(ElementProperty::Null) | None => Err(refused("22G03", "null")),
            Some(_) => Err(refused("22G03", "not a number")),
        }
    }

    /// Which bindings need `as()` (module docs): a reason of the plan other than `read`, or a
    /// read away from the current element; and which materializing `WITH` rows need their row
    /// label: the plan says so, or a step reads a column after the row was left.
    fn labelled<S: GraphStorage>(
        &self,
        instrs: &[Instr<S>],
        columns: &[Option<ColumnRef>],
        ordered: &[Vec<Option<BindingId>>],
    ) -> (Vec<bool>, Vec<bool>) {
        let n = self.bound.bindings.len();
        let mut labelled: Vec<bool> = self
            .plan
            .labelling
            .iter()
            .map(|l| {
                l.join
                    || l.trail
                    || l.branch
                    || l.resume
                    || l.optional
                    || l.group
                    || l.path
                    || l.body
            })
            .collect();
        labelled.resize(n, false);
        // One more per `RETURN` row (`Site::ordered`).
        let mut rows = vec![false; self.bound.segments.len() + self.linears.len()];
        for stage in self.pipelines().into_iter().flat_map(|p| &p.stages) {
            let (segment, labelled) = match stage {
                Stage::Materialize(m) => (m.segment, m.labelled),
                Stage::For(f) => (f.segment, f.labelled),
                Stage::Call(c) => (c.segment, c.labelled),
                Stage::Rows(r) => (r.segment, r.labelled),
                Stage::Write(w) => (w.segment, w.labelled),
                Stage::Match { .. } | Stage::Optional { .. } => continue,
            };
            if labelled && let Some(flag) = rows.get_mut(segment) {
                *flag = true;
            }
        }
        mark_reads(
            instrs,
            &mut Marks {
                columns,
                ordered,
                labelled: &mut labelled,
                rows: &mut rows,
            },
        );
        (labelled, rows)
    }

    /// How each group variable is read ([`GroupRead`]), the part label of each
    /// `OPTIONAL MATCH` segment that needs one, and the anchor of each segment (`None`: none
    /// needed). A group or path variable of an `OPTIONAL MATCH` part that is read anywhere is
    /// anchored: on the part's witness node (labelled for it), or, when the part binds no new
    /// node (`OPTIONAL MATCH (a)-[e]->{0,2}(a)`), on the part label `#o<k>` set at the end of
    /// the part. Without the anchor a part not matched (`NULL`) and a zero-length match (`[]`)
    /// would read alike, and a path over elements bound before the part would read as matched.
    fn groups(&self, labels: &[CompactString], labelled: &mut [bool]) -> GroupTables {
        let mut part_labels = vec![CompactString::default(); self.bound.segments.len()];
        let mut anchors: Vec<Option<CompactString>> = vec![None; self.bound.segments.len()];
        let pipelines = self.pipelines();
        for stage in pipelines.iter().flat_map(|p| &p.stages) {
            let Stage::Optional {
                segment, witness, ..
            } = stage
            else {
                continue;
            };
            let read = self.bound.bindings.iter().any(|b| {
                (b.group || b.kind == BindingKind::Path)
                    && b.segment == *segment
                    && self.plan.labelling.get(b.id.0).is_some_and(|l| l.read)
            });
            if !read {
                continue;
            }
            let anchor = match witness {
                Some(w) => {
                    if let Some(flag) = labelled.get_mut(w.0) {
                        *flag = true;
                    }
                    labels.get(w.0).cloned()
                }
                None => {
                    let mut label = format!("#o{segment}");
                    while labels.iter().any(|l| l.as_str() == label) {
                        label.insert(0, '#');
                    }
                    let label = CompactString::from(label);
                    if let Some(slot) = part_labels.get_mut(*segment) {
                        *slot = label.clone();
                    }
                    Some(label)
                }
            };
            if let Some(slot) = anchors.get_mut(*segment) {
                *slot = anchor;
            }
        }
        let mut reversed = vec![false; self.bound.bindings.len()];
        let stage_ops = pipelines.iter().flat_map(|p| {
            std::iter::once(p.ops.as_slice()).chain(p.stages.iter().filter_map(
                |stage| match stage {
                    Stage::Match { ops, .. } | Stage::Optional { ops, .. } => Some(ops.as_slice()),
                    Stage::Materialize(_)
                    | Stage::For(_)
                    | Stage::Call(_)
                    | Stage::Rows(_)
                    | Stage::Write(_) => None,
                },
            ))
        });
        for op in stage_ops.flatten() {
            if let Op::Expand(e) = op
                && e.quantifier.is_some_and(|q| !q.single)
                && let Some(flag) = reversed.get_mut(e.edge.0)
            {
                *flag = e.reversed;
            }
            // Every variable of a parenthesized path pattern's body: its iterations were walked
            // from the node after the pattern (stage 2e).
            if let Op::Group(g) = op {
                let body =
                    std::iter::once(g.first).chain(g.hops.iter().flat_map(|h| [h.edge, h.to]));
                for id in body {
                    if let Some(flag) = reversed.get_mut(id.0) {
                        *flag = g.reversed;
                    }
                }
            }
        }
        let groups = self
            .bound
            .bindings
            .iter()
            .map(|b| {
                b.group.then(|| GroupRead {
                    segment: b.segment,
                    anchor: anchors.get(b.segment).cloned().flatten(),
                    reversed: reversed.get(b.id.0).copied().unwrap_or(false),
                })
            })
            .collect();
        GroupTables {
            groups,
            part_labels,
            anchors,
            reversed,
        }
    }

    /// The inner label of each group variable a read path variable passes through
    /// (`#gv<id>`, more `#` in front while it collides with a binding's label); empty for the
    /// others. The planner marks every element of a read path's pattern ([`Labelling::path`]).
    ///
    /// [`Labelling::path`]: super::plan::Labelling
    fn inner_labels(&self, labels: &[CompactString]) -> Vec<CompactString> {
        self.bound
            .bindings
            .iter()
            .map(|b| {
                let path = self.plan.labelling.get(b.id.0).is_some_and(|l| l.path);
                if !(b.group && path) {
                    return CompactString::default();
                }
                let mut label = format!("#gv{}", b.id.0);
                while labels.iter().any(|l| l.as_str() == label) {
                    label.insert(0, '#');
                }
                CompactString::from(label)
            })
            .collect()
    }

    /// How each path variable is assembled ([`PathRead`]): its pattern's nodes and edges in
    /// text order, a quantified edge as a group part (reversed when walked from its far end),
    /// anchored like a group variable when it is bound in an `OPTIONAL MATCH` part.
    fn paths(
        &self,
        labels: &[CompactString],
        inner_labels: &[CompactString],
        reversed: &[bool],
        anchors: &[Option<CompactString>],
    ) -> Vec<Option<PathRead>> {
        let mut paths: Vec<Option<PathRead>> = vec![None; self.bound.bindings.len()];
        let label = |id: BindingId| labels.get(id.0).cloned().unwrap_or_default();
        let walked_back = |id: BindingId| reversed.get(id.0).copied().unwrap_or(false);
        let step_parts = |parts: &mut Vec<PathPart>, steps: &[BoundStep]| {
            for step in steps {
                if step.quantifier.is_some_and(|q| !q.single) {
                    parts.push(PathPart::Group {
                        edges: label(step.edge),
                        vertices: inner_labels.get(step.edge.0).cloned().unwrap_or_default(),
                        reversed: walked_back(step.edge),
                    });
                } else {
                    parts.push(PathPart::Element(label(step.edge)));
                }
                parts.push(PathPart::Element(label(step.node)));
            }
        };
        for path in self.bound.matches.iter().flat_map(|m| &m.paths) {
            let Some(variable) = path.variable else {
                continue;
            };
            let Some(binding) = self.bound.binding(variable) else {
                continue;
            };
            let mut parts = Vec::with_capacity(2 * path.steps.len() + 1 + 3 * path.groups.len());
            parts.push(PathPart::Element(label(path.start)));
            step_parts(&mut parts, &path.steps);
            // A parenthesized path pattern (stage 2e): its iterations from the labels of its
            // body's elements after the first node (which is the node before it, merge rule),
            // then the node after it (the last iteration's last node).
            for group in &path.groups {
                let body = &group.group;
                parts.push(PathPart::Body {
                    labels: body
                        .steps
                        .iter()
                        .flat_map(|s| [label(s.edge), label(s.node)])
                        .collect(),
                    reversed: walked_back(body.start),
                });
                parts.push(PathPart::Element(label(group.node)));
                step_parts(&mut parts, &group.steps);
            }
            if let Some(slot) = paths.get_mut(variable.0) {
                *slot = Some(PathRead {
                    segment: binding.segment,
                    parts,
                    anchor: anchors.get(binding.segment).cloned().flatten(),
                });
            }
        }
        paths
    }

    /// Per binding: the path variable of a `MERGE` as its create child assembles it (see
    /// [`Lowered::created_paths`]): the labels of the pattern's elements in path order.
    fn created_paths(&self, labels: &[CompactString]) -> Vec<Option<Vec<PathPart>>> {
        let mut paths = vec![None; self.bound.bindings.len()];
        for segment in &self.bound.segments {
            let Segment::Write(write) = segment else {
                continue;
            };
            let BoundWrite::Merge(merge) = &**write else {
                continue;
            };
            let Some(slot) = merge.path.and_then(|p| paths.get_mut(p.0)) else {
                continue;
            };
            *slot = Some(
                merge
                    .elements
                    .iter()
                    .map(|id| PathPart::Element(labels.get(id.0).cloned().unwrap_or_default()))
                    .collect(),
            );
        }
        paths
    }

    /// The path label of each binding: its key (the variable name, or `#<id>` for a name bound
    /// again after a `WITH` dropped it, decision C14); an anonymous binding `#<id>`
    /// (no plain identifier starts with `#`), with more `#` in front while it collides with a
    /// back-quoted variable name.
    fn labels(&self) -> Vec<CompactString> {
        self.names
            .iter()
            .enumerate()
            .map(|(id, name)| match name {
                Some(name) => CompactString::from(name.as_str()),
                None => {
                    let mut label = format!("#{id}");
                    while self
                        .names
                        .iter()
                        .any(|n| n.as_deref() == Some(label.as_str()))
                    {
                        label.insert(0, '#');
                    }
                    CompactString::from(label)
                }
            })
            .collect()
    }

    /// The row label of each materializing `WITH` segment, `#w<k>`, of each `FOR` with an
    /// ordinal, `#f<k>`, of each `CALL`, `#c<k>`, and of each [`Stage::Rows`], `#n<k>` (more
    /// `#` in front while it collides with a binding's label); of a `FOR` without an ordinal
    /// its item's own label (the row is the item); empty for the other segments.
    fn row_labels(&self, labels: &[CompactString]) -> Vec<CompactString> {
        self.bound
            .segments
            .iter()
            .enumerate()
            .map(|(k, segment)| {
                let kind = match segment {
                    Segment::For(f) if f.ordinal.is_none() => {
                        return labels.get(f.variable.0).cloned().unwrap_or_default();
                    }
                    Segment::With(_) => 'w',
                    Segment::For(_) => 'f',
                    Segment::Call(_) => 'c',
                    Segment::Rows(_) => 'n',
                    Segment::Write(write) if matches!(**write, BoundWrite::Merge(_)) => 'm',
                    Segment::Match(_) | Segment::Optional(_) | Segment::Write(_) => {
                        return CompactString::default();
                    }
                };
                let mut label = format!("#{kind}{k}");
                while labels.iter().any(|l| l.as_str() == label) {
                    label.insert(0, '#');
                }
                CompactString::from(label)
            })
            .chain((0..self.linears.len()).map(|p| {
                // `#r` for the first linear query (the query when it is linear), `#r<p>` for the
                // others (stage 2d).
                let mut label = if p == 0 {
                    String::from("#r")
                } else {
                    format!("#r{p}")
                };
                while labels.iter().any(|l| l.as_str() == label) {
                    label.insert(0, '#');
                }
                CompactString::from(label)
            }))
            .collect()
    }
}

/// Every linear query of `bound` ([`Lowering::linears`]): the top-level ones in text order,
/// then those of each `CALL` body and `MERGE` match child (every `Segment::Call`, nested ones
/// included, since their segments are in the one table), then those of whole-query subquery
/// bodies.
/// Whether `expr` reads one stored value as it is: a bare variable or a property of one (an
/// `ORDER BY` alias of it can be read before the projection, [`Lowering::sort_first`]).
fn reads_one_value(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Variable(_) => true,
        ExprKind::Property { target, .. } => matches!(target.kind, ExprKind::Variable(_)),
        _ => false,
    }
}

fn linears(bound: &BoundQuery) -> Vec<&BoundLinear> {
    let calls = bound.segments.iter().filter_map(|segment| match segment {
        Segment::Call(call) => Some(&*call.body),
        Segment::Write(write) => match &**write {
            BoundWrite::Merge(merge) => Some(&*merge.body),
            BoundWrite::Insert(_)
            | BoundWrite::Set(_)
            | BoundWrite::Remove(_)
            | BoundWrite::Delete(_) => None,
        },
        Segment::Match(_)
        | Segment::Optional(_)
        | Segment::With(_)
        | Segment::For(_)
        | Segment::Rows(_) => None,
    });
    let bodies = bound.subqueries.iter().filter_map(|s| s.query.as_deref());
    std::iter::once(&bound.body)
        .chain(calls)
        .chain(bodies)
        .flat_map(BoundComposite::linears)
        .collect()
}

/// Per binding of `bound`: a variable of a parenthesized path pattern's body quantified by `?`
/// ([`Lowering::conditional`]).
fn conditional_bindings(bound: &BoundQuery) -> Vec<bool> {
    let mut conditional = vec![false; bound.bindings.len()];
    let groups = bound
        .matches
        .iter()
        .flat_map(|m| &m.paths)
        .flat_map(|path| &path.groups)
        .filter(|g| g.group.conditional);
    for group in groups {
        let body = std::iter::once(group.group.start)
            .chain(group.group.steps.iter().flat_map(|s| [s.edge, s.node]));
        for id in body {
            if let Some(flag) = conditional.get_mut(id.0) {
                *flag = true;
            }
        }
    }
    conditional
}

/// `this IS LABELED <factor>` over the reserved name.
fn is_labeled(factor: &LabelExpr) -> Expr {
    let span: Span = factor.span;
    Expr {
        kind: ExprKind::IsLabeled {
            operand: Box::new(Expr {
                kind: ExprKind::Variable(Identifier {
                    name: String::new(),
                    span,
                }),
                span,
            }),
            labels: factor.clone(),
            negated: false,
        },
        span,
    }
}

/// The predicate of a single-operand form.
fn single(op: PushOp, value: PValue) -> Option<P<PValue>> {
    let text = matches!(value, PValue::String(_));
    Some(match op {
        PushOp::Eq => P::Eq(value),
        PushOp::Lt => P::Lt(value),
        PushOp::Le => P::Lte(value),
        PushOp::Gt => P::Gt(value),
        PushOp::Ge => P::Gte(value),
        PushOp::StartsWith if text => P::StartingWith(value),
        PushOp::EndsWith if text => P::EndingWith(value),
        PushOp::Contains if text => P::Containing(value),
        // An invalid pattern stays in `gql:filter`, whose compilation reports it (2201B).
        PushOp::Regex => match &value {
            PValue::String(pattern) => P::Regex(TextRegex::whole_string(pattern).ok()?),
            _ => return None,
        },
        PushOp::StartsWith | PushOp::EndsWith | PushOp::Contains | PushOp::In | PushOp::NotNull => {
            return None;
        }
    })
}

/// A pushable literal: a string, a number (never `NaN`) or a boolean.
fn literal_pvalue(literal: &Literal) -> Option<PValue> {
    match literal {
        Literal::Null => None,
        Literal::Bool(flag) => Some(PValue::Boolean(*flag)),
        Literal::Integer(value) => Some(PValue::Number(Number::from_i64(*value))),
        Literal::Float(value) if value.is_nan() => None,
        Literal::Float(value) => Some(PValue::Number(Number::from_f64(*value))),
        Literal::String(text) => Some(PValue::String(CompactString::from(text.as_str()))),
    }
}

/// A pushable parameter value: a string, a number (never `NaN`) or a boolean (Phase 0 Q5
/// verified exactly these kinds; others stay in `gql:filter`).
fn scalar_pvalue(value: &ElementProperty) -> Option<PValue> {
    match value.clone().into_logical() {
        ElementProperty::String(text) => Some(PValue::String(text)),
        ElementProperty::Number(number) if number.as_f64().is_some_and(f64::is_nan) => None,
        ElementProperty::Number(number) => Some(PValue::Number(number)),
        ElementProperty::Boolean(flag) => Some(PValue::Boolean(flag)),
        _ => None,
    }
}

/// The pushed predicate of comparison `op` with a parameter's `value`: `P.within(..)` of a
/// list for `IN`, else the predicate of a pushable scalar; `None` when the value does not fit
/// the form (the conjunct stays in `gql:filter`). A template's [`PushSlot`] makes its
/// predicate from each call's value with it, and its [`slots::Test::Pushable`] compares
/// whether a value fits.
pub(crate) fn pushed_predicate(op: PushOp, value: &ElementProperty) -> Option<P<PValue>> {
    match op {
        PushOp::In => list_pvalues(value).map(P::WithIn),
        _ => scalar_pvalue(value).and_then(|v| single(op, v)),
    }
}

/// The elements of a list parameter for `IN`, `NULL`s dropped; `None` when it is not a list
/// or holds a value that is not pushable.
fn list_pvalues(value: &ElementProperty) -> Option<Vec<PValue>> {
    let ElementProperty::Array(items) = value.clone().into_logical() else {
        return None;
    };
    items
        .iter()
        .filter(|item| !matches!(item, ElementProperty::Null))
        .map(scalar_pvalue)
        .collect()
}

/// What [`mark_reads`] records.
struct Marks<'a> {
    /// The materializing `WITH` column each binding stands for.
    columns: &'a [Option<ColumnRef>],
    /// The column variables of each result pipeline ([`Lowered::ordered`]).
    ordered: &'a [Vec<Option<BindingId>>],
    /// Per binding: read away from its element (needs `as()`).
    labelled: &'a mut [bool],
    /// Per segment: its row is read after it was left (needs `as("#w<k>")`).
    rows: &'a mut [bool],
}

impl Marks<'_> {
    /// Records the reads of `slots` at `site` and clears them. Slots past the bindings (the
    /// columns of `ORDER BY`, the current element of a row check) read no label.
    fn read(&mut self, slots: &mut Vec<usize>, site: Site) {
        for slot in slots.drain(..) {
            if ordered_column(self.ordered, site, slot).is_some() {
                // Read from the aggregating projection's row: through its label away from it.
                if let Some(result) = site.ordered
                    && site.row != Some(result)
                    && let Some(flag) = self.rows.get_mut(result)
                {
                    *flag = true;
                }
                continue;
            }
            if site.current == Some(BindingId(slot)) {
                continue;
            }
            match self.columns.get(slot) {
                // A record column of the `MERGE` whose create child this is: read through its
                // own label there (stage 3e).
                Some(Some(column)) if site.creating == Some(column.segment) => {
                    if let Some(flag) = self.labelled.get_mut(slot) {
                        *flag = true;
                    }
                }
                Some(Some(column)) => {
                    if site.row != Some(column.segment)
                        && let Some(flag) = self.rows.get_mut(column.segment)
                    {
                        *flag = true;
                    }
                }
                Some(None) => {
                    if let Some(flag) = self.labelled.get_mut(slot) {
                        *flag = true;
                    }
                }
                None => {}
            }
        }
    }
}

/// Marks every binding an expression of `instrs` reads while it is not the current element, and
/// every materializing `WITH` row a step reads while it is not the current object.
fn mark_reads<S: GraphStorage>(instrs: &[Instr<S>], marks: &mut Marks<'_>) {
    let mut slots = Vec::new();
    for instr in instrs {
        match instr {
            Instr::Filter {
                condition,
                site,
                subqueries,
            } => {
                condition.variables(&mut slots);
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::RowCheck(condition, site) => {
                condition.variables(&mut slots);
                marks.read(&mut slots, Site::away(*site));
            }
            Instr::Project {
                columns,
                site,
                subqueries,
                ..
            } => {
                for column in columns {
                    column.expr.variables(&mut slots);
                }
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::For {
                list,
                site,
                subqueries,
                ..
            } => {
                list.variables(&mut slots);
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::Lookup { lookup, site } => {
                lookup.value.variables(&mut slots);
                marks.read(&mut slots, *site);
            }
            Instr::Aggregate {
                columns,
                calls,
                site,
                subqueries,
                ..
            } => {
                for column in columns {
                    column.expr.variables(&mut slots);
                }
                for argument in calls.iter().filter_map(|call| call.argument.as_ref()) {
                    argument.variables(&mut slots);
                }
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::Order {
                keys,
                site,
                subqueries,
                ..
            } => {
                for key in keys {
                    key.expr.variables(&mut slots);
                }
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::Bind { id, site, .. } => {
                slots.push(id.0);
                marks.read(&mut slots, *site);
            }
            Instr::Value {
                expr,
                site,
                subqueries,
            } => {
                expr.variables(&mut slots);
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::InsertNode {
                properties,
                site,
                subqueries,
                ..
            } => {
                for property in properties {
                    property.value.variables(&mut slots);
                }
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::InsertEdge {
                from,
                to,
                properties,
                site,
                subqueries,
                ..
            } => {
                for property in properties {
                    property.value.variables(&mut slots);
                }
                slots.extend([from.id.0, to.id.0]);
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::Set {
                items,
                targets,
                site,
                subqueries,
            } => {
                for item in items {
                    match item {
                        GqlSetItem::Property { value, .. }
                        | GqlSetItem::Replace { value, .. }
                        | GqlSetItem::Merge { value, .. } => value.variables(&mut slots),
                        GqlSetItem::Labels { .. } => {}
                    }
                }
                slots.extend(targets.iter().map(|id| id.0));
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::Remove { targets, site, .. } => {
                slots.extend(targets.iter().map(|id| id.0));
                marks.read(&mut slots, *site);
            }
            Instr::Delete {
                targets,
                site,
                subqueries,
                ..
            } => {
                for target in targets {
                    target.value.variables(&mut slots);
                }
                marks.read(&mut slots, *site);
                subqueries.iter().for_each(|body| mark_reads(body, marks));
            }
            Instr::Upsert(upsert) => {
                for check in &upsert.checks {
                    check.value.variables(&mut slots);
                }
                marks.read(&mut slots, upsert.site);
                mark_reads(&upsert.matcher, marks);
                mark_reads(&upsert.creator, marks);
                for item in upsert.on_create.iter().chain(&upsert.on_match) {
                    match item {
                        GqlSetItem::Property { value, .. }
                        | GqlSetItem::Replace { value, .. }
                        | GqlSetItem::Merge { value, .. } => value.variables(&mut slots),
                        GqlSetItem::Labels { .. } => {}
                    }
                }
                let targets = upsert
                    .on_create_targets
                    .iter()
                    .chain(&upsert.on_match_targets);
                slots.extend(targets.map(|id| id.0));
                marks.read(&mut slots, upsert.record);
                upsert
                    .subqueries
                    .iter()
                    .for_each(|body| mark_reads(body, marks));
            }
            Instr::Hop(hop) => mark_reads(&hop.steps, marks),
            Instr::Chain { original, .. } => mark_reads(original, marks),
            Instr::Optional(part)
            | Instr::Exists { body: part, .. }
            | Instr::Call(part)
            | Instr::Repeat { body: part, .. } => {
                mark_reads(part, marks);
            }
            Instr::Union(operands) => operands.iter().for_each(|o| mark_reads(o, marks)),
            Instr::Scan
            | Instr::Unit
            | Instr::CallQuery(_)
            | Instr::HasLabel(_)
            | Instr::HasId(..)
            | Instr::HasIds(..)
            | Instr::Has(..)
            | Instr::Label(_)
            | Instr::RowLabel(_)
            | Instr::Distinct
            | Instr::Skip(_)
            | Instr::Limit(_)
            | Instr::Select(_)
            | Instr::Same(_)
            | Instr::Differs(_)
            | Instr::Trail(_)
            | Instr::PartLabel(_)
            | Instr::Merge { .. }
            | Instr::Count
            | Instr::CountRow { .. }
            | Instr::Collect(_)
            | Instr::Discard => {}
        }
    }
}

/// Marks every site of `instrs` (the part of `OPTIONAL MATCH` segment `segment`) as inside
/// that part ([`Site::part`]).
fn in_part<S: GraphStorage>(instrs: &mut [Instr<S>], segment: usize) {
    for instr in instrs {
        match instr {
            Instr::Filter {
                site, subqueries, ..
            }
            | Instr::Project {
                site, subqueries, ..
            }
            | Instr::For {
                site, subqueries, ..
            }
            | Instr::Aggregate {
                site, subqueries, ..
            }
            | Instr::Value {
                site, subqueries, ..
            }
            | Instr::InsertNode {
                site, subqueries, ..
            }
            | Instr::InsertEdge {
                site, subqueries, ..
            }
            | Instr::Set {
                site, subqueries, ..
            }
            | Instr::Delete {
                site, subqueries, ..
            } => {
                site.part = Some(segment);
                subqueries
                    .iter_mut()
                    .for_each(|body| in_part(body, segment));
            }
            Instr::Order { subqueries, .. } => subqueries
                .iter_mut()
                .for_each(|body| in_part(body, segment)),
            Instr::Lookup { site, .. } | Instr::Bind { site, .. } | Instr::Remove { site, .. } => {
                site.part = Some(segment)
            }
            Instr::Upsert(upsert) => {
                upsert.site.part = Some(segment);
                upsert.record.part = Some(segment);
                in_part(&mut upsert.matcher, segment);
                in_part(&mut upsert.creator, segment);
                upsert
                    .subqueries
                    .iter_mut()
                    .for_each(|body| in_part(body, segment));
            }
            Instr::Hop(hop) => in_part(&mut hop.steps, segment),
            Instr::Chain { original, .. } => in_part(original, segment),
            Instr::Optional(part)
            | Instr::Exists { body: part, .. }
            | Instr::Call(part)
            | Instr::Repeat { body: part, .. } => {
                in_part(part, segment);
            }
            Instr::Union(operands) => operands.iter_mut().for_each(|o| in_part(o, segment)),
            Instr::Scan
            | Instr::Unit
            | Instr::CallQuery(_)
            | Instr::HasLabel(_)
            | Instr::HasId(..)
            | Instr::HasIds(..)
            | Instr::Has(..)
            | Instr::RowCheck(..)
            | Instr::Label(_)
            | Instr::RowLabel(_)
            | Instr::Distinct
            | Instr::Skip(_)
            | Instr::Limit(_)
            | Instr::Select(_)
            | Instr::Same(_)
            | Instr::Differs(_)
            | Instr::Trail(_)
            | Instr::PartLabel(_)
            | Instr::Merge { .. }
            | Instr::Count
            | Instr::CountRow { .. }
            | Instr::Collect(_)
            | Instr::Discard => {}
        }
    }
}

/// Whether an aggregating projection of `columns` only counts rows (issue #20): every column is
/// exactly `count(*)` without `DISTINCT` (the binder writes `count(x)` of a never-`NULL`
/// variable as `count(*)`, `bind::Binder::count_rows`), so `count()` gives the same number
/// (bulk counted; `0` for no row, the one row of an empty input without keys).
fn counts_rows(columns: &[Column]) -> bool {
    !columns.is_empty()
        && columns.iter().all(|column| {
            column.aggregate
                && matches!(
                    &column.expr.kind,
                    ExprKind::FunctionCall {
                        name,
                        distinct: false,
                        args: CallArgs::Star(_),
                    } if super::parser::lookup_function(&name.name)
                        .is_some_and(|spec| spec.function == super::parser::Function::Count)
                )
        })
}

/// The names of `labels` as written (a `SET` / `REMOVE` label item, an edge pattern's labels).
fn label_names(labels: &[Identifier]) -> Vec<CompactString> {
    labels
        .iter()
        .map(|l| CompactString::from(l.name.as_str()))
        .collect()
}

/// The column of the aggregating result pipeline `site` serves the `ORDER BY` of
/// ([`Site::ordered`]) that holds binding `slot`; `None` elsewhere.
fn ordered_column(ordered: &[Vec<Option<BindingId>>], site: Site, slot: usize) -> Option<usize> {
    ordered
        .get(site.ordered?)?
        .iter()
        .position(|v| *v == Some(BindingId(slot)))
}

/// The next expansion after `ops[at]` when it continues from the vertex `ops[at]` reached
/// (only join checks and filters between them): the place of a merge point (Phase 0 outcome 1).
/// The fewest hops [`Lowering::fuse_chains`] fuses (a single hop has no trail check).
const MIN_CHAIN_HOPS: usize = 2;

/// A run of hops [`Lowering::fuse_chains`] fuses: it ends before `instrs[end]`.
struct ChainRun {
    end: usize,
    hops: Vec<GqlChainHop>,
    closed: bool,
    /// The bindings the fused step no longer labels: the run's edges and inner nodes.
    hidden: Vec<BindingId>,
}

/// Whether an instruction of `instrs` outside a fused run (or anywhere inside a nested body)
/// names one of `ids` as a trail check, join, step label, `select()` or bind target.
fn mentions<S: GraphStorage>(instrs: &[Instr<S>], ids: &[BindingId]) -> bool {
    instrs.iter().any(|instr| match instr {
        Instr::Label(id)
        | Instr::Same(id)
        | Instr::Differs(id)
        | Instr::Select(id)
        | Instr::Bind { id, .. } => ids.contains(id),
        Instr::Trail(list) => list.iter().any(|id| ids.contains(id)),
        Instr::Hop(hop) => mentions(&hop.steps, ids),
        Instr::Chain { .. } => false,
        Instr::Optional(part)
        | Instr::Exists { body: part, .. }
        | Instr::Call(part)
        | Instr::Repeat { body: part, .. } => mentions(part, ids),
        Instr::Union(operands) => operands.iter().any(|operand| mentions(operand, ids)),
        Instr::Scan
        | Instr::Lookup { .. }
        | Instr::Unit
        | Instr::HasLabel(_)
        | Instr::HasId(..)
        | Instr::HasIds(..)
        | Instr::Has(..)
        | Instr::Filter { .. }
        | Instr::RowCheck(..)
        | Instr::RowLabel(_)
        | Instr::Project { .. }
        | Instr::For { .. }
        | Instr::Aggregate { .. }
        | Instr::Distinct
        | Instr::Order { .. }
        | Instr::Skip(_)
        | Instr::Limit(_)
        | Instr::PartLabel(_)
        | Instr::Merge { .. }
        | Instr::CallQuery(_)
        | Instr::Value { .. }
        | Instr::Count
        | Instr::CountRow { .. }
        | Instr::Collect(_)
        | Instr::InsertNode { .. }
        | Instr::InsertEdge { .. }
        | Instr::Set { .. }
        | Instr::Remove { .. }
        | Instr::Delete { .. }
        | Instr::Upsert(_)
        | Instr::Discard => false,
    })
}

/// [`mark_reads`] over `instrs` without entering the fused runs (their hops read nothing but
/// their own trail labels).
fn mark_reads_outside_chains<S: GraphStorage>(instrs: &[Instr<S>], marks: &mut Marks<'_>) {
    let mut start = 0;
    for (at, instr) in instrs.iter().enumerate() {
        if matches!(instr, Instr::Chain { .. }) {
            mark_reads(instrs.get(start..at).unwrap_or_default(), marks);
            start = at + 1;
        }
    }
    mark_reads(instrs.get(start..).unwrap_or_default(), marks);
}

fn next_hop(ops: &[Op], at: usize) -> Option<&Expand> {
    for op in ops.get(at + 1..)? {
        match op {
            Op::Join { .. } | Op::Filter(_) => {}
            Op::Expand(next) if next.from_current => return Some(next),
            Op::Expand(_)
            | Op::Group(_)
            | Op::Scan(_)
            | Op::Lookup(_)
            | Op::Anchor(_)
            | Op::Resume(_) => {
                return None;
            }
        }
    }
    None
}

/// Renames the alias references of an `ORDER BY` key: every variable written inside `within`
/// (the key's text) whose name is a renamed alias. A variable outside it comes from a
/// substituted `LET` / `WITH` definition and stays a binding. Recursion is bounded by the
/// expression height (`MAX_HEIGHT`, kept by substitution).
fn rename_aliases(expr: &mut Expr, within: Span, renames: &[(&str, String)]) {
    match &mut expr.kind {
        ExprKind::Variable(var) => {
            let inside = var.span.start >= within.start && var.span.end <= within.end;
            if inside && let Some((_, reserved)) = renames.iter().find(|(n, _)| *n == var.name) {
                var.name = reserved.clone();
            }
        }
        ExprKind::Literal(_) | ExprKind::Parameter(_) => {}
        ExprKind::List(items) => {
            for item in items {
                rename_aliases(item, within, renames);
            }
        }
        ExprKind::Map(map) => {
            for entry in &mut map.entries {
                rename_aliases(&mut entry.value, within, renames);
            }
        }
        ExprKind::Property { target, .. } => rename_aliases(target, within, renames),
        ExprKind::Index(index) => {
            rename_aliases(&mut index.target, within, renames);
            for bound in index.bounds_mut() {
                rename_aliases(bound, within, renames);
            }
        }
        ExprKind::Unary { operand, .. }
        | ExprKind::IsNull { operand, .. }
        | ExprKind::IsLabeled { operand, .. } => rename_aliases(operand, within, renames),
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsEndpoint {
            operand: left,
            edge: right,
            ..
        } => {
            rename_aliases(left, within, renames);
            rename_aliases(right, within, renames);
        }
        ExprKind::Case(case) => {
            if let Some(operand) = &mut case.operand {
                rename_aliases(operand, within, renames);
            }
            for arm in &mut case.whens {
                rename_aliases(&mut arm.when, within, renames);
                rename_aliases(&mut arm.then, within, renames);
            }
            if let Some(else_result) = &mut case.else_result {
                rename_aliases(else_result, within, renames);
            }
        }
        ExprKind::FunctionCall { args, .. } => match args {
            CallArgs::Star(_) => {}
            CallArgs::Exprs(args) => {
                for arg in args {
                    rename_aliases(arg, within, renames);
                }
            }
            CallArgs::Cast { operand, .. } => rename_aliases(operand, within, renames),
            CallArgs::Trim {
                character, source, ..
            } => {
                if let Some(character) = character {
                    rename_aliases(character, within, renames);
                }
                rename_aliases(source, within, renames);
            }
        },
        ExprKind::MapProjection(projection) => {
            rename_aliases(&mut projection.target, within, renames);
            for item in &mut projection.items {
                match item {
                    ProjectionItem::Entry(entry) => {
                        rename_aliases(&mut entry.value, within, renames);
                    }
                    // `x` of an alias: the key stays the written name, the value reads the
                    // renamed alias.
                    ProjectionItem::Variable(var) => {
                        let inside = var.span.start >= within.start && var.span.end <= within.end;
                        if inside
                            && let Some((_, reserved)) =
                                renames.iter().find(|(n, _)| *n == var.name)
                        {
                            let value = Expr {
                                kind: ExprKind::Variable(Identifier {
                                    name: reserved.clone(),
                                    span: var.span,
                                }),
                                span: var.span,
                            };
                            *item = ProjectionItem::Entry(MapEntry {
                                key: var.clone(),
                                value,
                            });
                        }
                    }
                    ProjectionItem::Property(_) | ProjectionItem::AllProperties(_) => {}
                }
            }
        }
        ExprKind::ListComprehension(comprehension) => {
            if let Some(init) = comprehension.init_mut() {
                rename_aliases(init, within, renames);
            }
            rename_aliases(&mut comprehension.list, within, renames);
            if let Some(filter) = &mut comprehension.filter {
                rename_aliases(filter, within, renames);
            }
            if let Some(map) = &mut comprehension.map {
                rename_aliases(map, within, renames);
            }
        }
        // A subquery body (a pattern comprehension too) is a scope of its own, bound and
        // substituted by the binder (`BoundQuery::subqueries`); an alias never resolves inside
        // it.
        ExprKind::Subquery(_) | ExprKind::PatternComprehension(_) => {}
    }
}

#[cfg(test)]
mod merge_tests;

pub(super) mod template;

/// One lowered `MERGE` as text (stage 3e, for the lowering tests).
#[cfg(test)]
struct MergeText {
    /// The match child.
    matcher: String,
    /// The create child.
    creator: String,
    /// The keys of the checks, in order.
    checks: Vec<String>,
    /// The number of `ON CREATE` and of `ON MATCH` items.
    items: (usize, usize),
    /// The elements the create child can make.
    create_labels: Vec<(ElementKind, Option<CompactString>)>,
}

/// The lowering of `query` on `graph` (stage 3e, for the lowering tests): the whole
/// traversal as text (each `gql:merge` without its children), and every `MERGE`
/// (text order, `CALL` bodies included) as [`MergeText`].
#[cfg(test)]
fn merge_lowering(
    query: &str,
    graph: &crate::TraversalGraph,
) -> Result<(String, Vec<MergeText>), TraverserError> {
    type G = crate::TraversalGraph;
    /// The children of one `MERGE` (match, create) and its text so far.
    type Found = (Vec<Instr<G>>, Vec<Instr<G>>, MergeText);
    fn collect(instrs: &mut [Instr<G>], out: &mut Vec<Found>) {
        for instr in instrs {
            match instr {
                Instr::Upsert(upsert) => {
                    let text = MergeText {
                        matcher: String::new(),
                        creator: String::new(),
                        checks: upsert.checks.iter().map(|c| c.key.to_string()).collect(),
                        items: (upsert.on_create.len(), upsert.on_match.len()),
                        create_labels: upsert.create_labels.clone(),
                    };
                    let matcher = std::mem::take(&mut upsert.matcher);
                    let creator = std::mem::take(&mut upsert.creator);
                    out.push((matcher, creator, text));
                }
                Instr::Optional(part) | Instr::Call(part) => collect(part, out),
                _ => {}
            }
        }
    }
    let source = GraphTraversalSource::new(graph);
    let facts = StorageFacts::from_storage(&source.storage)?;
    let mut lowered = prepare::<G>(query, &[], &Resolver::new(&NoProcedures, &facts))?;
    let mut instrs = std::mem::take(&mut lowered.instrs);
    let mut found = Vec::new();
    collect(&mut instrs, &mut found);
    let merges = found
        .into_iter()
        .map(|(matcher, creator, text)| MergeText {
            matcher: lowered
                .emit_into(AnonymousTraversal::new(), matcher)
                .to_string(),
            creator: lowered
                .emit_into(AnonymousTraversal::new(), creator)
                .to_string(),
            ..text
        })
        .collect();
    let outer = lowered.emit_into(AnonymousTraversal::new(), instrs);
    Ok((outer.to_string(), merges))
}
