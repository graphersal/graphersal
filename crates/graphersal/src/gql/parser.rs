//! Recursive-descent parser of GQL queries (the read stages 1a to 2e, writes from stage 3a):
//! tokens to the [`ast`](super::ast) tree.
//!
//! [`parse`] never panics on any input. Every failure, lexer errors included, is a
//! [`TraverserError::Gql`] built through [`GqlErrorBuilder`]: the span of the offending token,
//! the tokens that would have been accepted there, a "did you mean" suggestion for a misspelt
//! keyword or function name, and for a refused or not yet supported construct the GQL form or
//! the Gremlin alternative.
//!
//! # Grammar
//!
//! ```text
//! query      := composite ';'?
//! composite  := block (NEXT block)*                 -- NEXT binds looser than UNION
//! block      := linear (UNION (ALL | DISTINCT)? linear)*   -- ALL: a contextual word
//! linear     := stage* result
//! result     := return order_by? (OFFSET|SKIP expr)? (LIMIT expr)?
//!             | FINISH                              -- FINISH: a contextual word (stage 3a)
//!             |                                     -- nothing, after a stage that writes
//! stage      := match | with | let | filter | for | call | insert | set | remove | delete
//!             | merge
//! insert     := (INSERT | CREATE) path (',' path)*   -- the insert form (stage 3a, below)
//! merge      := MERGE path (ON (CREATE | MATCH) SET set_item (',' set_item)*)*
//!                                                    -- one path, the merge form (stage 3e); ON: a contextual word
//! set        := SET set_item (',' set_item)*         -- stage 3c
//! set_item   := target '.' name '=' expr | var '=' expr | var '+=' expr | var label_item
//! remove     := REMOVE remove_item (',' remove_item)*
//! remove_item:= target '.' name | var label_item
//! delete     := (DETACH | NODETACH)? DELETE expr (',' expr)*   -- stage 3d
//! target     := var | '(' var ')'
//! label_item := (':' | IS) labels                    -- a conjunction of names only
//! call       := OPTIONAL? CALL ('(' (var (',' var)* | '*')? ')')? '{' composite '}'
//! match      := OPTIONAL? MATCH path (',' path)* (WHERE expr)?
//! with       := WITH projection order_by? (OFFSET|SKIP expr)? (LIMIT expr)? (WHERE expr)?
//! let        := LET var '=' expr (',' var '=' expr)*
//! filter     := FILTER WHERE? expr
//! for        := FOR var IN expr (WITH (ORDINALITY | OFFSET) var)?   -- ORDINALITY: a contextual word
//!             | UNWIND expr AS var
//! path       := (var '=')? (node | group) (edge quantifier? (node | group) | group | node)*
//!                                          -- a node only right after a group (juxtaposed)
//! group      := '(' node (edge node)+ (WHERE expr)? ')' (quantifier | '?')?   -- stage 2e
//! node       := '(' var? ((':'|IS) labels)? map? (WHERE expr)? ')'
//! edge       := '-[' filler ']->' | '<-[' filler ']-' | '-[' filler ']-' | '<-[' filler ']->'
//!             | '-->' | '<--' | '--' | '<-->' | '->' | '<-' | '-' | '<->'
//! filler     := var? ((':'|IS) labels)? cypher_len? map? (WHERE expr)?
//! quantifier := '{' int '}' | '{' int? ',' int? '}' | '*' | '+'
//! cypher_len := '*' int? ('..' int?)?            -- edges only, inside the brackets
//! labels     := label_or (':' name)*          -- Cypher `:A:B`, plain names only
//! label_or   := label_and ('|' ':'? label_and)*  -- Cypher `:A|:B` is `:A|B`
//! label_and  := label_not ('&' label_not)*
//! label_not  := '!' label_not | name | '%' | '(' label_or ')'
//! return     := RETURN projection group_by?
//! group_by   := GROUP BY ('(' ')' | expr (',' expr)*)   -- GROUP: a name, not a reserved word
//! projection := DISTINCT? ('*' (',' item)* | item (',' item)*)
//! item       := expr (AS name)?
//! order_by   := ORDER BY expr (ASC|ASCENDING|DESC|DESCENDING)? (',' ...)*
//! fcall      := name '(' (expr (',' expr)*)? ')'
//!             | aggregate '(' DISTINCT? expr ')' | count '(' '*' ')'
//!             | CAST '(' expr AS type ')'                 -- type: one or two words
//!             | TRIM '(' (LEADING|TRAILING|BOTH)? expr? FROM expr ')'
//! is_pred    := expr IS NOT? (NULL | LABELED labels | SOURCE OF expr | DESTINATION OF expr)
//! exists     := EXISTS ('{' body '}' | '(' body ')') | (COUNT | COLLECT) '{' body '}'
//! body       := match+ | path (',' path)* (WHERE expr)?   -- MATCH without OPTIONAL (stage 2b)
//!             | composite                                 -- braces only (stage 2d)
//! pattern_pred := path                 -- where an expression stands; found by lookahead
//! map_proj   := var '{' (proj_item (',' proj_item)*)? '}'     -- Cypher map projection
//! proj_item  := '.' name | '.' '*' | var | name ':' expr
//! list_comp  := '[' var IN expr (WHERE expr)? ('|' expr)? ']'
//! pattern_comp := '[' path (WHERE expr)? '|' expr ']'      -- path with an edge, `p =` allowed
//! subscript  := postfix_target '[' expr ']'                -- Cypher indexing (stage 3f)
//!             | postfix_target '[' expr? '..' expr? ']'    -- Cypher slicing
//! ```
//!
//! Expressions, loosest first: `OR` < `XOR` < `AND` < `NOT` < comparison (`= <> != < <= > >=`,
//! a chain `a < b <= c` is the Cypher compatibility form of `a < b AND b <= c`, any mix of the
//! six operators, the middle operand copied into both comparisons) < predicates (`IS [NOT] NULL`, `IS [NOT] LABELED`,
//! `IS [NOT] SOURCE OF` / `DESTINATION OF` (GQL G112; the right operand binds like the one of
//! `IN`),
//! `IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, Cypher's regular-expression match `=~` (the
//! level of `STARTS WITH`, as in Neo4j); tighter than comparison as in openCypher, so
//! `a = b IS NULL` is `a = (b IS NULL)`) < additive (`+ - ||`) < multiplicative (`* / %`) <
//! unary (`- +`) < postfix (`.key`, Cypher `v:Label`, an alias of `v IS LABELED Label`, a map
//! projection `v {..}`, a subscript `x[i]` / `x[a..b]`, left to right; `x['key']` with a
//! string literal is parsed as `x.key`) < primary (literals, `[list]`, `{map}`, `$param`, variables, function
//! calls, `CASE`, `( )`, `EXISTS { }` / `EXISTS ( )`, pattern predicates, list and pattern
//! comprehensions).
//! A minus directly before an integer or float literal is folded into the literal, so
//! `-9223372036854775808` is `i64::MIN`; the same digits without the minus are out of range.
//!
//! # Decisions
//!
//! - **`RETURN` is mandatory in a read query** (design D10); its absence is a syntax error whose
//!   alternative names `RETURN *` and the query's own variables. Stage 3a (design W2, user
//!   decision 3): a linear query whose last clause writes (an `INSERT`, a `CALL` whose body
//!   writes) may end there, without a result statement, at the end of the query or of a `CALL`
//!   body; ISO `FINISH` (a contextual word where `RETURN` may stand, not inside `EXISTS` /
//!   `COUNT` / `COLLECT`) ends any linear query without a result. Both leave
//!   [`LinearQuery::ret`] empty ([`LinearQuery::end`]); `UNION` and `NEXT` still need a
//!   `RETURN` before them.
//! - **Writes (stage 3a, design W-a, W3, W5-W7).** `INSERT` and its Cypher alias `CREATE` are
//!   pipeline clauses ([`Stage::Insert`]), allowed wherever a clause stands: first, between
//!   reads (GQL allows `MATCH` right after `INSERT`, W4), after `NEXT`, inside `[OPTIONAL] CALL
//!   { }` bodies. Each pattern is parsed as a path pattern and then checked for the insert form
//!   ([`InsertClause`]): edges directed (`-[e:T]->`, `<-[e:T]-`; an undirected form is a syntax
//!   error naming the direction) with exactly one label name; node labels a conjunction of names
//!   (`:A&B`, `:A:B`, `IS A & B`; `|`, `!`, `%` are syntax errors); no `WHERE` in a node or edge,
//!   no quantifier, no parenthesized path pattern (syntax errors); a path variable `p =` is "not
//!   yet supported". A write clause inside `EXISTS`, `COUNT { }`, `COLLECT { }`, a list or
//!   pattern comprehension, a list predicate or `reduce()` is a syntax error naming it
//!   ([`Parser::write_ban`]); a `UNION` operand that writes is "not yet supported". `CREATE`
//!   followed by a word (`INDEX`, `CONSTRAINT`, `GRAPH`, `OR REPLACE`, Neo4j's `DATABASE`, ...)
//!   is a refused catalog or administration command naming `g.create_index(..)` /
//!   `g.set_schema(..)`; `LOAD CSV` is refused (vendor), Cypher `FOREACH` is "not yet"
//!   naming `FOR x IN l INSERT ..`; a write clause after `RETURN` is the "RETURN ends the
//!   query" syntax error. The expected tokens after a clause do not name the write clauses
//!   (coordinator default K9); after an `INSERT`, `SET`, `REMOVE` or `DELETE` they name `,`
//!   and the clauses.
//! - **`SET` / `REMOVE` (stage 3c, design W20-W26, D1, D2)** stand where `INSERT` stands
//!   (same placement rules, [`Parser::writes`], [`Parser::write_ban`]). An item's target is a
//!   variable: `v.key` or `(v).key` for a property item, `v` for `SET v = e` (replace every
//!   property), `SET v += e` (merge; `+=` written without a space) and the label items `v:A:B`,
//!   `v :A :B`, `v:A&B`, `v IS A & B` (a conjunction of names as in `INSERT`; `|`, `!`, `%` are
//!   syntax errors). Any other target (`head(l).k`, `n.a.b`, `n[key]`) is read as an
//!   expression and is "not yet supported" ([`SetClause`], [`RemoveClause`]).
//! - **`[DETACH | NODETACH] DELETE expr, ...` (stage 3d, design W27-W29)** stands where `SET`
//!   stands (same placement rules). `NODETACH` is the default spelled out. A target is any
//!   expression (an element variable, a path, a list, a map member, `NULL`; the binder refuses
//!   the kinds it knows are no element, E2) except a label predicate (`n:L`, `n IS L`, `n IS
//!   LABELED L`), a syntax error naming `REMOVE n:L` (design E1) ([`DeleteClause`]).
//! - **`MERGE` (stage 3e, design W30-W37, a Cypher compatibility form)** stands where `SET`
//!   stands (same placement rules). It takes exactly one path pattern (a `,` after it is a
//!   syntax error naming one `MERGE` per pattern), checked for the merge form like an `INSERT`
//!   pattern (the same messages, the MERGE advice) except that a path variable `p =` (P0 E3)
//!   and undirected edges `-[e:T]-` (W33) are allowed. Then any number of `ON CREATE SET items`
//!   / `ON MATCH SET items` in any order (W35; `ON` a contextual word, the items as in `SET`)
//!   ([`MergeClause`]). The expected tokens after it name `ON CREATE SET`, `ON MATCH SET` (and
//!   `,` after an item) and the clauses.
//! - **A query may start without `MATCH`** (stage 2a, design M1 / E4): with `FOR` / `UNWIND`,
//!   `LET`, `WITH`, `FILTER` or directly with `RETURN` (one unit row); [`LinearQuery::stages`] is then
//!   empty or starts with that stage. ISO GQL allows `FILTER` as the first statement too, and
//!   it is a plain filter of the unit row, so it is accepted like the others. A first token that
//!   starts no clause expects every clause a query may start with (`MATCH`, `OPTIONAL MATCH`,
//!   `WITH`, `LET`, `FILTER`, `FOR`, `UNWIND`, `CALL`, `RETURN`), the same list as after a
//!   clause. After a complete result statement the expected tokens name `UNION` and `NEXT`
//!   before the end of the query (or the `}` of a body).
//! - **Result tail in GQL order:** `ORDER BY`, then `OFFSET` / `SKIP`, then `LIMIT`, each at most
//!   once, as GQL and Neo4j write them. Another order is a syntax error naming the right one; the
//!   standalone Cypher 25 forms before `RETURN` are "not yet supported".
//! - **`GROUP BY`** (ISO GQL, stage 1c) follows the `RETURN` items, before `ORDER BY`. Grouping
//!   stays implicit (the items without an aggregate are the keys); the binder checks that the
//!   keys list exactly those items (by column name or by the item's expression text, a
//!   convenience beyond ISO's variable references) and that `()` stands alone with aggregates
//!   only. On `WITH` (Cypher, no ISO counterpart) it stays a syntax error explaining implicit
//!   grouping.
//! - **Label `IS` form:** `(v IS A)`, `[e IS T]` (GQL `<is label expression>`) are accepted beside
//!   `:`; Cypher `:A:B` is an alias of `A&B` (plain names only, mixing with `| & !` is refused as
//!   ambiguous). In expressions `v IS [NOT] LABELED A` and Cypher `v:A`.
//! - **Functions are checked here:** the name (with "did you mean"), the argument count and
//!   `DISTINCT` / `*`, against the one table [`FUNCTIONS`] that the binder and the evaluator also
//!   read. Aggregates take `DISTINCT`; only `count` takes `*`, and `count(DISTINCT *)` is an
//!   error. Where an aggregate may stand (not nested, not in `WHERE`, ...) is the binder's check.
//!   `path_length(p)` has the Cypher alias `length(p)`. Cypher `id()` is refused for
//!   `element_id()` (D15). Stage 1c appends the scalar functions of the design's catalogue
//!   (conversions, strings, numbers, lists / elements / paths, including the openCypher
//!   compatibility functions `nodes(p)` / `relationships(p)` of D21, which reverse C12) after
//!   the older rows, so the "did you mean" of a misspelt older name is unchanged. Names of
//!   functions outside the support get a targeted error from [`NOT_YET_FUNCTIONS`] (reason and
//!   alternative; `rand()` / `randomUUID()` are refused for good) instead of "unknown
//!   function". Cypher's `^` operator is `BinaryOp::Pow` (stage 3f, binding power `BP_POW`).
//! - **Special argument forms** (design K2): `CAST` and `TRIM` are ordinary [`FUNCTIONS`] rows
//!   whose arguments are read differently. `CAST(x AS type)` takes the type names of
//!   `CAST_TYPES` (one or two contextual words, `SIGNED INTEGER`, `DOUBLE PRECISION`, `CHAR
//!   VARYING`); a GQL type Graphersal has no values of (`DATE`, `LIST`, `INT32`, ...) is "not
//!   yet supported", any other name a syntax error with a suggestion. `TRIM`'s SQL forms
//!   (`LEADING` / `TRAILING` / `BOTH` and `FROM` are contextual words: a side word before `)`,
//!   `,`, `.` or an operator is a variable) become [`CallArgs::Trim`]; `TRIM(s)` and `trim(list,
//!   n)` stay plain calls; `TRIM(LEADING s)` without `FROM` is a syntax error naming the form.
//!   `SUBSTRING(s FROM a FOR b)` is refused with `substring(s, start, length)` (0-based) and
//!   `left` / `right`. `IS SOURCE OF` / `IS DESTINATION OF` are contextual words after `IS`.
//! - **The clause pipeline** usually starts with `[OPTIONAL] MATCH` (a leading `OPTIONAL MATCH`
//!   too). `WITH` is Cypher's spelling of the GQL linear pipeline; its parts come in
//!   Cypher's order `ORDER BY`, `OFFSET` / `SKIP`, `LIMIT`, `WHERE`, each at most once (another
//!   order is a syntax error naming it). `OPTIONAL { .. }` / `OPTIONAL ( .. )` blocks are "not
//!   yet supported".
//! - **Quantifiers** are normalized to `min..=max` ([`Quantifier`]): GQL `{n}` = `{n,n}`, `{,n}` =
//!   `{0,n}`, `{m,}` and `{,}` unbounded, `*` = `{0,}`, `+` = `{1,}`; Cypher `[e*]` = `{1,}`,
//!   `[e*n]` = `{n}`, `[e*m..n]` = `{m,n}`, `[e*..n]` = `{1,n}`, `[e*m..]` = `{m,}` (Cypher's
//!   lower bound defaults to 1, GQL's postfix `*` to 0). Bounds are unsigned integer literals; a
//!   GQL lower bound above the upper bound (`{3,1}`, ISO), a quantifier after a node, and both
//!   forms on one edge are syntax errors; a Cypher one (`*2..1`, also `*..0`) is the empty
//!   interval, which matches nothing (Neo4j: no rows; `Quantifier::empty`); Memgraph's `*BFS`, `*WSHORTEST`, ... stay refused. A GQL quantifier is
//!   not part of the edge's span; a Cypher one is.
//! - **Parenthesized path patterns** (stage 2e, design item 9, [`ParenthesizedPath`]; GQL G035
//!   quantified paths, G037 questioned paths, G050 parenthesized path patterns with `WHERE`):
//!   `( chain [WHERE c] )` followed by a GQL quantifier, `?` (`{0,1}`) or nothing (one
//!   iteration), where a node or an edge's end may stand: `(a) ((x)-[e]->(y)){1,3} (b)`. `(`
//!   starts one instead of a node pattern when a second `(` follows, or what only it may hold
//!   first (`p =`, a path mode or search prefix word before `(`, a word, a count or
//!   `SHORTEST`), so a node named `trail` or `any` stays a node. The path keeps its first plain
//!   part in [`PathPattern::steps`] and each parenthesized path pattern with what follows it in
//!   [`PathPattern::groups`]. Where the text has no node next to one (at an end of the path,
//!   after an edge, between two of them) the parser puts an implicit empty node
//!   ([`NodePattern::is_implicit`]), which merges like a written one (an anonymous binding). E17 (P0):
//!   the body is one chain with at least one edge; a nested parenthesized path pattern, a
//!   quantified edge (GQL or Cypher form), a path variable, a path mode or search prefix,
//!   several patterns (`,`), a path pattern union (`|`, `|+|`) and a body without an edge are
//!   "not yet supported", naming the construct; a second quantifier after one is a syntax
//!   error. `?` is a token for this form only (after a node or an edge it is a syntax error).
//!   Each parenthesized path pattern is one [`MAX_DEPTH`] level; the functions from
//!   [`Parser::path_pattern`] down to [`Parser::node_pattern`] are thin, out-of-line frames
//!   that fill nodes in place, since they lie under every nested expression of a pattern.
//!   The pattern-predicate and pattern-comprehension lookaheads find them too (2e.T5, below).
//! - **Path variables:** `p = path`; the path's span starts at the variable.
//! - **`FOR` / `UNWIND`** ([`ForClause`]): GQL `FOR x IN expr [WITH ORDINALITY i | WITH OFFSET
//!   i]` and its Cypher alias `UNWIND expr AS x` (one meaning, no ordinal). The variables are
//!   plain names (a keyword must be back-quoted). `ORDINALITY` is a contextual word, not a
//!   keyword, so `ordinality` stays usable as a variable: after a `FOR` clause, `WITH OFFSET`
//!   always starts the ordinal form, `WITH ORDINALITY` does when a name follows it, or when the
//!   query ends or a clause keyword follows and no variable `ordinality` was declared (then the
//!   name is missing: a syntax error); otherwise `WITH` starts a `WITH` clause. A missing `IN`
//!   (or `AS` after `UNWIND`) is a syntax error naming the form; an ordinal after `UNWIND` is
//!   refused naming `FOR`. The binder checks the names (redefinition, `i` equal to `x`).
//! - **`EXISTS` and pattern predicates** (stage 2b, design item 6, [`SubqueryExpr`]): ISO
//!   `EXISTS { MATCH .. }`, `EXISTS { pattern, .. [WHERE c] }` and the same in parentheses, and
//!   the Cypher pattern predicate `(a)-[:T]->(b)` where an expression stands (an alias of
//!   `EXISTS { pattern }`, one path, no `WHERE` of its own; that it introduces no named variable
//!   is the binder's check). The body holds non-optional `MATCH` clauses only: `OPTIONAL MATCH`
//!   and the other clauses (`WITH`, `RETURN`, `ORDER BY`, ..., a nested query) are "not yet
//!   supported" there; stage 2d reads a braced body with such clauses as a whole query (below).
//!   Cypher 4 `exists(value)` (a token after `EXISTS (` that starts no body) is refused for
//!   good, naming `n.p IS NOT NULL`. A subquery is one level taller than the tallest expression or label tree
//!   of its body, so [`MAX_HEIGHT`] bounds the body with its host; names declared inside do
//!   not feed the missing-`RETURN` alternative.
//! - **Pattern-predicate lookahead.** At `(` where an expression stands, a bounded token scan
//!   (no parse, no backtracking: re-parsing a failed speculative pattern as an expression is
//!   exponential in the nesting) decides: skip the balanced group, then read the edge. One that
//!   contains `->` (`-->`, `->`, `-[..]->`, `<-->`, `<->`) is never an operator: a pattern. A
//!   strong edge (`--` / `<--` with adjacent characters, `-[..]-`, `<-[..]-`) is a pattern when
//!   a node `(` follows (after a quantifier, if any). A weak edge (`-` or `<-` alone, `- -` with
//!   a space) followed by `(` continues the scan (at most 64 edges); anything else is a
//!   parenthesized expression. So `(a) - (b)` and `(a)-1` stay arithmetic, `(a)<-(b)` stays
//!   `a < -b`, `(a) - [1]` stays list arithmetic; `(a)--(b)`, `(a)-->(b)` and `(a)-(b)-->(c)` are
//!   patterns (Cypher's reading wins over `a - -b`, which is written without parentheses).
//!   Stage 2e: a node followed by `((` is a pattern (a juxtaposed parenthesized path pattern,
//!   `(n) ((x)-->(y)){2}`; `(n) (` is no expression). `((` is a parenthesized path pattern when
//!   its body reads as a pattern ending at its `)` (or its `WHERE`) and the `)` is followed by
//!   what only a pattern continues with: `{..}`, `?`, `(`, an edge that is no operator, or `*`
//!   / `+` not followed by an operand. So `((a)-->(b))` alone stays a parenthesized pattern
//!   predicate and `((a)-->(b)) * 2` arithmetic, while `((a)-->(b)) + (c)` reads as a pattern
//!   (arithmetic on a pattern predicate's boolean is a type error anyway). The body scan does
//!   not look for nested ones, so the scan never recurses.
//! - **Map projections and comprehensions** (stage 2c, design item 7; openCypher compatibility
//!   forms, the GQL counterpart of a map projection is the record constructor `{k: expr}`): a
//!   variable followed by `{` is a map projection ([`MapProjection`]; items `.key`, `.*`, a
//!   variable, `key: expr`; a keyword as a variable item must be back-quoted). `[` followed by a
//!   name and `IN` is a list comprehension ([`ListComprehension`]), so a list whose first item is
//!   a membership test is written with parentheses, `[(x IN l), y]`. `[` followed by a path
//!   pattern (the pattern-predicate lookahead, after an optional `p =`) whose end is followed by
//!   `WHERE` or `|` is a pattern comprehension ([`PatternComprehension`]); without them the
//!   bracket stays a list literal holding a pattern predicate, as in stage 2b. A token scan
//!   ([`Parser::pattern_end`]) finds the pattern's end, no backtracking. Inside the list and the
//!   `WHERE` of a comprehension, a `|` at the comprehension's own bracket level ends the part
//!   instead of continuing a label expression (`[x IN l WHERE x:A | x.name]`); a label
//!   alternative there is written in parentheses, `x:(A|B)`.
//! - **List predicates and `reduce`** (stage 2d, user decision D23; openCypher compatibility
//!   forms): `all` / `any` / `none` / `single(x IN l WHERE c)` (the `WHERE` is required) and
//!   `reduce(acc = init, x IN l | expr)` are recognized by name (any case, before `(`, ahead of
//!   the function table, [`list_function`]) and parse into a [`ListComprehension`] with its
//!   [`ComprehensionForm`]; inside `reduce` a `|` at its own bracket level ends the list, as in
//!   a list comprehension.
//! - **Temporal literals and clocks** (temporal v2, ISO GQL): a plain identifier `DATE`,
//!   `DURATION`, `TIME`, `DATETIME` or `TIMESTAMP` followed by a string literal, or `LOCAL` /
//!   `ZONED` + `TIME` / `DATETIME` / `TIMESTAMP` followed by one, is a literal parsed as the call
//!   of its constructor on the string (`DATE '2024-01-05'` = `date('2024-01-05')`; `TIME` /
//!   `DATETIME` the zoned type when the text holds an offset or a zone, else the local one;
//!   `ZONED ..` without one 42001). The bare words `CURRENT_DATE`, `CURRENT_TIME`,
//!   `CURRENT_TIMESTAMP`, `LOCAL_TIME`, `LOCAL_TIMESTAMP` are the constructors without an
//!   argument (ISO reserved words, so never variables); with `()` they are [`FUNCTIONS`] rows.
//!   The type words stay names everywhere else (`MATCH (date) RETURN date.x`).
//! - **Record constructor** (stage 2c): `RECORD {k: expr, ...}` is the map literal
//!   `{k: expr, ...}` with the ISO keyword written out ([`Parser::record_ahead`]). `RECORD` is
//!   contextual (an identifier, any case): it is the keyword when `{` follows and then `}` or a
//!   name and `:` (`RECORD {}`, `record {name: p.name}`); any other `{` after it (`.key`, `.*`,
//!   a variable item) keeps it a variable with a map projection, as `record {.name}`. So a
//!   variable named `record` is read everywhere except before an empty projection or one that
//!   starts with a `key: expr` item; there it is back-quoted, `` `record` {k: 1} ``.
//! - **Composite queries** (stage 2d, design item 8): a [`Query`] is a [`CompositeQuery`] of
//!   linear queries joined by `UNION [ALL | DISTINCT]` and chained by `NEXT` (`NEXT` binds looser:
//!   `q1 UNION q2 NEXT q3` reads the union). `ORDER BY`, `OFFSET` and `LIMIT` belong to their own
//!   operand. A bare `UNION` is `UNION DISTINCT`; whether the operands' columns agree and whether
//!   `ALL` and `DISTINCT` are mixed is the binder's check. `UNION` or `NEXT` where no `RETURN`
//!   ends the query before it is a syntax error naming the form; `NEXT YIELD`, `EXCEPT`,
//!   `INTERSECT` and `OTHERWISE` (a contextual word, the conditional query) are "not yet
//!   supported". The expected tokens after a clause and after `RETURN`
//!   still list the stage 2a clauses only.
//! - **`CALL { }`** ([`CallClause`]): `[OPTIONAL] CALL (a, b) { .. }`, `CALL () { .. }`, `CALL (*)
//!   { .. }` and `CALL { .. }` without a scope clause (imports nothing, Neo4j Cypher 25), a
//!   pipeline stage anywhere, also first. The body is a whole composite query ending in
//!   `RETURN`; a body without `RETURN` (a unit subquery) is accepted when its last clause
//!   writes (stage 3a) and refused otherwise, an empty one is a syntax error. Cypher's
//!   importing `WITH` (a `CALL` without a scope clause whose operand of the body's first block
//!   starts with `WITH` of plain variables, or `*` alone, and nothing else) moves into
//!   [`LinearQuery::importing`]; any other first `WITH` stays a clause (the binder finds its
//!   unknown names). `IN [n CONCURRENT] TRANSACTIONS` after the body is refused (a batched
//!   write; one gql() query is one unit). `CALL folder.name(..)` is a call of a saved query
//!   (stage 3h, below); the vendor namespaces `db`, `dbms`, `apoc` and `gds` stay refused at
//!   `CALL`.
//! - **Calls of saved queries** (stage 3h, [`ProcedureCall`]): `[OPTIONAL] CALL a.b.name(args)
//!   [YIELD * | YIELD col [AS alias], .. [WHERE cond]]`, wherever a clause stands. `CALL`
//!   followed by `(` or `{` is a subquery, by a name a call (one token of lookahead: a name
//!   that can name a variable first, any name after a `.`; at most
//!   [`MAX_PROCEDURE_SEGMENTS`] segments). Without parentheses the arguments are implicit.
//!   `YIELD .. WHERE cond` is the call followed by a `FILTER`. A call that is the whole query
//!   (no other clause, no `RETURN`) is standalone ([`ProcedureCall::standalone`]): its linear
//!   query gets `RETURN *` until the resolution (`procedure.rs`) writes its columns out.
//!   Each body is one [`MAX_DEPTH`] level.
//! - **`COUNT { }`, `COLLECT { }` and whole-query bodies** (stage 2d, user decision D23; openCypher
//!   compatibility forms): `COUNT` / `COLLECT` before `{` (contextual words, any case) start a
//!   [`SubqueryExpr`] of kind [`SubqueryKind::Count`] / [`SubqueryKind::Collect`] with the
//!   bodies of `EXISTS { }`. A braced body holding a clause other than `MATCH` at its own
//!   bracket level (`OPTIONAL`, `WITH` that is not `STARTS WITH` / `ENDS WITH`, `LET`, `FILTER`,
//!   `FOR`, `UNWIND`, `RETURN`, `CALL`; a bounded token scan, [`Parser::whole_query_body`]) is a
//!   whole composite query ([`SubqueryExpr::query`]) and needs `RETURN` ("not yet supported"
//!   without one, naming its first such clause); a body of `MATCH` clauses or a pattern list,
//!   and every parenthesized body, keep the stage 2b tree and errors. The binder checks what each
//!   kind accepts.
//! - **Keywords are contextual** (lexer docs): where only a name can stand (label, property key,
//!   map key, alias, function name) a keyword is a name; as a variable it must be back-quoted.
//! - **Bounded nesting (kind `Limit`):** the recursion depth of the parser is limited to
//!   [`MAX_DEPTH`] and the height of every expression and label tree to [`MAX_HEIGHT`], so
//!   neither parsing nor any later recursive stage (binder, evaluator, `Drop`) can overflow the
//!   stack, whatever the input.

use super::ast::BinaryOp;
use super::ast::{
    CallArgs, CallClause, CallScope, CaseExpr, CaseWhen, CastTarget, CompositeQuery,
    ComprehensionForm, CountClause, DeleteClause, EdgeDirection, EdgePattern, Endpoint, Expr,
    ExprKind, FilterClause, ForClause, GroupBy, GroupStep, Identifier, ImportingWith, IndexExpr,
    InsertClause, LabelExpr, LabelExprKind, LabelItem, LetBinding, LetClause, LinearQuery,
    ListComprehension, ListPredicate, Literal, MapEntry, MapLiteral, MapProjection, MatchClause,
    MergeAction, MergeClause, NextBlock, NodePattern, OrderBy, Ordinal, OrdinalKind,
    ParenthesizedPath, PathPattern, PathSearch, PathSelector, PatternComprehension, PatternStep,
    ProcedureCall, ProjectionItem, Quantifier, Query, QueryBlock, QueryEnd, ReduceAccumulator,
    RemoveClause, RemoveItem, RemoveItemKind, ReturnClause, ReturnItem, SetClause, SetItem,
    SetItemKind, SortDirection, SortItem, Stage, SubqueryExpr, SubqueryForm, SubqueryKind,
    Subscript, TrimSide, UnaryOp, UnionKind, UnionOperand, WithClause, YieldClause, YieldItem,
};
use super::lexer::{Keyword, LexError, Span, Token, TokenKind, tokenize};
use crate::error::{GqlErrorBuilder, GqlErrorKind, GqlHelpTopic, TraverserError, gql_key};
use crate::value::temporal::TemporalKind;
use crate::value::temporal::parse::parse_extended;

/// The deepest nesting accepted: recursion levels of the parser (parentheses, `NOT`, unary
/// minus, lists, maps, `CASE`, function arguments, label expressions).
pub(crate) const MAX_DEPTH: usize = 128;

/// The greatest height of an expression or label expression tree, which bounds the recursion of
/// every later stage (and of `Drop`): a flat chain `a OR b OR ...` grows one level per operator.
pub(crate) const MAX_HEIGHT: usize = 512;

/// The clauses that may follow a clause of the pipeline, in the order the expected tokens
/// name them; a query may start with any of them too (stage 2a, design E4).
/// The namespaces of vendor procedures (`CALL db.labels()`): refused at `CALL` like every
/// vendor extension (user decision A1 of 3h.P0), never looked up in the catalog.
const VENDOR_NAMESPACES: [&str; 4] = ["db", "dbms", "apoc", "gds"];

/// The most segments of a saved query's qualified name in `CALL` (stage 3h): a folder holds at
/// most [`MAX_FOLDER_SEGMENTS`](crate::graph::definition::MAX_FOLDER_SEGMENTS) segments, then
/// the name.
pub(crate) const MAX_PROCEDURE_SEGMENTS: usize = crate::graph::definition::MAX_FOLDER_SEGMENTS + 1;

const NEXT_CLAUSES: [&str; 9] = [
    "MATCH",
    "OPTIONAL MATCH",
    "WITH",
    "LET",
    "FILTER",
    "FOR",
    "UNWIND",
    "CALL",
    "RETURN",
];

/// The alternative of the refused undirected edge forms.
const TILDE_ALTERNATIVE: &str = "edges in Graphersal are directed; use -[e]- for either direction";

/// Whether a function computes a value per row or aggregates rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FunctionKind {
    /// One value per row.
    Scalar,
    /// Aggregates rows (`DISTINCT` and, for `count`, `*` allowed).
    Aggregate,
}

/// The GQL functions Graphersal knows, by meaning (aliases share one variant).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Function {
    /// `element_id(e)`, Cypher `elementId(e)`: the element's id as a string (D15).
    ElementId,
    /// `labels(v)`: the label set in stored order.
    Labels,
    /// `type(e)`: the edge label.
    Type,
    /// `coalesce(a, b, ...)`: the first non-NULL argument.
    Coalesce,
    /// `upper(s)`, Cypher `toUpper(s)`.
    Upper,
    /// `lower(s)`, Cypher `toLower(s)`.
    Lower,
    /// `char_length(s)` / `character_length(s)`.
    CharLength,
    /// Cypher `size(x)`: the length of a string or a list.
    Size,
    /// `cardinality(list)`.
    Cardinality,
    /// `path_length(p)`, Cypher `length(p)`: the number of edges of a path.
    PathLength,
    /// `count(x)`, `count(*)`.
    Count,
    /// `sum(x)`.
    Sum,
    /// `avg(x)`.
    Avg,
    /// `min(x)`.
    Min,
    /// `max(x)`.
    Max,
    /// `collect_list(x)`, Cypher `collect(x)`.
    CollectList,
    /// `percentile_cont(x, p)`, Cypher `percentileCont(x, p)` (stage 3f).
    PercentileCont,
    /// `percentile_disc(x, p)`, Cypher `percentileDisc(x, p)` (stage 3f).
    PercentileDisc,
    // ----- stage 1c: conversions (`functions/convert.rs`) -----
    /// `CAST(x AS type)`: the strict GQL conversion; the target is in [`CallArgs::Cast`].
    Cast,
    /// Cypher `toInteger(x)` (lenient: an unconvertible string is `NULL`).
    ToInteger,
    /// Cypher `toIntegerOrNull(x)` (every failure is `NULL`).
    ToIntegerOrNull,
    /// Cypher `toFloat(x)`.
    ToFloat,
    /// Cypher `toFloatOrNull(x)`.
    ToFloatOrNull,
    /// Cypher `toBoolean(x)`.
    ToBoolean,
    /// Cypher `toBooleanOrNull(x)`.
    ToBooleanOrNull,
    /// Cypher `toString(x)`.
    ToString,
    /// Cypher `toStringOrNull(x)`.
    ToStringOrNull,
    // ----- stage 1c: strings (`functions/strings.rs`) -----
    /// `left(s, n)`: the first `n` characters.
    Left,
    /// `right(s, n)`: the last `n` characters.
    Right,
    /// Cypher `substring(s, start [, length])` (0-based).
    Substring,
    /// `trim(s)`, the SQL forms of `TRIM` ([`CallArgs::Trim`]), and GQL's list trim
    /// `trim(list, n)` (dispatched by the first argument's kind, design F13).
    Trim,
    /// `btrim(s [, chars])`.
    Btrim,
    /// `ltrim(s [, chars])`.
    Ltrim,
    /// `rtrim(s [, chars])`.
    Rtrim,
    /// Cypher `replace(s, search, replacement [, limit])`.
    Replace,
    /// Cypher `split(s, delimiter)`.
    Split,
    /// Cypher `reverse(x)`: a string or a list.
    Reverse,
    /// `byte_length(s)` / `octet_length(s)`: UTF-8 bytes.
    ByteLength,
    /// Cypher `isEmpty(x)`: a string, list or map.
    IsEmpty,
    /// `nullif(a, b)`.
    NullIf,
    // ----- stage 1c: numbers (`functions/numbers.rs`) -----
    /// `abs(x)`.
    Abs,
    /// `floor(x)`.
    Floor,
    /// `ceil(x)` / `ceiling(x)`.
    Ceil,
    /// Cypher `round(x [, precision [, mode]])`.
    Round,
    /// Cypher `sign(x)`.
    Sign,
    /// `sqrt(x)`.
    Sqrt,
    /// `exp(x)`.
    Exp,
    /// `ln(x)`: the natural logarithm.
    Ln,
    /// `log(x)` (Cypher: natural) / `log(base, x)` (GQL: general), by arity (design F12).
    Log,
    /// `log10(x)`.
    Log10,
    /// `power(x, y)`.
    Power,
    /// `mod(a, b)`.
    Mod,
    // ----- stage 1c: lists, elements, paths (`functions/lists.rs`) -----
    /// Cypher `head(list)`.
    Head,
    /// Cypher `last(list)`.
    Last,
    /// Cypher `tail(list)`.
    Tail,
    /// Cypher `range(start, end [, step])`.
    Range,
    /// Cypher `keys(x)`: a vertex's, edge's or map's keys.
    Keys,
    /// Cypher `properties(x)`: a vertex's or edge's properties as a map.
    Properties,
    /// Cypher `startNode(e)`: the stored source vertex.
    StartNode,
    /// Cypher `endNode(e)`: the stored target vertex.
    EndNode,
    /// Cypher `nodes(p)`: the vertices of a path (design D21).
    Nodes,
    /// Cypher `relationships(p)`: the edges of a path (design D21).
    Relationships,
    // ----- stage 3g: temporal functions (`functions/temporal/`) -----
    /// A temporal constructor, clock, truncation or difference (one variant for the family, so
    /// the other families' exhaustive matches stay short).
    Temporal(TemporalFunction),
}

/// The temporal types GQL constructs (stage 3g; `zoned_time` / Cypher `time` since temporal v2,
/// user decision U2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TemporalType {
    /// `date`: a calendar day (engine `Date`).
    Date,
    /// `local_time`, Cypher `localtime`: a time of day without an offset (engine `Time`).
    LocalTime,
    /// `local_datetime`, Cypher `localdatetime`: a wall-clock date and time (engine
    /// `LocalDateTime`).
    LocalDateTime,
    /// `zoned_datetime`, Cypher `datetime`: an instant with its UTC offset (engine `DateTime`).
    DateTime,
    /// `zoned_time`, Cypher `time`: a time of day with its UTC offset (engine `OffsetTime`).
    Time,
}

/// The clock a Cypher `X.statement()` / `X.transaction()` reads (both the pinned `now()`, user
/// decision U9; `X.realtime()` is refused like `rand()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Clock {
    /// `X.statement()`.
    Statement,
    /// `X.transaction()`.
    Transaction,
}

/// Cypher's `duration.between` and its `in*` forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Between {
    /// `duration.between(a, b)`: the full difference (months, days and the rest).
    Full,
    /// `duration.inMonths(a, b)`: whole months.
    InMonths,
    /// `duration.inDays(a, b)`: whole days.
    InDays,
    /// `duration.inSeconds(a, b)`: seconds and fractions.
    InSeconds,
}

/// A temporal function (stage 3g, `functions/temporal/`). The qualified Cypher names
/// (`date.truncate`, `duration.between`, ...) are [`FUNCTIONS`] rows of their own, spelled with
/// the dot; the parser reads `X.name(` as a call only when `X.name` is one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TemporalFunction {
    /// `date(..)`, `local_time(..)`, `local_datetime(..)`, `zoned_datetime(..)` and their
    /// Cypher names: from a map, a string or another temporal value; with no argument the time
    /// the query started.
    Construct(TemporalType),
    /// `duration(map | string)`.
    Duration,
    /// `X.statement([map])` / `X.transaction([map])`.
    Clock(TemporalType, Clock),
    /// `X.truncate(unit, value [, map])`.
    Truncate(TemporalType),
    /// `datetime.fromepoch(seconds, nanoseconds)`.
    FromEpoch,
    /// `datetime.fromepochmillis(milliseconds)`.
    FromEpochMillis,
    /// `duration.between(a, b)` and `duration.inMonths` / `inDays` / `inSeconds`.
    Between(Between),
}

/// One entry of [`FUNCTIONS`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct FunctionSpec {
    /// What it computes.
    pub(crate) function: Function,
    /// The accepted names, the GQL name first, Cypher aliases after (matched ASCII
    /// case-insensitively).
    pub(crate) names: &'static [&'static str],
    /// The fewest arguments.
    pub(crate) min_args: usize,
    /// The most arguments (`usize::MAX`: any number).
    pub(crate) max_args: usize,
    /// Scalar or aggregate.
    pub(crate) kind: FunctionKind,
}

impl FunctionSpec {
    /// The canonical (GQL) name.
    pub(crate) fn name(&self) -> &'static str {
        self.names.first().copied().unwrap_or("")
    }
}

const fn scalar(
    function: Function,
    names: &'static [&'static str],
    min: usize,
    max: usize,
) -> FunctionSpec {
    FunctionSpec {
        function,
        names,
        min_args: min,
        max_args: max,
        kind: FunctionKind::Scalar,
    }
}

const fn aggregate(function: Function, names: &'static [&'static str]) -> FunctionSpec {
    FunctionSpec {
        function,
        names,
        min_args: 1,
        max_args: 1,
        kind: FunctionKind::Aggregate,
    }
}

/// An aggregate of a value and a percentile (ISO GQL's binary set functions, stage 3f).
const fn binary_aggregate(function: Function, names: &'static [&'static str]) -> FunctionSpec {
    FunctionSpec {
        function,
        names,
        min_args: 2,
        max_args: 2,
        kind: FunctionKind::Aggregate,
    }
}

/// Every function of the GQL support: the one list the parser, binder and evaluator read.
pub(crate) const FUNCTIONS: &[FunctionSpec] = &[
    scalar(Function::ElementId, &["element_id", "elementId"], 1, 1),
    scalar(Function::Labels, &["labels"], 1, 1),
    scalar(Function::Type, &["type"], 1, 1),
    scalar(Function::Coalesce, &["coalesce"], 1, usize::MAX),
    scalar(Function::Upper, &["upper", "toUpper"], 1, 1),
    scalar(Function::Lower, &["lower", "toLower"], 1, 1),
    scalar(
        Function::CharLength,
        &["char_length", "character_length"],
        1,
        1,
    ),
    scalar(Function::Size, &["size"], 1, 1),
    scalar(Function::Cardinality, &["cardinality"], 1, 1),
    scalar(Function::PathLength, &["path_length", "length"], 1, 1),
    aggregate(Function::Count, &["count"]),
    aggregate(Function::Sum, &["sum"]),
    aggregate(Function::Avg, &["avg"]),
    aggregate(Function::Min, &["min"]),
    aggregate(Function::Max, &["max"]),
    aggregate(Function::CollectList, &["collect_list", "collect"]),
    // Stage 1c: appended, so the suggestions above stay the first of their distance.
    scalar(Function::Cast, &["cast"], 1, 1),
    scalar(Function::ToInteger, &["toInteger"], 1, 1),
    scalar(Function::ToIntegerOrNull, &["toIntegerOrNull"], 1, 1),
    scalar(Function::ToFloat, &["toFloat"], 1, 1),
    scalar(Function::ToFloatOrNull, &["toFloatOrNull"], 1, 1),
    scalar(Function::ToBoolean, &["toBoolean"], 1, 1),
    scalar(Function::ToBooleanOrNull, &["toBooleanOrNull"], 1, 1),
    scalar(Function::ToString, &["toString"], 1, 1),
    scalar(Function::ToStringOrNull, &["toStringOrNull"], 1, 1),
    scalar(Function::Left, &["left"], 2, 2),
    scalar(Function::Right, &["right"], 2, 2),
    scalar(Function::Substring, &["substring"], 2, 3),
    scalar(Function::Trim, &["trim"], 1, 2),
    scalar(Function::Btrim, &["btrim"], 1, 2),
    scalar(Function::Ltrim, &["ltrim"], 1, 2),
    scalar(Function::Rtrim, &["rtrim"], 1, 2),
    scalar(Function::Replace, &["replace"], 3, 4),
    scalar(Function::Split, &["split"], 2, 2),
    scalar(Function::Reverse, &["reverse"], 1, 1),
    scalar(Function::ByteLength, &["byte_length", "octet_length"], 1, 1),
    scalar(Function::IsEmpty, &["isEmpty"], 1, 1),
    scalar(Function::NullIf, &["nullif"], 2, 2),
    scalar(Function::Abs, &["abs"], 1, 1),
    scalar(Function::Floor, &["floor"], 1, 1),
    scalar(Function::Ceil, &["ceil", "ceiling"], 1, 1),
    scalar(Function::Round, &["round"], 1, 3),
    scalar(Function::Sign, &["sign"], 1, 1),
    scalar(Function::Sqrt, &["sqrt"], 1, 1),
    scalar(Function::Exp, &["exp"], 1, 1),
    scalar(Function::Ln, &["ln"], 1, 1),
    scalar(Function::Log, &["log"], 1, 2),
    scalar(Function::Log10, &["log10"], 1, 1),
    scalar(Function::Power, &["power"], 2, 2),
    scalar(Function::Mod, &["mod"], 2, 2),
    scalar(Function::Head, &["head"], 1, 1),
    scalar(Function::Last, &["last"], 1, 1),
    scalar(Function::Tail, &["tail"], 1, 1),
    scalar(Function::Range, &["range"], 2, 3),
    scalar(Function::Keys, &["keys"], 1, 1),
    scalar(Function::Properties, &["properties"], 1, 1),
    scalar(Function::StartNode, &["startNode"], 1, 1),
    scalar(Function::EndNode, &["endNode"], 1, 1),
    scalar(Function::Nodes, &["nodes"], 1, 1),
    scalar(Function::Relationships, &["relationships"], 1, 1),
    // ----- stage 3f: percentiles (ISO PERCENTILE_CONT / PERCENTILE_DISC) -----
    binary_aggregate(
        Function::PercentileCont,
        &["percentile_cont", "percentileCont"],
    ),
    binary_aggregate(
        Function::PercentileDisc,
        &["percentile_disc", "percentileDisc"],
    ),
    // ----- stage 3g: temporal functions; the ISO names first (verified against Neo4j's GQL
    // conformance synonyms: ZONED_DATETIME = datetime, LOCAL_DATETIME = localdatetime,
    // LOCAL_TIME = localtime), the Cypher names after; the qualified rows only in Cypher -----
    temporal(
        TemporalFunction::Construct(TemporalType::Date),
        &["date"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Construct(TemporalType::LocalTime),
        &["local_time", "localtime"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Construct(TemporalType::LocalDateTime),
        &["local_datetime", "localdatetime"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Construct(TemporalType::DateTime),
        &["zoned_datetime", "datetime"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Construct(TemporalType::Time),
        &["zoned_time", "time"],
        0,
        1,
    ),
    temporal(TemporalFunction::Duration, &["duration"], 1, 1),
    // ISO GQL clocks (temporal v2): written bare (`CURRENT_DATE`, `Parser::temporal_literal`);
    // with empty parentheses they are these rows.
    temporal(
        TemporalFunction::Construct(TemporalType::Date),
        &["current_date"],
        0,
        0,
    ),
    temporal(
        TemporalFunction::Construct(TemporalType::Time),
        &["current_time"],
        0,
        0,
    ),
    temporal(
        TemporalFunction::Construct(TemporalType::DateTime),
        &["current_timestamp"],
        0,
        0,
    ),
    temporal(
        TemporalFunction::Construct(TemporalType::LocalDateTime),
        &["local_timestamp"],
        0,
        0,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::Date, Clock::Statement),
        &["date.statement"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::Date, Clock::Transaction),
        &["date.transaction"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::LocalTime, Clock::Statement),
        &["localtime.statement"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::LocalTime, Clock::Transaction),
        &["localtime.transaction"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::LocalDateTime, Clock::Statement),
        &["localdatetime.statement"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::LocalDateTime, Clock::Transaction),
        &["localdatetime.transaction"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::DateTime, Clock::Statement),
        &["datetime.statement"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::DateTime, Clock::Transaction),
        &["datetime.transaction"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::Time, Clock::Statement),
        &["time.statement"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Clock(TemporalType::Time, Clock::Transaction),
        &["time.transaction"],
        0,
        1,
    ),
    temporal(
        TemporalFunction::Truncate(TemporalType::Date),
        &["date.truncate"],
        2,
        3,
    ),
    temporal(
        TemporalFunction::Truncate(TemporalType::LocalTime),
        &["localtime.truncate"],
        2,
        3,
    ),
    temporal(
        TemporalFunction::Truncate(TemporalType::LocalDateTime),
        &["localdatetime.truncate"],
        2,
        3,
    ),
    temporal(
        TemporalFunction::Truncate(TemporalType::DateTime),
        &["datetime.truncate"],
        2,
        3,
    ),
    temporal(
        TemporalFunction::Truncate(TemporalType::Time),
        &["time.truncate"],
        2,
        3,
    ),
    temporal(TemporalFunction::FromEpoch, &["datetime.fromepoch"], 2, 2),
    temporal(
        TemporalFunction::FromEpochMillis,
        &["datetime.fromepochmillis"],
        1,
        1,
    ),
    temporal(
        TemporalFunction::Between(Between::Full),
        &["duration.between"],
        2,
        2,
    ),
    temporal(
        TemporalFunction::Between(Between::InMonths),
        &["duration.inMonths"],
        2,
        2,
    ),
    temporal(
        TemporalFunction::Between(Between::InDays),
        &["duration.inDays"],
        2,
        2,
    ),
    temporal(
        TemporalFunction::Between(Between::InSeconds),
        &["duration.inSeconds"],
        2,
        2,
    ),
];

/// A scalar temporal row of [`FUNCTIONS`] (stage 3g).
const fn temporal(
    function: TemporalFunction,
    names: &'static [&'static str],
    min: usize,
    max: usize,
) -> FunctionSpec {
    scalar(Function::Temporal(function), names, min, max)
}

/// Whether `name` is a qualified temporal function (`date.truncate`, ...): the parser reads
/// `X.name(` as a call only then (else the namespaced-function refusal).
pub(crate) fn is_qualified_function(name: &str) -> bool {
    name.contains('.')
        && (lookup_function(name).is_some() || lookup_unsupported_function(name).is_some())
}

/// A function name `gql()` knows but does not support (yet): the reason and the alternative
/// instead of "unknown function" (an LLM reads the `Help:` line and retries).
pub(crate) struct UnsupportedFunction {
    /// The names, matched ASCII case-insensitively.
    pub(crate) names: &'static [&'static str],
    /// What it is, for the message (`... is not yet supported` / `... is not supported`).
    pub(crate) what: &'static str,
    /// The alternative.
    pub(crate) alternative: &'static str,
    /// Refused for good (non-deterministic) rather than not yet supported.
    pub(crate) refused: bool,
}

const fn not_yet_function(
    names: &'static [&'static str],
    what: &'static str,
    alternative: &'static str,
) -> UnsupportedFunction {
    UnsupportedFunction {
        names,
        what,
        alternative,
        refused: false,
    }
}

/// The functions outside the GQL support with a targeted error (design "In or out").
pub(crate) const NOT_YET_FUNCTIONS: &[UnsupportedFunction] = &[
    UnsupportedFunction {
        names: &["rand", "randomUUID"],
        what: "a non-deterministic function",
        alternative: "gql() functions are deterministic; sample rows with Gremlin after gql(), \
                      for example g.gql(\"MATCH (n) RETURN n\").sample(1), or coin(0.5)",
        refused: true,
    },
    not_yet_function(
        &[
            "sin", "cos", "tan", "cot", "asin", "acos", "atan", "atan2", "degrees", "radians",
            "pi", "e", "haversin",
        ],
        "a trigonometric function",
        "Gremlin math() after gql(), for example \
         g.gql(\"MATCH (n:person) RETURN n.age AS a\").select(\"a\").math(\"sin(_)\")",
    ),
    // Stage 3g: `X.realtime()` reads a clock that moves during the query (user decision U9).
    UnsupportedFunction {
        names: &[
            "date.realtime",
            "localtime.realtime",
            "time.realtime",
            "localdatetime.realtime",
            "datetime.realtime",
        ],
        what: "a clock that moves while the query runs",
        alternative: "gql() reads one clock per query: date(), localtime(), localdatetime() and \
                      datetime() with no argument, or X.statement() / X.transaction(), give the \
                      time the query started, for example datetime.statement()",
        refused: true,
    },
    not_yet_function(
        &["timestamp", "date_trunc", "datetime_trunc"],
        "a date or time function",
        "CURRENT_DATE, CURRENT_TIME, CURRENT_TIMESTAMP, LOCAL_TIME and LOCAL_TIMESTAMP (or date(), \
         localtime(), localdatetime() and datetime() with no argument) give the time the query \
         started, datetime().epochMillis its milliseconds since 1970, and X.truncate(unit, \
         value) truncates, for example date.truncate('month', date('2020-01-05'))",
    ),
    not_yet_function(
        &[
            "toIntegerList",
            "toFloatList",
            "toStringList",
            "toBooleanList",
        ],
        "a list conversion function",
        "convert the items one by one in Gremlin after gql(), for example \
         g.gql(\"MATCH (n) RETURN n.tags AS t\").select(\"t\").unfold().as_number(), or with \
         FOR in gql(), as in g.gql(\"FOR t IN ['1', '2'] RETURN collect_list(toInteger(t)) AS l\")",
    ),
    not_yet_function(
        &["normalize"],
        "Unicode normalization",
        "store normalized text, or compare with lower() / upper()",
    ),
    not_yet_function(
        &["elements"],
        "a GQL path function pending verification",
        "nodes(p) and relationships(p) return the vertices and the edges of a path",
    ),
    not_yet_function(
        &["stDev", "stDevP"],
        "a statistical aggregate function",
        "collect the values with collect_list(x) and compute it after gql()",
    ),
];

/// The constructor a bare clock word stands for (ISO GQL `CURRENT_DATE`, `CURRENT_TIME`,
/// `CURRENT_TIMESTAMP`, `LOCAL_TIME`, `LOCAL_TIMESTAMP`; temporal v2): the time the query
/// started, like the constructor with no argument. Matched ASCII case-insensitively.
fn temporal_clock(word: &str) -> Option<&'static str> {
    const CLOCKS: &[(&str, &str)] = &[
        ("current_date", "date"),
        ("current_time", "zoned_time"),
        ("current_timestamp", "zoned_datetime"),
        ("local_time", "local_time"),
        ("local_timestamp", "local_datetime"),
    ];
    CLOCKS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(word))
        .map(|(_, function)| *function)
}

/// The type a temporal literal's words name ([`temporal_literal_word`]).
#[derive(Debug, Clone, Copy)]
enum LiteralWord {
    /// One constructor whatever the text (`DATE`, `DURATION`, `LOCAL TIME`, ...).
    Fixed(&'static str),
    /// `TIME`: zoned with an offset in the text, local without.
    Time,
    /// `DATETIME` / `TIMESTAMP`: zoned with an offset or a zone in the text, local without.
    DateTime,
    /// `ZONED TIME` / `ZONED DATETIME` / `ZONED TIMESTAMP`: the text must hold an offset or a
    /// zone (checked by reading it as the local kind).
    Zoned(&'static str, TemporalKind),
}

/// The literal type of one or two words before a string (`DATE`, `ZONED TIME`, ...), matched
/// ASCII case-insensitively; `None` for any other words.
fn temporal_literal_word(first: &str, second: Option<&str>) -> Option<LiteralWord> {
    let is = |word: &str, name: &str| word.eq_ignore_ascii_case(name);
    let date_time = |word: &str| is(word, "datetime") || is(word, "timestamp");
    match second {
        None if is(first, "date") => Some(LiteralWord::Fixed("date")),
        None if is(first, "duration") => Some(LiteralWord::Fixed("duration")),
        None if is(first, "time") => Some(LiteralWord::Time),
        None if date_time(first) => Some(LiteralWord::DateTime),
        Some(second) if is(first, "local") && is(second, "time") => {
            Some(LiteralWord::Fixed("local_time"))
        }
        Some(second) if is(first, "local") && date_time(second) => {
            Some(LiteralWord::Fixed("local_datetime"))
        }
        Some(second) if is(first, "zoned") && is(second, "time") => {
            Some(LiteralWord::Zoned("zoned_time", TemporalKind::Time))
        }
        Some(second) if is(first, "zoned") && date_time(second) => Some(LiteralWord::Zoned(
            "zoned_datetime",
            TemporalKind::LocalDateTime,
        )),
        _ => None,
    }
}

/// Whether a literal's text holds an offset or a zone: it does not read as the local `kind`
/// (`Time` or `LocalDateTime`), whose reader refuses exactly that. A text that reads as
/// neither goes to the zoned constructor, whose error then names the text (22007).
fn has_zone(kind: TemporalKind, text: &str) -> bool {
    parse_extended(kind, text).is_err()
}

/// Cypher's list functions that bind a variable inside the call (stage 2d, D23): the predicate,
/// or `None` for `reduce`; `None` outside them. Matched ASCII case-insensitively. They are no
/// [`FUNCTIONS`] entries: their arguments are no expression list.
pub(crate) fn list_function(name: &str) -> Option<Option<ListPredicate>> {
    [
        ("all", Some(ListPredicate::All)),
        ("any", Some(ListPredicate::Any)),
        ("none", Some(ListPredicate::None)),
        ("single", Some(ListPredicate::Single)),
        ("reduce", None),
    ]
    .into_iter()
    .find(|(spelling, _)| spelling.eq_ignore_ascii_case(name))
    .map(|(_, form)| form)
}

/// The not yet supported function spelled `name`, if any.
pub(crate) fn lookup_unsupported_function(name: &str) -> Option<&'static UnsupportedFunction> {
    NOT_YET_FUNCTIONS
        .iter()
        .find(|f| f.names.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

/// The function spelled `name` (ASCII case-insensitive), if any.
pub(crate) fn lookup_function(name: &str) -> Option<&'static FunctionSpec> {
    FUNCTIONS
        .iter()
        .find(|spec| spec.names.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

/// Parses `query` into its syntax tree.
pub(crate) fn parse(query: &str) -> Result<Query, TraverserError> {
    let tokens = tokenize(query).map_err(|e| lex_error(e).into_error(query))?;
    Parser::new(query, tokens)
        .query()
        .map_err(|e| e.into_error(query))
}

fn lex_error(e: LexError) -> GqlErrorBuilder {
    GqlErrorBuilder::new(GqlErrorKind::Syntax, e.span.start..e.span.end, e.message())
}

type PResult<T> = Result<T, Box<GqlErrorBuilder>>;

fn err(kind: GqlErrorKind, span: Span, message: impl Into<String>) -> GqlErrorBuilder {
    GqlErrorBuilder::new(kind, span.start..span.end, message)
}

/// Binding power of the infix operators (higher binds tighter).
const BP_OR: u8 = 1;
const BP_XOR: u8 = 2;
const BP_AND: u8 = 3;
const BP_NOT: u8 = 4;
const BP_COMPARE: u8 = 5;
const BP_PREDICATE: u8 = 6;
const BP_ADD: u8 = 7;
const BP_MUL: u8 = 8;
/// Cypher `^` (stage 3f): tighter than `*`, looser than a unary minus (`-3 ^ 2` is `9.0`).
const BP_POW: u8 = 9;
const BP_UNARY: u8 = 10;

/// What follows an operand in an expression.
#[derive(Clone, Copy)]
enum Infix {
    Binary(BinaryOp, u8),
    /// `<-` read as `<` and a unary minus.
    LtMinus,
    Is,
    StartsWith,
    EndsWith,
}

/// The inside of a node or edge pattern.
struct Filler {
    variable: Option<Identifier>,
    labels: Option<LabelExpr>,
    properties: Option<MapLiteral>,
    where_clause: Option<Expr>,
    /// Cypher's `*m..n` (edges only).
    quantifier: Option<Quantifier>,
}

struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token<'a>>,
    pos: usize,
    eof: Token<'a>,
    /// The span of the last consumed token.
    last: Span,
    /// Current recursion depth.
    depth: usize,
    /// A minus read from a `<-` token, applied to the next operand.
    pending_minus: Option<Span>,
    /// Variables declared in patterns, in order (for the missing-`RETURN` alternative).
    variables: Vec<String>,
    /// The greatest height of an expression or label tree parsed by [`Parser::expr`] or a
    /// pattern filler since the innermost enclosing subquery began: the height of a
    /// [`SubqueryExpr`] is one more, so the `MAX_HEIGHT` bound covers its body too.
    inner_height: usize,
    /// How many brackets (`(`, `[`, `{`) the consumed tokens leave open.
    open: usize,
    /// While the list or the `WHERE` of a comprehension is parsed: the [`Parser::open`] count
    /// inside its `[`. A `|` at that level ends the part instead of continuing a label
    /// expression.
    bar_ends: Option<usize>,
    /// The keyword of every write clause parsed so far, in text order (its length counts them:
    /// whether a clause, a `CALL` body or a `UNION` operand writes).
    writes: Vec<Span>,
    /// While a subquery expression or a comprehension is parsed: what it is, for the refusal
    /// of a write clause inside it (design W3).
    write_ban: Option<&'static str>,
}

/// How an edge ahead of a node pattern in an expression reads (the pattern-predicate lookahead).
#[derive(Clone, Copy, PartialEq, Eq)]
enum EdgeAhead {
    /// It contains `->` (or is `<->`): no expression operator reads it, so a pattern follows.
    Decisive,
    /// `--`, `<--` (the two characters adjacent) or a bracketed edge `-[..]-` / `<-[..]-`: a
    /// pattern when a node pattern follows it.
    Strong,
    /// `-` or `<-` alone, or `- -` with a space: arithmetic or a comparison unless a strong or
    /// decisive edge follows later in the chain.
    Weak,
}

/// Where a (composite) query is parsed: what ends it and what a body without `RETURN` means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Body {
    /// The whole query (ends at the end of input or `;`).
    Top,
    /// The body of a `CALL { }` (ends at `}`; it needs a `RETURN`).
    Call,
    /// A whole-query body of `EXISTS` / `COUNT` / `COLLECT` (ends at `}`), with the subquery's
    /// kind for messages.
    Subquery(SubqueryKind),
}

/// The body of a [`SubqueryExpr`]: `MATCH` clauses, or a whole query.
type SubqueryBody = (Vec<MatchClause>, Option<Box<CompositeQuery>>);

/// How many edges the pattern-predicate lookahead follows through a chain of weak edges before
/// it decides on an expression (a pattern this long is refused by the binder anyway).
const PREDICATE_LOOKAHEAD_EDGES: usize = 64;

/// The words that open a GQL path mode or path search prefix (`WALK`, `TRAIL`, `SIMPLE`,
/// `ACYCLIC`, `ANY [SHORTEST]`, `ALL [SHORTEST]`); `SHORTEST` is a keyword. Inside a
/// parenthesized path pattern they are "not yet supported" (E17).
const PATH_PREFIX_WORDS: &[&str] = &["WALK", "TRAIL", "SIMPLE", "ACYCLIC", "ANY", "ALL"];

/// What a parenthesized path pattern holds that is not yet supported (E17).
#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupNotYet {
    /// A parenthesized path pattern inside another one.
    Nested,
    /// A quantified edge in the body.
    QuantifiedEdge,
    /// `( p = ... )`.
    PathVariable,
    /// `( TRAIL ... )` and the other path modes and search prefixes.
    PathMode,
    /// `( (a)-->(b), (c)-->(d) )`.
    SeveralPatterns,
    /// `( (a)-->(b) | (c)-->(d) )`, `|+|`.
    Alternation,
    /// A body without an edge, `( (a) WHERE .. )`.
    NoEdge,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, tokens: Vec<Token<'a>>) -> Self {
        let end = Span {
            start: src.len(),
            end: src.len(),
            line: 1,
            column: 1,
        };
        let eof = tokens.last().cloned().unwrap_or(Token {
            kind: TokenKind::Eof,
            span: end,
            text: "",
        });
        let first = tokens.first().map_or(end, |t| t.span);
        Parser {
            src,
            tokens,
            pos: 0,
            eof,
            last: Span {
                end: first.start,
                ..first
            },
            depth: 0,
            pending_minus: None,
            variables: Vec::new(),
            inner_height: 0,
            open: 0,
            bar_ends: None,
            writes: Vec::new(),
            write_ban: None,
        }
    }

    // ----- token access -----

    fn peek(&self) -> &Token<'a> {
        self.nth(0)
    }

    fn nth(&self, n: usize) -> &Token<'a> {
        self.tokens
            .get(self.pos.saturating_add(n))
            .unwrap_or(&self.eof)
    }

    fn advance(&mut self) -> Token<'a> {
        let token = self.peek().clone();
        if self.pos < self.tokens.len() && token.kind != TokenKind::Eof {
            self.pos += 1;
        }
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                self.open = self.open.saturating_add(1);
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                self.open = self.open.saturating_sub(1);
            }
            _ => {}
        }
        self.last = token.span;
        token
    }

    fn at(&self, kind: &TokenKind) -> bool {
        std::mem::discriminant(&self.peek().kind) == std::mem::discriminant(kind)
    }

    fn at_kw(&self, keyword: Keyword) -> bool {
        self.peek().keyword() == Some(keyword)
    }

    fn eat(&mut self, kind: &TokenKind) -> Option<Span> {
        self.at(kind).then(|| self.advance().span)
    }

    fn eat_kw(&mut self, keyword: Keyword) -> Option<Span> {
        self.at_kw(keyword).then(|| self.advance().span)
    }

    fn expect(&mut self, kind: &TokenKind, expected: &[&str]) -> PResult<Span> {
        match self.eat(kind) {
            Some(span) => Ok(span),
            None => Err(self.unexpected(expected)),
        }
    }

    fn expect_kw(&mut self, keyword: Keyword, expected: &[&str]) -> PResult<Span> {
        match self.eat_kw(keyword) {
            Some(span) => Ok(span),
            None => Err(self.unexpected(expected)),
        }
    }

    /// A name where only a name can stand: identifiers, back-quoted identifiers, keywords.
    fn expect_name(&mut self, expected: &[&str]) -> PResult<Identifier> {
        match self.peek().name() {
            Some(name) => {
                let name = name.to_string();
                let span = self.advance().span;
                Ok(Identifier { name, span })
            }
            None => Err(self.unexpected(expected)),
        }
    }

    // ----- errors -----

    /// The error for an unexpected current token: a targeted one when the token names a refused
    /// or not yet supported construct, else a syntax error with the expected tokens and a "did
    /// you mean" for a misspelt keyword.
    fn unexpected(&self, expected: &[&str]) -> Box<GqlErrorBuilder> {
        if let Some(e) = self.construct_error() {
            return e;
        }
        let token = self.peek();
        let mut builder = err(
            GqlErrorKind::Syntax,
            token.span,
            format!("unexpected {}", describe(token)),
        )
        .expected(expected.iter().copied());
        if token.kind == TokenKind::Ident
            && let Some(suggestion) = suggest_keyword(token.text, expected)
        {
            builder = builder.suggestion(suggestion);
        }
        // A keyword written in lower or mixed case where a name could stand is likely meant as a
        // name (`order`, `end`); upper case is likely a misplaced clause.
        if let TokenKind::Keyword(_) = token.kind
            && token.text != token.text.to_ascii_uppercase()
            && expected
                .iter()
                .any(|e| *e == "an expression" || *e == "a variable")
        {
            builder = builder.alternative(format!(
                "{} is a keyword; to use it as a name, write it back-quoted: `{}`",
                token.text, token.text
            ));
        }
        Box::new(builder)
    }

    /// A targeted error when the current token starts a refused or not yet supported construct.
    fn construct_error(&self) -> Option<Box<GqlErrorBuilder>> {
        let token = self.peek();
        let span = token.span;
        let text = token.text.to_ascii_uppercase();
        // `GROUP BY`: the grouping keys are the items without an aggregate.
        if token.kind == TokenKind::Ident
            && text == "GROUP"
            && self.nth(1).text.eq_ignore_ascii_case("BY")
        {
            let b = err(
                GqlErrorKind::Syntax,
                span.to(self.nth(1).span),
                "GROUP BY is not needed: grouping is implicit, the RETURN or WITH items without \
                 an aggregate are the grouping keys",
            )
            .alternative(
                "remove GROUP BY and list the keys as items next to the aggregates, as in \
                 MATCH (p:person)-[:created]->(s) RETURN p.name, count(s)",
            );
            return Some(Box::new(b));
        }
        // `OTHERWISE` (ISO GQL's conditional query, `q1 OTHERWISE q2`) is no keyword of the
        // lexer: a contextual word where it cannot be a name.
        if token.kind == TokenKind::Ident && text == "OTHERWISE" {
            let b = err(
                GqlErrorKind::NotYet,
                span,
                "OTHERWISE (a conditional query) is not yet supported in this version",
            )
            .alternative(
                "take the first non-empty result in Gremlin with coalesce(), for example \
                 g.inject(1).coalesce(__.v().has_label(\"robot\"), \
                 __.v().has_label(\"person\")).values(\"name\")",
            );
            return Some(Box::new(b));
        }
        if token.kind == TokenKind::Ident
            && let Some(e) = self.word_construct_error(&text)
        {
            return Some(e);
        }
        let refused = |message: String, alternative: &str| {
            let mut b = err(GqlErrorKind::Refused, span, message);
            if !alternative.is_empty() {
                b = b.alternative(alternative);
            }
            Some(Box::new(b))
        };
        let not_yet = |what: &str, alternative: &str| {
            let mut b = err(
                GqlErrorKind::NotYet,
                span,
                format!("{what} is not yet supported in this version"),
            );
            if !alternative.is_empty() {
                b = b.alternative(alternative);
            }
            Some(Box::new(b))
        };
        match token.kind {
            TokenKind::Tilde | TokenKind::TildeLeft | TokenKind::TildeRight => {
                return refused(
                    format!("undirected edges (`{}`) are not supported", token.text),
                    TILDE_ALTERNATIVE,
                );
            }
            TokenKind::Keyword(_) => {}
            _ => return None,
        }
        match token.keyword()? {
            keyword @ (Keyword::Insert | Keyword::Create) => {
                if keyword == Keyword::Create
                    && let Some(e) = self.catalog_create()
                {
                    return Some(e);
                }
                // Elsewhere a write clause where it cannot stand is a plain syntax error.
                self.write_ban
                    .map(|place| self.banned_write(span, &text, place))
            }
            // `SET` / `REMOVE` (stage 3c), `DELETE` (stage 3d): where no clause can stand, a
            // plain syntax error.
            Keyword::Set | Keyword::Remove | Keyword::Delete => self
                .write_ban
                .map(|place| self.banned_write(span, &text, place)),
            Keyword::Detach | Keyword::Nodetach => self.write_ban.map(|place| {
                let (whole, what) = self.delete_keywords();
                self.banned_write(whole, &what, place)
            }),
            // `MERGE` (stage 3e): where no clause can stand, a plain syntax error.
            Keyword::Merge => self
                .write_ban
                .map(|place| self.banned_write(span, &text, place)),
            // An inline `CALL { }` / `CALL (..) { }` where no clause stands: a plain syntax error.
            Keyword::Call if matches!(self.nth(1).kind, TokenKind::LBrace | TokenKind::LParen) => {
                None
            }
            Keyword::Call | Keyword::Yield => refused(
                format!("{text}: procedure calls are vendor extensions, not part of GQL"),
                "write what the procedure does as Gremlin steps, for example \
                 g.v().label().dedup() instead of CALL db.labels(), or save it as a query in \
                 GQL and call that one, CALL folder.name(args), which runs a saved query of \
                 the graph's catalog",
            ),
            Keyword::Show => refused(
                "SHOW commands are vendor extensions, not part of GQL".into(),
                "",
            ),
            Keyword::Use => refused(
                "USE is not supported: gql() runs on the graph of its traversal source".into(),
                "",
            ),
            Keyword::Cypher => not_yet("a CYPHER version prefix", "remove the prefix"),
            Keyword::Next | Keyword::Union => {
                let b = err(
                    GqlErrorKind::Syntax,
                    span,
                    format!("{text} must follow a complete query that ends with RETURN"),
                )
                .alternative(if text == "NEXT" {
                    "end the statement before NEXT with RETURN, for example \
                     MATCH (p:person) RETURN p NEXT MATCH (p)-[:created]->(s) RETURN s.name"
                } else {
                    "end each query of the UNION with RETURN, for example \
                     MATCH (p:person) RETURN p.name AS name \
                     UNION MATCH (s:software) RETURN s.name AS name"
                });
                Some(Box::new(b))
            }
            Keyword::Except | Keyword::Intersect => not_yet(
                &text,
                "combine the results in Gremlin, for example \
                 g.v().union(__.has_label(\"person\"), __.has_label(\"software\"))",
            ),
            Keyword::Shortest => Some(Box::new(
                err(
                    GqlErrorKind::Syntax,
                    span,
                    "SHORTEST starts a path search, which stands before a path pattern in MATCH",
                )
                .alternative(
                    "write it after MATCH (and after p =), as in MATCH p = SHORTEST 2 \
                     (a)-[:knows]->+(b) RETURN p",
                ),
            )),
            Keyword::Nulls => not_yet(
                "NULLS FIRST / NULLS LAST",
                "NULLs sort last ascending and first descending",
            ),
            _ => None,
        }
    }

    /// A targeted error at a contextual word that starts a construct outside the support:
    /// Cypher's `FOREACH` (not yet: `FOR` and a write clause) and `LOAD CSV` (a vendor import).
    fn word_construct_error(&self, text: &str) -> Option<Box<GqlErrorBuilder>> {
        let span = self.peek().span;
        if text == "FOREACH" && self.nth(1).kind == TokenKind::LParen {
            return Some(self.not_yet(
                span,
                "FOREACH",
                "write FOR x IN <list> followed by the write clause, for example \
                 FOR name IN ['ann', 'bob'] INSERT (:person {name: name}). DELETE takes a \
                 list itself, as in MATCH p = (:person)-[:knows]->() DETACH DELETE nodes(p)",
            ));
        }
        // Gremlin's `drop()` written as a clause, `DROP n` (catalog statements aside).
        let catalog = [
            "GRAPH",
            "INDEX",
            "CONSTRAINT",
            "TYPE",
            "SCHEMA",
            "VIEW",
            "TABLE",
        ];
        if text == "DROP"
            && self.nth(1).name().is_some()
            && !catalog.iter().any(|word| is_word(self.nth(1), word))
        {
            let fixed = self
                .rewritten(span, "DETACH DELETE")
                .unwrap_or_else(|| format!("DETACH DELETE {}", self.nth(1).text));
            let b = err(
                GqlErrorKind::Syntax,
                span,
                "GQL has no DROP clause: DELETE removes nodes and edges",
            )
            .alternative(format!(
                "write DETACH DELETE (the GQL form of the Gremlin step drop()), as in {fixed}"
            ))
            .topic(GqlHelpTopic::Delete);
            return Some(Box::new(b));
        }
        if text == "LOAD" && is_word(self.nth(1), "CSV") {
            let b = err(
                GqlErrorKind::Refused,
                span.to(self.nth(1).span),
                "LOAD CSV is a vendor extension, not part of GQL",
            )
            .alternative(
                "import the file with the host's import (GraphSON, GraphML), or pass its rows \
                 as a list parameter, for example FOR row IN $rows INSERT (:person {name: \
                 row.name})",
            );
            return Some(Box::new(b));
        }
        None
    }

    /// The refusal of a catalog or administration command spelt with `CREATE` (`CREATE INDEX`,
    /// `CREATE CONSTRAINT`, `CREATE GRAPH`, `CREATE OR REPLACE ..`, Neo4j's `CREATE DATABASE`
    /// ..., P0 C4), at `CREATE`: a word follows it that starts no pattern (`(` or `p =`).
    fn catalog_create(&self) -> Option<Box<GqlErrorBuilder>> {
        let create = self.peek().span;
        let next = self.nth(1);
        let named = match next.kind {
            TokenKind::Ident => self.nth(2).kind != TokenKind::Eq,
            TokenKind::Keyword(Keyword::Or) => true,
            _ => false,
        };
        if !named {
            return None;
        }
        let word = next.text.to_ascii_uppercase();
        let mut span = create.to(next.span);
        if word == "OR" && is_word(self.nth(2), "REPLACE") {
            span = create.to(self.nth(2).span);
        }
        const INDEX_WORDS: &[&str] = &[
            "INDEX", "TEXT", "RANGE", "FULLTEXT", "VECTOR", "POINT", "LOOKUP", "BTREE",
        ];
        let (message, alternative) = if INDEX_WORDS.contains(&word.as_str()) {
            (
                format!("CREATE {word} is a catalog command, not part of a gql() query"),
                "create a property index with g.create_index(#{label: \"person\", key: \
                 \"age\"}); every query that can use it then does",
            )
        } else if word == "CONSTRAINT" {
            (
                "CREATE CONSTRAINT is a schema command, not part of a gql() query".to_string(),
                "declare the rule in the graph schema with g.set_schema(..), for example a \
                 required property or the type of a property",
            )
        } else if matches!(word.as_str(), "GRAPH" | "PROPERTY" | "SCHEMA" | "OR") {
            (
                format!(
                    "{} is a catalog command: gql() runs on the graph of its traversal source",
                    self.text(span).to_ascii_uppercase()
                ),
                "create the graph in the host application and run gql() on its traversal \
                 source",
            )
        } else {
            (
                format!("CREATE {word} is a vendor administration command, not part of GQL"),
                "",
            )
        };
        let mut b = err(GqlErrorKind::Refused, span, message);
        if !alternative.is_empty() {
            b = b.alternative(alternative);
        }
        Some(Box::new(b))
    }

    /// The refusal of a write clause (`what`, as written in upper case) inside `place`, a
    /// subquery expression or a comprehension, which only read (design W3).
    fn banned_write(&self, span: Span, what: &str, place: &str) -> Box<GqlErrorBuilder> {
        const CREATED: &str = "WHERE EXISTS { (p)-[:created]->() }";
        let (condition, change, topic) = match what {
            // The INSERT form stays in the example: every write clause stands there.
            "SET" => (
                CREATED,
                "SET p.maker = true INSERT (:maker {name: p.name})".to_string(),
                GqlHelpTopic::Set,
            ),
            "REMOVE" => (
                CREATED,
                "REMOVE p.age INSERT (:maker {name: p.name})".to_string(),
                GqlHelpTopic::Set,
            ),
            // The INSERT example (every write clause stands there), the MERGE advice.
            "MERGE" => (
                CREATED,
                "INSERT (:maker {name: p.name})".to_string(),
                GqlHelpTopic::Merge,
            ),
            "DETACH DELETE" => (
                CREATED,
                "INSERT (:maker {name: p.name}) DETACH DELETE p".to_string(),
                GqlHelpTopic::Delete,
            ),
            // A node without edges, so the DELETE as written runs.
            "DELETE" | "NODETACH DELETE" => (
                "WHERE NOT EXISTS { (p)--() }",
                format!("INSERT (:maker {{name: p.name}}) {what} p"),
                GqlHelpTopic::Delete,
            ),
            _ => (
                CREATED,
                "INSERT (:maker {name: p.name})".to_string(),
                GqlHelpTopic::Insert,
            ),
        };
        let b = err(
            GqlErrorKind::Syntax,
            span,
            format!("{what} inside {place}: a subquery expression or a comprehension cannot write"),
        )
        .alternative(format!(
            "write the change as a clause of the query itself, after the clauses that find \
             its rows, for example g.gql(\"MATCH (p:person) {condition} {change}\")"
        ))
        .topic(topic);
        Box::new(b)
    }

    /// At `DETACH` / `NODETACH` (or `DELETE`): the span of the keywords up to `DELETE` and their
    /// upper-case text (`DETACH DELETE`).
    fn delete_keywords(&self) -> (Span, String) {
        let token = self.peek();
        let text = token.text.to_ascii_uppercase();
        if token.keyword() == Some(Keyword::Delete) {
            return (token.span, text);
        }
        let mut whole = token.span;
        if self.nth(1).keyword() == Some(Keyword::Delete) {
            whole = whole.to(self.nth(1).span);
        }
        (whole, format!("{text} DELETE"))
    }

    fn not_yet(&self, span: Span, what: &str, alternative: &str) -> Box<GqlErrorBuilder> {
        let mut b = err(
            GqlErrorKind::NotYet,
            span,
            format!("{what} is not yet supported in this version"),
        );
        if !alternative.is_empty() {
            b = b.alternative(alternative);
        }
        Box::new(b)
    }

    fn syntax(&self, span: Span, message: impl Into<String>) -> Box<GqlErrorBuilder> {
        Box::new(err(GqlErrorKind::Syntax, span, message))
    }

    fn enter(&mut self) -> PResult<()> {
        if self.depth >= MAX_DEPTH {
            return Err(self.too_deep(self.peek().span));
        }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn too_deep(&self, span: Span) -> Box<GqlErrorBuilder> {
        Box::new(err(
            GqlErrorKind::Limit,
            span,
            format!("the query nests deeper than {MAX_DEPTH} levels"),
        ))
    }

    /// The height of a new tree node over children of height `child`; an error past the limit.
    fn height(&self, child: usize, span: Span) -> PResult<usize> {
        let height = child.saturating_add(1);
        if height > MAX_HEIGHT {
            let b = err(
                GqlErrorKind::Limit,
                span,
                format!("the expression is too large: its operator tree is deeper than {MAX_HEIGHT} levels"),
            )
            .alternative(
                "split long AND / OR chains, and test many alternatives with IN, for example \
                 p.name IN ['marko', 'vadas']",
            );
            return Err(Box::new(b));
        }
        Ok(height)
    }

    // ----- query and clauses -----

    // The functions from `query` down to `return_clause` are thin and pass boxes (module rule
    // "Bounded recursion"): their frames lie under every nested expression of the first linear
    // query, so the large values are built in functions called after the deep part returns.

    fn query(&mut self) -> PResult<Query> {
        let body = self.composite(Body::Top)?;
        self.finish_query(body)
    }

    /// The end of the whole query after its statements: an optional `;`, then the end of input.
    fn finish_query(&mut self, body: Box<CompositeQuery>) -> PResult<Query> {
        self.eat(&TokenKind::Semicolon);
        if !self.at(&TokenKind::Eof) {
            return Err(self.after_query(&body, Body::Top));
        }
        Ok(Query {
            source: self.src.to_string(),
            body,
        })
    }

    /// `block (NEXT block)*`: a whole query, at the top level or as a body.
    fn composite(&mut self, ctx: Body) -> PResult<Box<CompositeQuery>> {
        let first = self.block(ctx)?;
        self.composite_rest(first, ctx)
    }

    /// The `NEXT` blocks of a [`CompositeQuery`] after its first block.
    fn composite_rest(
        &mut self,
        first: Box<QueryBlock>,
        ctx: Body,
    ) -> PResult<Box<CompositeQuery>> {
        let start = first.span;
        let mut next = Vec::new();
        while let Some(keyword) = self.eat_kw(Keyword::Next) {
            if self.at_kw(Keyword::Yield) {
                return Err(self.not_yet(
                    keyword.to(self.peek().span),
                    "NEXT YIELD",
                    "leave YIELD out: the statement after NEXT reads every column the RETURN \
                     before it returns, by name",
                ));
            }
            let block = *self.block(ctx)?;
            next.push(NextBlock { keyword, block });
        }
        Ok(Box::new(CompositeQuery {
            first: *first,
            next,
            span: start.to(self.last),
        }))
    }

    /// `linear (UNION [ALL | DISTINCT] linear)*`.
    fn block(&mut self, ctx: Body) -> PResult<Box<QueryBlock>> {
        let writes = self.writes.len();
        let first = self.linear(ctx)?;
        let wrote = (self.writes.len() > writes).then_some(writes);
        self.block_rest(first, wrote, ctx)
    }

    /// The rest of a [`QueryBlock`] after its first operand: `(UNION [ALL | DISTINCT] linear)*`.
    /// `wrote`: the index in [`Parser::writes`] of the first write clause of the first operand.
    fn block_rest(
        &mut self,
        first: Box<LinearQuery>,
        wrote: Option<usize>,
        ctx: Body,
    ) -> PResult<Box<QueryBlock>> {
        let start = first.span;
        // The names of one operand are not in scope in the next (missing-RETURN advice).
        let base = self.variables.len();
        let mut unions = Vec::new();
        if let Some(index) = wrote
            && self.at_kw(Keyword::Union)
        {
            return Err(self.union_write(index));
        }
        while let Some(union) = self.eat_kw(Keyword::Union) {
            let (kind, keyword) = if is_word(self.peek(), "ALL") {
                (UnionKind::All, union.to(self.advance().span))
            } else if let Some(distinct) = self.eat_kw(Keyword::Distinct) {
                (UnionKind::Distinct, union.to(distinct))
            } else {
                (UnionKind::Distinct, union)
            };
            self.variables.truncate(base);
            let writes = self.writes.len();
            let query = *self.linear(ctx)?;
            if self.writes.len() > writes {
                return Err(self.union_write(writes));
            }
            unions.push(UnionOperand {
                kind,
                keyword,
                query,
            });
        }
        Ok(Box::new(QueryBlock {
            first: *first,
            unions,
            span: start.to(self.last),
        }))
    }

    /// The "not yet" error for a `UNION` operand that writes (design W3), at its first write
    /// clause (`index` in [`Parser::writes`]).
    fn union_write(&self, index: usize) -> Box<GqlErrorBuilder> {
        let span = self.writes.get(index).copied().unwrap_or(self.peek().span);
        self.not_yet(
            span,
            &format!(
                "{} in an operand of UNION",
                self.text(span).to_ascii_uppercase()
            ),
            "run the query that writes on its own, before or after the UNION query",
        )
    }

    /// A linear query: the clause pipeline, then `RETURN` and its tail, `FINISH`, or nothing
    /// after a last clause that writes (design W2).
    fn linear(&mut self, ctx: Body) -> PResult<Box<LinearQuery>> {
        // Thin on purpose (module rule "Bounded recursion"): every clause and every error is
        // parsed in a function of its own, so this frame stays small under nested bodies.
        let start = self.peek().span;
        let mut matches = Vec::new();
        let mut stages = Vec::new();
        // The first clause that is not a plain MATCH, for a subquery body without RETURN.
        let mut other: Option<Span> = None;
        // Whether the last clause writes (an INSERT, a CALL whose body writes).
        let mut last_writes = false;
        loop {
            let writes = self.writes.len();
            if !self.pipeline_clause(&mut matches, &mut stages, &mut other)? {
                break;
            }
            last_writes = self.writes.len() > writes;
        }
        if self.at_kw(Keyword::Return) {
            return self.result_statement(start, matches, stages);
        }
        if let Some(standalone) = self.standalone_call(ctx, &matches, &mut stages) {
            // Its result is every yielded column: `RETURN *` until the resolution writes the
            // columns out (or `FINISH` for a saved query without columns).
            let mut linear = self.without_result(start, matches, stages, None);
            linear.ret.star = Some(standalone);
            linear.ret.span = standalone;
            return Ok(linear);
        }
        if !matches!(ctx, Body::Subquery(_)) && is_word(self.peek(), "FINISH") {
            return self.finish_statement(start, matches, stages, ctx);
        }
        if last_writes && self.at_query_end(ctx) {
            return Ok(self.without_result(start, matches, stages, None));
        }
        if let Some(call) = self.void_call_end(ctx, &mut stages) {
            // `RETURN *` until the resolution writes `FINISH` for the VOID saved query.
            let mut linear = self.without_result(start, matches, stages, None);
            linear.ret.star = Some(call);
            linear.ret.span = call;
            return Ok(linear);
        }
        Err(self.missing_clause(ctx, &stages, &matches, other))
    }

    /// A last clause that is a call of a saved query without `YIELD` (stage 3h) at the end of
    /// the query or of a `CALL { }` body: like a last clause that writes (design W2), it may
    /// end the query without a result statement, as in Neo4j. Marks the call
    /// [`ProcedureCall::ends_query`] and returns its span; only a VOID call (of a saved query
    /// without `RETURN`) can end a query, which the resolution checks.
    #[inline(never)]
    fn void_call_end(&self, ctx: Body, stages: &mut [Stage]) -> Option<Span> {
        if !matches!(ctx, Body::Top | Body::Call) || !self.at_query_end(ctx) {
            return None;
        }
        let Some(Stage::Procedure(call)) = stages.last_mut() else {
            return None;
        };
        if call.yields.is_some() {
            return None;
        }
        call.ends_query = true;
        Some(call.span)
    }

    /// Whether the current token ends a query or body of `ctx`: the end of input or `;` at the
    /// top, `}` in a body.
    fn at_query_end(&self, ctx: Body) -> bool {
        match ctx {
            Body::Top => matches!(self.peek().kind, TokenKind::Eof | TokenKind::Semicolon),
            Body::Call | Body::Subquery(_) => self.at(&TokenKind::RBrace),
        }
    }

    /// `FINISH` (ISO GQL), at the word: the linear query ends without a result.
    fn finish_statement(
        &mut self,
        start: Span,
        matches: Vec<MatchClause>,
        stages: Vec<Stage>,
        ctx: Body,
    ) -> PResult<Box<LinearQuery>> {
        let word = self.advance().span;
        if !self.at_query_end(ctx) {
            let end = if ctx == Body::Top {
                "end of input"
            } else {
                "`}`"
            };
            let b = err(
                GqlErrorKind::Syntax,
                self.peek().span,
                format!(
                    "unexpected {} after FINISH: FINISH ends the query",
                    describe(self.peek())
                ),
            )
            .expected([end]);
            return Err(Box::new(b));
        }
        Ok(self.without_result(start, matches, stages, Some(word)))
    }

    /// A linear query without a result statement ([`LinearQuery::end`]): `finish` is the span
    /// of `FINISH`, `None` after a last clause that writes.
    fn without_result(
        &self,
        start: Span,
        matches: Vec<MatchClause>,
        stages: Vec<Stage>,
        finish: Option<Span>,
    ) -> Box<LinearQuery> {
        let span = finish.unwrap_or(Span {
            start: self.last.end,
            ..self.last
        });
        Box::new(LinearQuery {
            matches,
            stages,
            ret: ReturnClause {
                distinct: false,
                star: None,
                items: Vec::new(),
                group_by: None,
                span,
            },
            order_by: None,
            offset: None,
            limit: None,
            importing: None,
            span: start.to(self.last),
        })
    }

    /// One clause of the pipeline before `RETURN`, when the current token starts one (`false`
    /// otherwise). `other` records the keywords of the first clause that is not a plain `MATCH`.
    fn pipeline_clause(
        &mut self,
        matches: &mut Vec<MatchClause>,
        stages: &mut Vec<Stage>,
        other: &mut Option<Span>,
    ) -> PResult<bool> {
        let keyword = self.peek().keyword();
        let call = keyword == Some(Keyword::Call)
            || (keyword == Some(Keyword::Optional) && self.nth(1).keyword() == Some(Keyword::Call));
        if other.is_none() && (call || stage_keyword(keyword)) {
            let mut span = self.peek().span;
            if keyword == Some(Keyword::Optional) {
                span = span.to(self.nth(1).span);
            }
            *other = Some(span);
        }
        if call && self.procedure_ahead() {
            self.procedure_stages(stages)?;
            return Ok(true);
        }
        if !call && matches!(keyword, Some(Keyword::Match | Keyword::Optional)) {
            self.match_stage(matches, stages)?;
            return Ok(true);
        }
        // Each form parses in a function of its own (a non-capturing closure), so this frame,
        // on the recursive path of every nested body, holds one result instead of one per
        // clause form (unoptimized builds give every temporary its own slot).
        let parse: fn(&mut Self) -> PResult<Stage> = match keyword {
            _ if call => |p| Ok(Stage::Call(Box::new(p.call_clause()?))),
            Some(Keyword::With) => |p| Ok(Stage::With(p.with_clause()?)),
            Some(Keyword::Let) => |p| Ok(Stage::Let(p.let_clause()?)),
            Some(Keyword::Filter) => |p| Ok(Stage::Filter(p.filter_clause()?)),
            Some(Keyword::For | Keyword::Unwind) => |p| Ok(Stage::For(p.for_clause()?)),
            Some(Keyword::Insert | Keyword::Create) => |p| Ok(Stage::Insert(p.insert_clause()?)),
            Some(Keyword::Set) => |p| Ok(Stage::Set(p.set_clause()?)),
            Some(Keyword::Remove) => |p| Ok(Stage::Remove(p.remove_clause()?)),
            Some(Keyword::Delete | Keyword::Detach | Keyword::Nodetach) => {
                |p| Ok(Stage::Delete(p.delete_clause()?))
            }
            Some(Keyword::Merge) => |p| Ok(Stage::Merge(p.merge_clause()?)),
            _ => return Ok(false),
        };
        stages.push(parse(self)?);
        Ok(true)
    }

    /// A `MATCH` / `OPTIONAL MATCH` clause, pushed onto `matches` with its stage.
    #[inline(never)]
    fn match_stage(
        &mut self,
        matches: &mut Vec<MatchClause>,
        stages: &mut Vec<Stage>,
    ) -> PResult<()> {
        let clause = self.match_clause()?;
        matches.push(clause);
        stages.push(Stage::Match(matches.len() - 1));
        Ok(())
    }

    /// The error at a token that continues no clause of the pipeline and is not `RETURN`.
    fn missing_clause(
        &self,
        ctx: Body,
        stages: &[Stage],
        matches: &[MatchClause],
        other: Option<Span>,
    ) -> Box<GqlErrorBuilder> {
        if self.at(&TokenKind::RBrace) {
            match ctx {
                Body::Call => return self.call_without_return(stages.is_empty()),
                Body::Subquery(_) if other.is_none() && !stages.is_empty() => {
                    return self.missing_return();
                }
                Body::Subquery(kind) => {
                    if let Some(span) = other {
                        let words: Vec<&str> = self.text(span).split_whitespace().collect();
                        return body_without_return(
                            span,
                            &words.join(" ").to_ascii_uppercase(),
                            kind,
                        );
                    }
                }
                Body::Top => {}
            }
        }
        if stages.is_empty() {
            return self.unexpected(&NEXT_CLAUSES);
        }
        if matches!(self.peek().kind, TokenKind::Eof | TokenKind::Semicolon) {
            return self.missing_return();
        }
        if let Some(Keyword::Order | Keyword::Offset | Keyword::Skip | Keyword::Limit) =
            self.peek().keyword()
        {
            if let Some(Stage::With(_)) = stages.last() {
                return self.misplaced_with_tail();
            }
            return self.not_yet(
                self.peek().span,
                &format!("{} before RETURN", self.peek().text.to_ascii_uppercase()),
                "write ORDER BY, OFFSET and LIMIT after RETURN, for example \
                 MATCH (p:person) RETURN p.name ORDER BY p.name LIMIT 2",
            );
        }
        self.after_stage(stages.last(), matches)
    }

    /// `RETURN` and its tail, closing the linear query that started at `start`.
    fn result_statement(
        &mut self,
        start: Span,
        matches: Vec<MatchClause>,
        stages: Vec<Stage>,
    ) -> PResult<Box<LinearQuery>> {
        let ret = self.return_clause()?;
        self.result_tail(start, matches, stages, ret)
    }

    /// `ORDER BY`, `OFFSET` and `LIMIT` after `ret`, closing the linear query.
    fn result_tail(
        &mut self,
        start: Span,
        matches: Vec<MatchClause>,
        stages: Vec<Stage>,
        ret: ReturnClause,
    ) -> PResult<Box<LinearQuery>> {
        let order_by = if self.at_kw(Keyword::Order) {
            Some(self.order_by()?)
        } else {
            None
        };
        let offset = self.offset_clause()?;
        let limit = self.limit_clause()?;
        Ok(Box::new(LinearQuery {
            matches,
            stages,
            ret,
            order_by,
            offset,
            limit,
            importing: None,
            span: start.to(self.last),
        }))
    }

    /// The error for a token after a complete (composite) query or body: the tokens the last
    /// result statement accepts, then the end of the query (or the closing `}` of a body).
    fn after_query(&self, query: &CompositeQuery, ctx: Body) -> Box<GqlErrorBuilder> {
        let block = query.next.last().map_or(&query.first, |next| &next.block);
        let last = block
            .unions
            .last()
            .map_or(&block.first, |operand| &operand.query);
        let end = if ctx == Body::Top {
            "end of input"
        } else {
            "`}`"
        };
        if last.end() != QueryEnd::Return {
            return self.unexpected(&[end]);
        }
        self.after_return(
            &last.ret,
            last.order_by.is_some(),
            last.offset.is_some(),
            last.limit.is_some(),
            end,
        )
    }

    /// The error for a `CALL` body that ends without `RETURN` (`empty`: holds no clause).
    fn call_without_return(&self, empty: bool) -> Box<GqlErrorBuilder> {
        let span = self.peek().span;
        if empty {
            let b = err(
                GqlErrorKind::Syntax,
                span,
                "the CALL { } body is empty: it holds a query ending in RETURN",
            )
            .expected(NEXT_CLAUSES)
            .alternative(
                "write the subquery between the braces, for example MATCH (p:person) \
                 CALL (p) { MATCH (p)-[:created]->(s) RETURN count(s) AS made } RETURN p.name, made",
            );
            return Box::new(b);
        }
        let b = err(
            GqlErrorKind::Refused,
            span,
            "a CALL { } body without RETURN (a unit subquery) only makes sense for writes, \
             and this body writes nothing",
        )
        .expected(["RETURN"])
        .alternative(
            "end the body with RETURN and the columns the query reads after it, for example \
             MATCH (p:person) CALL (p) { MATCH (p)-[:created]->(s) RETURN count(s) AS made } \
             RETURN p.name, made",
        )
        .topic(GqlHelpTopic::Call);
        Box::new(b)
    }

    /// A call of a saved query (stage 3h) as the next stage, and the `WHERE` of its `YIELD` as a
    /// `FILTER` after it. Out of line: the recursive frames above it stay small.
    #[inline(never)]
    fn procedure_stages(&mut self, stages: &mut Vec<Stage>) -> PResult<()> {
        let (call, filter) = self.procedure_call()?;
        stages.push(Stage::Procedure(call));
        if let Some(filter) = filter {
            stages.push(Stage::Filter(filter));
        }
        Ok(())
    }

    /// A standalone procedure call (stage 3h): at the end of the whole query, a linear query
    /// whose only clause is a call of a saved query. Marks the call [`ProcedureCall::standalone`]
    /// and returns its span (the span of the `RETURN *` standing for its columns until the
    /// resolution writes them out); `None` otherwise.
    #[inline(never)]
    fn standalone_call(
        &self,
        ctx: Body,
        matches: &[MatchClause],
        stages: &mut [Stage],
    ) -> Option<Span> {
        if ctx != Body::Top || !matches.is_empty() || !self.at_query_end(ctx) {
            return None;
        }
        let [Stage::Procedure(call)] = stages else {
            return None;
        };
        if call.optional.is_some() {
            return None;
        }
        call.standalone = true;
        Some(call.span)
    }

    /// Whether the `CALL` at the current token (after `OPTIONAL`) calls a saved query (stage
    /// 3h): a name that can name a variable follows it (an identifier, a back-quoted name or a
    /// non-reserved keyword), not `(` or `{`; the later segments may be any name. The vendor namespaces `db`, `dbms`, `apoc` and
    /// `gds` stay refused at `CALL` (user decision A1 of 3h.P0).
    #[inline(never)]
    fn procedure_ahead(&self) -> bool {
        let at = if self.at_kw(Keyword::Optional) { 2 } else { 1 };
        let name = self.nth(at);
        if !name.is_variable_name() {
            return false;
        }
        let vendor = matches!(name.kind, TokenKind::Ident)
            && VENDOR_NAMESPACES
                .iter()
                .any(|v| name.text.eq_ignore_ascii_case(v))
            && self.nth(at + 1).kind == TokenKind::Dot;
        !vendor
    }

    /// `[OPTIONAL] CALL a.b.name[(args)] [YIELD * | YIELD item [AS alias], .. [WHERE cond]]`
    /// (stage 3h), at `OPTIONAL` or `CALL`: the call and the `WHERE` of its `YIELD` as a
    /// `FILTER` clause.
    #[inline(never)]
    fn procedure_call(&mut self) -> PResult<(Box<ProcedureCall>, Option<FilterClause>)> {
        let optional = self.eat_kw(Keyword::Optional);
        let keyword = self.advance().span;
        let mut name = Vec::new();
        loop {
            let segment = self.expect_name(&["a saved query name"])?;
            name.push(segment);
            if name.len() > MAX_PROCEDURE_SEGMENTS {
                return Err(Box::new(
                    err(
                        GqlErrorKind::Syntax,
                        self.last,
                        format!(
                            "a saved query name has at most {MAX_PROCEDURE_SEGMENTS} segments \
                             (a folder of at most {} segments, then the name)",
                            MAX_PROCEDURE_SEGMENTS - 1
                        ),
                    )
                    .topic(GqlHelpTopic::Procedure),
                ));
            }
            if self.eat(&TokenKind::Dot).is_none() {
                break;
            }
        }
        let args = if self.at(&TokenKind::LParen) {
            Some(self.procedure_args()?)
        } else {
            None
        };
        let mut span = optional.unwrap_or(keyword).to(self.last);
        let mut filter = None;
        let yields = match self.eat_kw(Keyword::Yield) {
            Some(word) => {
                let yields = self.yield_clause(word)?;
                span = span.to(yields.span);
                if let Some(word) = self.eat_kw(Keyword::Where) {
                    let condition = self.expr()?;
                    filter = Some(FilterClause {
                        condition,
                        span: word.to(self.last),
                    });
                }
                Some(yields)
            }
            None => None,
        };
        let call = ProcedureCall {
            optional,
            keyword,
            name,
            args,
            yields,
            standalone: false,
            ends_query: false,
            span,
        };
        Ok((Box::new(call), filter))
    }

    /// The arguments `(expr, ..)` of a procedure call, at `(`.
    fn procedure_args(&mut self) -> PResult<Vec<Expr>> {
        self.advance();
        let mut args = Vec::new();
        if self.eat(&TokenKind::RParen).is_some() {
            return Ok(args);
        }
        loop {
            args.push(self.expr()?);
            if self.eat(&TokenKind::Comma).is_none() {
                self.expect(&TokenKind::RParen, &["`,`", "`)`"])?;
                return Ok(args);
            }
        }
    }

    /// The items of `YIELD` (after the word `word`): `*`, or `column [AS alias], ..`.
    fn yield_clause(&mut self, word: Span) -> PResult<YieldClause> {
        if let Some(star) = self.eat(&TokenKind::Star) {
            return Ok(YieldClause {
                star: Some(star),
                items: Vec::new(),
                span: word.to(star),
            });
        }
        let mut items = Vec::new();
        loop {
            let column = self.yield_name()?;
            let alias = match self.eat_kw(Keyword::As) {
                Some(_) => Some(self.yield_name()?),
                None => None,
            };
            items.push(YieldItem { column, alias });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        Ok(YieldClause {
            star: None,
            items,
            span: word.to(self.last),
        })
    }

    /// A column or alias name of `YIELD`.
    fn yield_name(&mut self) -> PResult<Identifier> {
        if !self.peek().is_variable_name() {
            return Err(self.unexpected(&["a column name", "`*`"]));
        }
        self.expect_name(&["a column name"])
    }

    /// `[OPTIONAL] CALL [(vars) | (*)] { query } [IN TRANSACTIONS ..]`, at `OPTIONAL` or `CALL`.
    fn call_clause(&mut self) -> PResult<CallClause> {
        let optional = self.eat_kw(Keyword::Optional);
        let start = optional.unwrap_or(self.peek().span);
        if !matches!(self.nth(1).kind, TokenKind::LParen | TokenKind::LBrace) {
            // A procedure call (`CALL db.labels()`): refused by name at `CALL`.
            return Err(self.unexpected(&["CALL"]));
        }
        self.advance();
        let scope = if self.at(&TokenKind::LParen) {
            self.call_scope()?
        } else {
            CallScope::Implicit
        };
        self.expect(&TokenKind::LBrace, &["`{`"])?;
        self.enter()?;
        let saved_variables = self.variables.len();
        let result = self.composite(Body::Call);
        self.variables.truncate(saved_variables);
        self.leave();
        let mut body = result?;
        if self.eat(&TokenKind::RBrace).is_none() {
            return Err(self.after_query(&body, Body::Call));
        }
        let span = start.to(self.last);
        if let Some(e) = self.in_transactions() {
            return Err(e);
        }
        if matches!(scope, CallScope::Implicit) {
            importing_with(&mut body.first.first);
            for operand in &mut body.first.unions {
                importing_with(&mut operand.query);
            }
        }
        Ok(CallClause {
            optional,
            scope,
            body,
            span,
            procedure: None,
        })
    }

    /// The variable scope clause `(a, b)`, `()` or `(*)` of a `CALL`, at its `(`.
    fn call_scope(&mut self) -> PResult<CallScope> {
        let open = self.advance().span;
        if self.eat(&TokenKind::Star).is_some() {
            self.expect(&TokenKind::RParen, &["`)`"])?;
            return Ok(CallScope::All(open.to(self.last)));
        }
        let mut variables = Vec::new();
        if self.eat(&TokenKind::RParen).is_none() {
            loop {
                match self.peek().kind {
                    _ if self.peek().is_variable_name() => {
                        let name = self.peek().name().unwrap_or("").to_string();
                        let span = self.advance().span;
                        variables.push(Identifier { name, span });
                    }
                    _ if variables.is_empty() => {
                        return Err(self.unexpected(&["a variable", "`*`", "`)`"]));
                    }
                    _ => return Err(self.unexpected(&["a variable"])),
                }
                if self.eat(&TokenKind::Comma).is_none() {
                    self.expect(&TokenKind::RParen, &["`,`", "`)`"])?;
                    break;
                }
            }
        }
        Ok(CallScope::Variables {
            variables,
            span: open.to(self.last),
        })
    }

    /// The refusal of Cypher's `IN [n CONCURRENT] TRANSACTIONS` after a `CALL` body (a batched
    /// write), when the tokens start it.
    fn in_transactions(&self) -> Option<Box<GqlErrorBuilder>> {
        if !self.at_kw(Keyword::In) {
            return None;
        }
        let end = (1..=3)
            .map(|i| self.nth(i))
            .take_while(|t| !matches!(t.kind, TokenKind::Eof))
            .find(|t| is_word(t, "TRANSACTIONS"))?;
        let b = err(
            GqlErrorKind::Refused,
            self.peek().span.to(end.span),
            "CALL { } IN TRANSACTIONS commits writes in batches; a gql() query is one unit",
        )
        .alternative(
            "remove IN TRANSACTIONS: the whole query commits at once, and a query that fails \
             changes nothing",
        )
        .topic(GqlHelpTopic::Call);
        Some(Box::new(b))
    }

    /// `OFFSET n` / `SKIP n`, when the current token starts it.
    fn offset_clause(&mut self) -> PResult<Option<CountClause>> {
        match self.peek().keyword() {
            Some(Keyword::Offset | Keyword::Skip) => {
                let keyword = self.advance().span;
                let value = self.expr()?;
                Ok(Some(CountClause {
                    span: keyword.to(self.last),
                    value,
                }))
            }
            _ => Ok(None),
        }
    }

    /// `LIMIT n`, when the current token starts it.
    fn limit_clause(&mut self) -> PResult<Option<CountClause>> {
        let Some(keyword) = self.eat_kw(Keyword::Limit) else {
            return Ok(None);
        };
        let value = self.expr()?;
        Ok(Some(CountClause {
            span: keyword.to(self.last),
            value,
        }))
    }

    /// The error for a token that continues no clause of the pipeline: the tokens the last
    /// clause accepts, then the clauses that may follow it, with a "did you mean" over them.
    fn after_stage(&self, last: Option<&Stage>, matches: &[MatchClause]) -> Box<GqlErrorBuilder> {
        let mut expected: Vec<&str> = match last {
            Some(Stage::Match(i)) => match matches.get(*i) {
                Some(MatchClause {
                    where_clause: None, ..
                }) => vec!["`,`", "WHERE"],
                _ => Vec::new(),
            },
            Some(Stage::With(with)) => {
                let mut expected = Vec::new();
                let tail = with.order_by.is_some()
                    || with.offset.is_some()
                    || with.limit.is_some()
                    || with.where_clause.is_some();
                if !tail {
                    expected.push("`,`");
                    if with.items.last().is_some_and(|item| item.alias.is_none()) {
                        expected.push("AS");
                    }
                    expected.push("ORDER BY");
                }
                if with.offset.is_none() && with.limit.is_none() && with.where_clause.is_none() {
                    expected.extend(["OFFSET", "SKIP"]);
                }
                if with.limit.is_none() && with.where_clause.is_none() {
                    expected.push("LIMIT");
                }
                if with.where_clause.is_none() {
                    expected.push("WHERE");
                }
                expected
            }
            Some(Stage::Let(_)) => vec!["`,`"],
            Some(Stage::For(clause)) if !clause.unwind && clause.ordinal.is_none() => {
                vec!["WITH ORDINALITY", "WITH OFFSET"]
            }
            Some(Stage::Insert(_) | Stage::Set(_) | Stage::Remove(_) | Stage::Delete(_)) => {
                vec!["`,`"]
            }
            // After the pattern the parts; after an item also `,`.
            Some(Stage::Merge(merge)) if merge.actions.is_empty() => {
                vec!["ON CREATE SET", "ON MATCH SET"]
            }
            Some(Stage::Merge(_)) => vec!["`,`", "ON CREATE SET", "ON MATCH SET"],
            // After the name `(`, after the arguments `YIELD` (stage 3h).
            Some(Stage::Procedure(call)) if call.yields.is_some() => vec!["`,`", "AS", "WHERE"],
            Some(Stage::Procedure(call)) if call.args.is_none() => vec!["`.`", "`(`", "YIELD"],
            Some(Stage::Procedure(_)) => vec!["YIELD"],
            Some(Stage::Filter(_) | Stage::For(_) | Stage::Call(_)) | None => Vec::new(),
        };
        expected.extend(NEXT_CLAUSES);
        let error = self.unexpected(&expected);
        if matches!(last, Some(Stage::Merge(_))) {
            return merge_topic(error);
        }
        if matches!(last, Some(Stage::Set(_) | Stage::Remove(_))) {
            return set_topic(error);
        }
        if matches!(last, Some(Stage::Delete(_))) {
            return delete_topic(error);
        }
        error
    }

    /// `WITH [DISTINCT] items [ORDER BY ..] [OFFSET|SKIP n] [LIMIT n] [WHERE expr]`. Boxed and
    /// split ([`Self::with_head`]), so the frame on the recursive path through `WHERE` is small.
    fn with_clause(&mut self) -> PResult<Box<WithClause>> {
        let mut clause = self.with_head()?;
        if self.eat_kw(Keyword::Where).is_some() {
            clause.where_clause = Some(self.expr()?);
        }
        clause.span = clause.span.to(self.last);
        Ok(clause)
    }

    /// `WITH` through its `LIMIT`, without the `WHERE` part; its span starts at `WITH`.
    #[inline(never)]
    fn with_head(&mut self) -> PResult<Box<WithClause>> {
        let start = self.expect_kw(Keyword::With, &["WITH"])?;
        let (distinct, star, items) = self.projection()?;
        let order_by = if self.at_kw(Keyword::Order) {
            Some(self.order_by()?)
        } else {
            None
        };
        let offset = self.offset_clause()?;
        let limit = self.limit_clause()?;
        Ok(Box::new(WithClause {
            distinct,
            star,
            items,
            order_by,
            offset,
            limit,
            where_clause: None,
            span: start,
        }))
    }

    /// `ORDER BY`, `OFFSET` / `SKIP` or `LIMIT` after a `WITH` clause that could not take it
    /// there (out of order or repeated).
    fn misplaced_with_tail(&self) -> Box<GqlErrorBuilder> {
        let token = self.peek();
        let keyword = match token.keyword() {
            Some(Keyword::Order) => "ORDER BY".to_string(),
            _ => token.text.to_ascii_uppercase(),
        };
        let b = err(
            GqlErrorKind::Syntax,
            token.span,
            format!(
                "{keyword} is out of place: WITH takes ORDER BY, OFFSET / SKIP, LIMIT and WHERE \
                 in this order, each at most once"
            ),
        )
        .alternative(
            "write the parts of WITH in the order ORDER BY, OFFSET, LIMIT, WHERE, for example \
             WITH p ORDER BY p.age OFFSET 1 LIMIT 2 WHERE p.age > 30",
        );
        Box::new(b)
    }

    /// `LET v = expr (, v = expr)*`.
    fn let_clause(&mut self) -> PResult<LetClause> {
        let start = self.expect_kw(Keyword::Let, &["LET"])?;
        let mut bindings = Vec::new();
        loop {
            let variable = match self.peek().kind {
                _ if self.peek().is_variable_name() => {
                    let name = self.peek().name().unwrap_or("").to_string();
                    let span = self.advance().span;
                    if !self.variables.contains(&name) {
                        self.variables.push(name.clone());
                    }
                    Identifier { name, span }
                }
                _ => return Err(self.unexpected(&["a variable"])),
            };
            self.expect(&TokenKind::Eq, &["`=`"])?;
            let value = self.expr()?;
            bindings.push(LetBinding {
                span: variable.span.to(self.last),
                variable,
                value,
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        Ok(LetClause {
            bindings,
            span: start.to(self.last),
        })
    }

    /// `FOR x IN expr [WITH ORDINALITY i | WITH OFFSET i]` or `UNWIND expr AS x`, at `FOR` /
    /// `UNWIND`.
    fn for_clause(&mut self) -> PResult<ForClause> {
        let keyword = self.advance();
        let start = keyword.span;
        if keyword.keyword() == Some(Keyword::Unwind) {
            let list = self.expr()?;
            if !self.at_kw(Keyword::As) {
                return Err(self.missing_for_word(
                    "AS",
                    "UNWIND needs AS and a variable after the list",
                    "write UNWIND list AS x, for example UNWIND [1, 2, 3] AS x RETURN x (GQL: \
                     FOR x IN [1, 2, 3] RETURN x)",
                ));
            }
            self.advance();
            let variable = self.for_variable()?;
            if let Some(ordinal) = self.ordinal()? {
                let b = err(
                    GqlErrorKind::Syntax,
                    ordinal.span,
                    "WITH ORDINALITY / WITH OFFSET belong to GQL FOR, not to UNWIND",
                )
                .alternative(
                    "write FOR x IN list WITH ORDINALITY i, for example \
                     FOR x IN ['a', 'b'] WITH ORDINALITY i RETURN x, i",
                );
                return Err(Box::new(b));
            }
            return Ok(ForClause {
                variable,
                list,
                ordinal: None,
                unwind: true,
                span: start.to(self.last),
            });
        }
        let variable = self.for_variable()?;
        if !self.at_kw(Keyword::In) {
            return Err(self.missing_for_word(
                "IN",
                "FOR needs IN between the variable and the list",
                "write FOR x IN list, for example FOR x IN [1, 2, 3] RETURN x",
            ));
        }
        self.advance();
        let list = self.expr()?;
        let ordinal = self.ordinal()?;
        Ok(ForClause {
            variable,
            list,
            ordinal,
            unwind: false,
            span: start.to(self.last),
        })
    }

    /// The new variable of a `FOR` clause (or of its ordinal).
    fn for_variable(&mut self) -> PResult<Identifier> {
        match self.peek().kind {
            _ if self.peek().is_variable_name() => {
                let name = self.peek().name().unwrap_or("").to_string();
                let span = self.advance().span;
                if !self.variables.contains(&name) {
                    self.variables.push(name.clone());
                }
                Ok(Identifier { name, span })
            }
            _ => Err(self.unexpected(&["a variable"])),
        }
    }

    /// The syntax error for a missing `IN` (`FOR`) or `AS` (`UNWIND`) at the current token.
    fn missing_for_word(
        &self,
        word: &str,
        message: &str,
        alternative: &str,
    ) -> Box<GqlErrorBuilder> {
        if let Some(e) = self.construct_error() {
            return e;
        }
        let token = self.peek();
        let b = err(
            GqlErrorKind::Syntax,
            token.span,
            format!("{message}, found {}", describe(token)),
        )
        .expected([word])
        .alternative(alternative);
        Box::new(b)
    }

    /// `WITH ORDINALITY i` / `WITH OFFSET i` after a `FOR` list, when the tokens start it
    /// (module docs: a `WITH` clause otherwise).
    fn ordinal(&mut self) -> PResult<Option<Ordinal>> {
        if !self.at_kw(Keyword::With) {
            return Ok(None);
        }
        let word = self.nth(1);
        let kind = if word.keyword() == Some(Keyword::Offset) {
            OrdinalKind::Offset
        } else if is_word(word, "ORDINALITY") && self.ordinality_form() {
            OrdinalKind::Ordinality
        } else {
            return Ok(None);
        };
        let with = self.advance().span;
        let word = self.advance();
        let spelled = if kind == OrdinalKind::Offset {
            "OFFSET"
        } else {
            "ORDINALITY"
        };
        if !self.peek().is_variable_name() {
            let token = self.peek();
            let mut alternative = format!(
                "name the position, for example FOR x IN ['a', 'b'] WITH {spelled} i RETURN x, i"
            );
            // A keyword in lower or mixed case is likely meant as the name.
            if token.keyword().is_some() && token.text != token.text.to_ascii_uppercase() {
                alternative.push_str(&format!(
                    "; {} is a keyword: as a name, write it back-quoted: `{}`",
                    token.text, token.text
                ));
            }
            let b = err(
                GqlErrorKind::Syntax,
                with.to(word.span),
                format!("WITH {spelled} needs a variable name for the position"),
            )
            .expected(["a variable"])
            .alternative(alternative);
            return Err(Box::new(b));
        }
        let variable = self.for_variable()?;
        Ok(Some(Ordinal {
            kind,
            span: with.to(variable.span),
            variable,
        }))
    }

    /// Whether `WITH ORDINALITY` at the current token is the ordinal of a `FOR` clause rather
    /// than a `WITH` clause projecting a variable `ordinality` (module docs).
    fn ordinality_form(&self) -> bool {
        let after = self.nth(2);
        match &after.kind {
            _ if after.is_variable_name() => true,
            TokenKind::Eof | TokenKind::Semicolon => !self.declared(self.nth(1).text),
            TokenKind::Keyword(keyword) => {
                matches!(
                    keyword,
                    Keyword::Match
                        | Keyword::Optional
                        | Keyword::With
                        | Keyword::Let
                        | Keyword::Filter
                        | Keyword::For
                        | Keyword::Unwind
                        | Keyword::Return
                        | Keyword::Call
                ) && !self.declared(self.nth(1).text)
            }
            _ => false,
        }
    }

    /// Whether a variable named `name` was declared so far.
    fn declared(&self, name: &str) -> bool {
        self.variables.iter().any(|v| v == name)
    }

    /// `FILTER [WHERE] expr`.
    fn filter_clause(&mut self) -> PResult<FilterClause> {
        let start = self.expect_kw(Keyword::Filter, &["FILTER"])?;
        self.eat_kw(Keyword::Where);
        let condition = self.expr()?;
        Ok(FilterClause {
            condition,
            span: start.to(self.last),
        })
    }

    /// The error for a token after a complete result statement.
    fn after_return(
        &self,
        ret: &ReturnClause,
        has_order: bool,
        has_offset: bool,
        has_limit: bool,
        end: &'static str,
    ) -> Box<GqlErrorBuilder> {
        let token = self.peek();
        let span = token.span;
        if self.at_group_by() {
            let b = err(
                GqlErrorKind::Syntax,
                span.to(self.nth(1).span),
                "GROUP BY must come right after the RETURN items, before ORDER BY, OFFSET and \
                 LIMIT",
            )
            .alternative(
                "write GROUP BY directly after the items, for example \
                 MATCH (p:person)-[:created]->(s) RETURN p.name AS n, count(s) AS c GROUP BY n \
                 ORDER BY c",
            );
            return Box::new(b);
        }
        match token.keyword() {
            Some(Keyword::Order) if has_offset || has_limit => {
                let mut b = err(
                    GqlErrorKind::Syntax,
                    span,
                    "ORDER BY must come before OFFSET / SKIP and LIMIT",
                );
                b = b.alternative(
                    "write the result clauses in the order ORDER BY, OFFSET, LIMIT, for example \
                     RETURN p.name ORDER BY p.name OFFSET 1 LIMIT 2",
                );
                return Box::new(b);
            }
            Some(Keyword::Offset | Keyword::Skip) if has_limit => {
                let mut b = err(
                    GqlErrorKind::Syntax,
                    span,
                    format!("{} must come before LIMIT", token.text.to_ascii_uppercase()),
                );
                b = b.alternative(
                    "write the result clauses in the order ORDER BY, OFFSET, LIMIT, for example \
                     RETURN p.name ORDER BY p.name OFFSET 1 LIMIT 2",
                );
                return Box::new(b);
            }
            Some(
                Keyword::Match
                | Keyword::Return
                | Keyword::Optional
                | Keyword::With
                | Keyword::Let
                | Keyword::Filter
                | Keyword::For
                | Keyword::Unwind
                | Keyword::Insert
                | Keyword::Create
                | Keyword::Set
                | Keyword::Remove
                | Keyword::Delete
                | Keyword::Detach
                | Keyword::Nodetach
                | Keyword::Merge,
            ) => {
                return self.clause_after_return();
            }
            Some(Keyword::Call)
                if matches!(self.nth(1).kind, TokenKind::LParen | TokenKind::LBrace) =>
            {
                return self.clause_after_return();
            }
            _ => {}
        }
        let mut expected = Vec::new();
        if !has_order && !has_offset && !has_limit {
            expected.push("`,`");
            if ret.items.last().is_some_and(|item| item.alias.is_none()) {
                expected.push("AS");
            }
            expected.push("ORDER BY");
        }
        if !has_offset && !has_limit {
            expected.extend(["OFFSET", "SKIP"]);
        }
        if !has_limit {
            expected.push("LIMIT");
        }
        expected.extend(["UNION", "NEXT", end]);
        self.unexpected(&expected)
    }

    /// The error for a clause after a complete result statement.
    fn clause_after_return(&self) -> Box<GqlErrorBuilder> {
        let token = self.peek();
        let b = err(
            GqlErrorKind::Syntax,
            token.span,
            format!(
                "{} after RETURN: RETURN ends the query",
                token.text.to_ascii_uppercase()
            ),
        )
        .alternative(
            "put every MATCH before the RETURN, or continue with NEXT, which passes the columns \
             of the RETURN on to the next statement, as in MATCH (p:person) RETURN p NEXT \
             MATCH (p)-[:created]->(s) RETURN p.name, s.name, or chain Gremlin steps after gql()",
        );
        Box::new(b)
    }

    fn missing_return(&self) -> Box<GqlErrorBuilder> {
        let alternative = if self.variables.is_empty() {
            "end the query with a RETURN statement, such as RETURN * (every variable) or \
             RETURN a, b"
                .to_string()
        } else {
            let named: Vec<&str> = self.variables.iter().take(3).map(String::as_str).collect();
            format!(
                "end the query with a RETURN statement, such as RETURN * (every variable) or \
                 RETURN {}",
                named.join(", ")
            )
        };
        let b = err(
            GqlErrorKind::Syntax,
            self.peek().span,
            "missing RETURN: a GQL query ends with a RETURN statement",
        )
        .expected(["RETURN"])
        .alternative(alternative);
        Box::new(b)
    }

    /// `INSERT pattern, ...` or Cypher `CREATE pattern, ...`, at the keyword (stage 3a). Each
    /// pattern is read as a path pattern and then checked for the insert form ([`InsertClause`],
    /// design W5-W7), so a misplaced token gets the expected tokens of a pattern and a form
    /// `INSERT` cannot create a targeted error.
    fn insert_clause(&mut self) -> PResult<InsertClause> {
        if self.at_kw(Keyword::Create)
            && let Some(e) = self.catalog_create()
        {
            return Err(e);
        }
        if let Some(place) = self.write_ban {
            let token = self.peek();
            return Err(self.banned_write(token.span, &token.text.to_ascii_uppercase(), place));
        }
        let token = self.advance();
        let cypher = token.keyword() == Some(Keyword::Create);
        let word = if cypher { "CREATE" } else { "INSERT" };
        let keyword = token.span;
        self.writes.push(keyword);
        let mut patterns = vec![self.insert_pattern(word)?];
        while self.eat(&TokenKind::Comma).is_some() {
            patterns.push(self.insert_pattern(word)?);
        }
        Ok(InsertClause {
            patterns,
            cypher,
            keyword,
            span: keyword.to(self.last),
        })
    }

    /// One pattern of an `INSERT` (`word`: the clause as named in messages), checked for the
    /// insert form; with `word` `MERGE` the merge form (stage 3e, [`MergeClause`]: a path
    /// variable and undirected edges allowed).
    fn insert_pattern(&mut self, word: &str) -> PResult<PathPattern> {
        let pattern = self.path_pattern()?;
        if let Some(search) = pattern
            .steps
            .iter()
            .find_map(|step| step.edge.quantifier.and_then(|q| q.search))
        {
            return Err(self.not_yet(
                search.span,
                &format!("a shortest path search in {word}"),
                "find the path in a MATCH clause first, as in MATCH p = ANY SHORTEST \
                 (a)-[:knows]->+(b) RETURN p",
            ));
        }
        // MERGE binds a path variable (P0 E3 of stage 3e); INSERT does not yet.
        if let Some(variable) = pattern.variable.as_ref().filter(|_| word != "MERGE") {
            return Err(self.not_yet(
                variable.span,
                &format!("a path variable in {word}"),
                &format!(
                    "leave `{} =` out and name the nodes and edges instead, as in \
                     g.gql(\"{word} (a:person)-[e:knows]->(b:person) RETURN a, e, b\")",
                    gql_key(&variable.name)
                ),
            ));
        }
        if let Some(group) = pattern.groups.first() {
            return Err(insert_error(
                group.group.span,
                format!(
                    "a parenthesized path pattern cannot stand in {word}: write each node and \
                     edge it creates"
                ),
                word,
                "write the nodes and edges one after the other, each edge with its direction \
                 and one label"
                    .to_string(),
            ));
        }
        check_insert_node(&pattern.start, word)?;
        for step in &pattern.steps {
            check_insert_edge(&step.edge, word)?;
            check_insert_node(&step.node, word)?;
        }
        Ok(pattern)
    }

    /// The keyword of a write clause that is no pattern (`SET`, `REMOVE`), consumed and
    /// recorded in [`Parser::writes`]; inside a subquery expression or a comprehension the
    /// refusal (design W3).
    fn write_keyword(&mut self) -> PResult<Span> {
        if let Some(place) = self.write_ban {
            let token = self.peek();
            return Err(self.banned_write(token.span, &token.text.to_ascii_uppercase(), place));
        }
        let keyword = self.advance().span;
        self.writes.push(keyword);
        Ok(keyword)
    }

    /// `SET item, ...`, at the keyword (stage 3c, [`SetClause`]).
    fn set_clause(&mut self) -> PResult<SetClause> {
        let keyword = self.write_keyword()?;
        let mut items = vec![self.set_item()?];
        while self.eat(&TokenKind::Comma).is_some() {
            items.push(self.set_item()?);
        }
        Ok(SetClause {
            items,
            keyword,
            span: keyword.to(self.last),
        })
    }

    /// `MERGE [p =] pattern { ON CREATE SET items | ON MATCH SET items }*`, at the keyword
    /// (stage 3e, [`MergeClause`], design W30, W35): one pattern in the merge form, then any
    /// number of `ON` parts in any order. `ON` is a contextual word. Out of line and boxed: the
    /// clause frames lie under every nested body (module rule "Bounded recursion").
    #[inline(never)]
    fn merge_clause(&mut self) -> PResult<Box<MergeClause>> {
        let keyword = self.write_keyword()?;
        let pattern = self.insert_pattern("MERGE").map_err(merge_topic)?;
        if let Some(comma) = self.eat(&TokenKind::Comma) {
            return Err(self.merge_patterns(&pattern, comma));
        }
        let mut actions = Vec::new();
        while is_word(self.peek(), "ON") {
            actions.push(self.merge_action()?);
        }
        Ok(Box::new(MergeClause {
            pattern,
            actions,
            keyword,
            span: keyword.to(self.last),
        }))
    }

    /// One `ON CREATE SET item, ..` / `ON MATCH SET item, ..` of a `MERGE`, at `ON`.
    fn merge_action(&mut self) -> PResult<MergeAction> {
        let on = self.advance().span;
        let on_create = if self.eat_kw(Keyword::Create).is_some() {
            true
        } else if self.eat_kw(Keyword::Match).is_some() {
            false
        } else {
            return Err(merge_topic(self.unexpected(&["CREATE", "MATCH"])));
        };
        self.expect_kw(Keyword::Set, &["SET"])
            .map_err(merge_topic)?;
        let keyword = on.to(self.last);
        let mut items = vec![self.set_item()?];
        while self.eat(&TokenKind::Comma).is_some() {
            items.push(self.set_item()?);
        }
        Ok(MergeAction {
            on_create,
            items,
            keyword,
            span: on.to(self.last),
        })
    }

    /// The error of a `,` after the pattern of a `MERGE` (design W30, 42001): one `MERGE`
    /// takes one pattern; each pattern gets a `MERGE` of its own.
    fn merge_patterns(&self, pattern: &PathPattern, comma: Span) -> Box<GqlErrorBuilder> {
        let first = self.text(pattern.span).to_string();
        let b = err(
            GqlErrorKind::Syntax,
            comma,
            "MERGE takes exactly one pattern: a second pattern after `,` cannot stand here",
        )
        .alternative(match self.rewritten(comma, " MERGE") {
            Some(fixed) => format!(
                "write one MERGE for each pattern, as in {fixed}, or connect the patterns with \
                 an edge into one"
            ),
            None => format!(
                "write one MERGE for each pattern, as in MERGE {first} MERGE (b:Label), or \
                 connect the patterns with an edge into one"
            ),
        })
        .topic(GqlHelpTopic::Merge);
        Box::new(b)
    }

    /// One `SET` item: `v.key = e`, `(v).key = e`, `v = e`, `v += e`, `v:A:B` / `v IS A & B`.
    /// An error of the item's form (not of its value) gets the SET advice.
    fn set_item(&mut self) -> PResult<SetItem> {
        let start = self.peek().span;
        let (target, key) = self.item_target("SET").map_err(set_topic)?;
        let kind = if let Some(key) = key {
            self.expect(&TokenKind::Eq, &["`=`"]).map_err(set_topic)?;
            let value = self.expr()?;
            SetItemKind::Property { key, value }
        } else if self.eat(&TokenKind::Eq).is_some() {
            SetItemKind::Replace {
                value: self.expr()?,
            }
        } else if self.at(&TokenKind::Plus)
            && self.nth(1).kind == TokenKind::Eq
            && self.peek().span.touches(self.nth(1).span)
        {
            self.advance();
            self.advance();
            SetItemKind::Merge {
                value: self.expr()?,
            }
        } else if self.at(&TokenKind::Colon) || self.at_kw(Keyword::Is) {
            SetItemKind::Labels(self.label_item("SET", &target).map_err(set_topic)?)
        } else {
            return Err(set_topic(
                self.unexpected(&["`.`", "`=`", "`+=`", "`:`", "IS"]),
            ));
        };
        Ok(SetItem {
            kind,
            target,
            span: start.to(self.last),
        })
    }

    /// `REMOVE item, ...`, at the keyword (stage 3c, [`RemoveClause`]).
    fn remove_clause(&mut self) -> PResult<RemoveClause> {
        let keyword = self.write_keyword()?;
        let mut items = vec![self.remove_item(Some(keyword))?];
        while self.eat(&TokenKind::Comma).is_some() {
            items.push(self.remove_item(None)?);
        }
        Ok(RemoveClause {
            items,
            keyword,
            span: keyword.to(self.last),
        })
    }

    /// `[DETACH | NODETACH] DELETE expr, ...`, at the first keyword (stage 3d,
    /// [`DeleteClause`]); inside a subquery expression or a comprehension the refusal (design
    /// W3). A target written as a label predicate (`n:L`, `n IS L`) is a syntax error (design
    /// E1): it is a boolean, and `DELETE` removes whole elements.
    fn delete_clause(&mut self) -> PResult<DeleteClause> {
        let (whole, what) = self.delete_keywords();
        if let Some(place) = self.write_ban {
            return Err(self.banned_write(whole, &what, place));
        }
        let first = self.advance();
        let detach = first.keyword() == Some(Keyword::Detach);
        let explicit_nodetach = first.keyword() == Some(Keyword::Nodetach);
        let start = first.span;
        if detach || explicit_nodetach {
            self.expect_kw(Keyword::Delete, &["DELETE"])
                .map_err(delete_topic)?;
        }
        let keyword = start.to(self.last);
        self.writes.push(keyword);
        let mut targets = vec![
            self.delete_target(&what, keyword, None)
                .map_err(delete_topic)?,
        ];
        while self.eat(&TokenKind::Comma).is_some() {
            let previous = targets.last().map(|t: &Expr| t.span);
            targets.push(
                self.delete_target(&what, keyword, previous)
                    .map_err(delete_topic)?,
            );
        }
        Ok(DeleteClause {
            detach,
            explicit_nodetach,
            targets,
            keyword,
            span: keyword.to(self.last),
        })
    }

    /// One target of a `DELETE` (`what`: its keywords as written in upper case, at `keyword`;
    /// `previous` the target before it): any expression but a label predicate (design E1).
    fn delete_target(
        &mut self,
        what: &str,
        keyword: Span,
        previous: Option<Span>,
    ) -> PResult<Expr> {
        // `n IS Label` (the label form of SET / REMOVE items) is no expression: read as one.
        let is_label = self.peek().name().is_some()
            && self.nth(1).keyword() == Some(Keyword::Is)
            && self.nth(2).name().is_some()
            && !matches!(
                self.nth(2).keyword(),
                Some(Keyword::Not | Keyword::Null | Keyword::Labeled)
            )
            && !((is_word(self.nth(2), "SOURCE") || is_word(self.nth(2), "DESTINATION"))
                && is_word(self.nth(3), "OF"));
        if is_label {
            let element = self.advance().span;
            self.advance();
            let (labels, _) = self.label_expr()?;
            let target = element.to(self.last);
            return Err(self.label_target(what, (keyword, previous), target, element, labels.span));
        }
        let target = self.expr()?;
        if let ExprKind::IsLabeled {
            operand, labels, ..
        } = &target.kind
        {
            return Err(self.label_target(
                what,
                (keyword, previous),
                target.span,
                operand.span,
                labels.span,
            ));
        }
        Ok(target)
    }

    /// The syntax error of a `DELETE` target written as a label predicate (design E1): `span`
    /// the target, `element` its operand, `labels` its label expression; `clause` the keyword
    /// span of the `DELETE` and the target before this one. The fixes are the failing query
    /// with the operand as the target, and with a `REMOVE` of the labels in place of the target
    /// (and of the keyword for the first target; plain label names only).
    fn label_target(
        &self,
        what: &str,
        clause: (Span, Option<Span>),
        span: Span,
        element: Span,
        labels: Span,
    ) -> Box<GqlErrorBuilder> {
        let written = self.text(span);
        let element_text = self.text(element);
        let label_text = self.text(labels);
        let plain = label_text
            .split(':')
            .all(|name| !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_'));
        let (keyword, previous) = clause;
        let as_in = |fix: Option<String>| fix.map(|q| format!(", as in {q}")).unwrap_or_default();
        let delete = as_in(self.rewritten(span, element_text));
        let remove_text = format!("REMOVE {element_text}:{label_text}");
        let remove_fix = plain
            .then(|| match previous {
                None => self.rewritten(keyword.to(span), &remove_text),
                Some(previous) => self.rewritten(
                    previous.to(span),
                    &format!("{} {remove_text}", self.text(previous)),
                ),
            })
            .flatten();
        let remove = as_in(remove_fix);
        let b = err(
            GqlErrorKind::Syntax,
            span,
            format!(
                "`{written}` is a label test (a boolean), not an element; {what} removes whole \
                 nodes and edges"
            ),
        )
        .alternative(format!(
            "delete the element itself with {what} {element_text}{delete}, or remove the label \
             and keep the element with {remove_text}{remove}"
        ))
        .topic(GqlHelpTopic::Delete);
        Box::new(b)
    }

    /// One `REMOVE` item: `v.key`, `(v).key`, `v:A:B` / `v IS A & B`; its errors get the SET
    /// advice. `keyword` is the clause's keyword when this is its first item.
    fn remove_item(&mut self, keyword: Option<Span>) -> PResult<RemoveItem> {
        let start = self.peek().span;
        let (target, key) = self.item_target("REMOVE").map_err(set_topic)?;
        let kind = if let Some(key) = key {
            RemoveItemKind::Property { key }
        } else if self.at(&TokenKind::Colon) || self.at_kw(Keyword::Is) {
            RemoveItemKind::Labels(self.label_item("REMOVE", &target).map_err(set_topic)?)
        } else {
            return Err(self.bare_remove_target(keyword, &target));
        };
        Ok(RemoveItem {
            kind,
            target,
            span: start.to(self.last),
        })
    }

    /// The error of a `REMOVE` item that is a bare variable (`REMOVE n`): the expected item
    /// forms, and `DETACH DELETE` for removing the element itself (stage 3d), built from the
    /// failing query when the item is the clause's first (`keyword`).
    #[inline(never)]
    fn bare_remove_target(
        &self,
        keyword: Option<Span>,
        target: &Identifier,
    ) -> Box<GqlErrorBuilder> {
        let mut error = set_topic(self.unexpected(&["`.`", "`:`", "IS"]));
        let delete = format!("DETACH DELETE {}", self.text(target.span));
        let example = keyword
            .and_then(|keyword| self.rewritten(keyword.to(target.span), &delete))
            .map(|query| format!(", as in {query}"))
            .unwrap_or_default();
        error.or_alternative(format!(
            "REMOVE removes a property (REMOVE {name}.k) or a label (REMOVE {name}:A); to remove \
             the element itself, write {delete}{example}",
            name = self.text(target.span)
        ));
        error
    }

    /// The target of a `SET` / `REMOVE` item (design D2): a variable, with the key of a
    /// property item written `v.key` or `(v).key`. Any other target (`head(l).k`, `n.a.b`,
    /// `n[key]`) is read as an expression and refused as not yet supported.
    fn item_target(&mut self, word: &str) -> PResult<(Identifier, Option<Identifier>)> {
        let is_name = |token: &Token<'_>| token.name().is_some();
        let deeper = |token: &Token<'_>| {
            matches!(
                token.kind,
                TokenKind::Dot | TokenKind::LBracket | TokenKind::LParen | TokenKind::LBrace
            )
        };
        let paren = self.at(&TokenKind::LParen)
            && is_name(self.nth(1))
            && self.nth(2).kind == TokenKind::RParen
            && self.nth(3).kind == TokenKind::Dot
            && is_name(self.nth(4))
            && !deeper(self.nth(5));
        if paren {
            self.advance();
            let target = self.expect_name(&["a variable"])?;
            self.expect(&TokenKind::RParen, &["`)`"])?;
            self.expect(&TokenKind::Dot, &["`.`"])?;
            let key = self.expect_name(&["a property key"])?;
            return Ok((target, Some(key)));
        }
        if is_name(self.peek()) {
            let property =
                self.nth(1).kind == TokenKind::Dot && is_name(self.nth(2)) && !deeper(self.nth(3));
            if property {
                let target = self.expect_name(&["a variable"])?;
                self.advance();
                let key = self.expect_name(&["a property key"])?;
                return Ok((target, Some(key)));
            }
            if !deeper(self.nth(1)) {
                return Ok((self.expect_name(&["a variable"])?, None));
            }
        } else if !self.at(&TokenKind::LParen) {
            return Err(self.unexpected(&["a variable"]));
        }
        let written = self.expr()?;
        Err(self.complex_target(word, &written))
    }

    /// The "not yet" error of a `SET` / `REMOVE` target that is no variable (design D2),
    /// `written` the item read as an expression (a `SET` item's `=` reads as a comparison).
    fn complex_target(&self, word: &str, written: &Expr) -> Box<GqlErrorBuilder> {
        let target = match &written.kind {
            ExprKind::Binary {
                op: BinaryOp::Eq,
                left,
                ..
            } if word == "SET" => &**left,
            _ => written,
        };
        let (key, value) = match &target.kind {
            ExprKind::Property { key, .. } => (gql_key(&key.name), " = <value>"),
            _ => ("k".to_string(), " = <value>"),
        };
        let example = if word == "SET" {
            format!("SET x.{key}{value}")
        } else {
            format!("REMOVE x.{key}")
        };
        self.not_yet(
            target.span,
            &format!("`{}` as a {word} target", self.text(target.span)),
            &format!(
                "{word} changes the element a variable holds: name it first and write the item \
                 on the variable, as in WITH <element> AS x {example}"
            ),
        )
    }

    /// The labels of a `SET` / `REMOVE` label item after its target (design D1): `:` or `IS`,
    /// then a conjunction of names (`A:B`, `A&B`); `|`, `!`, `%` are syntax errors.
    fn label_item(&mut self, word: &str, target: &Identifier) -> PResult<LabelItem> {
        let start = self.advance().span;
        let (labels, _) = self.label_expr()?;
        let names = conjunction_names(&labels).map_err(|(span, operator)| {
            let names = written_label_names(&labels);
            let names = if names.is_empty() {
                "Label".to_string()
            } else {
                names.join(":")
            };
            let b = err(
                GqlErrorKind::Syntax,
                span,
                format!(
                    "{operator} cannot stand in {word}: a label item names the labels, joined \
                     by `:` or `&`"
                ),
            )
            .alternative(format!(
                "write the labels, as in {word} {}:{names}",
                gql_key(&target.name)
            ));
            Box::new(b)
        })?;
        Ok(LabelItem {
            labels: names,
            span: start.to(self.last),
        })
    }

    fn match_clause(&mut self) -> PResult<MatchClause> {
        let optional = self.eat_kw(Keyword::Optional);
        if let Some(keyword) = optional
            && matches!(self.peek().kind, TokenKind::LBrace | TokenKind::LParen)
        {
            return Err(self.optional_block(keyword));
        }
        let keyword = self.expect_kw(Keyword::Match, &["MATCH"])?;
        let start = optional.unwrap_or(keyword);
        let patterns = self.match_patterns()?;
        let where_clause = if self.eat_kw(Keyword::Where).is_some() {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(MatchClause {
            optional: optional.is_some(),
            patterns,
            where_clause,
            span: start.to(self.last),
        })
    }

    /// The refusal of `OPTIONAL { }` / `OPTIONAL ( )` at `OPTIONAL` (`keyword`).
    #[inline(never)]
    fn optional_block(&self, keyword: Span) -> Box<GqlErrorBuilder> {
        self.not_yet(
            keyword.to(self.peek().span),
            "an OPTIONAL block (OPTIONAL { } / OPTIONAL ( ))",
            "write each optional part as OPTIONAL MATCH, for example \
             MATCH (p:person) OPTIONAL MATCH (p)-[:created]->(s) RETURN p, s",
        )
    }

    /// The path patterns of a `MATCH` clause after `MATCH`, with their path search checks. Out
    /// of line, so the patterns' temporaries stay off the recursive path through `WHERE`.
    #[inline(never)]
    fn match_patterns(&mut self) -> PResult<Vec<PathPattern>> {
        self.check_match_prefix(true)?;
        let mut patterns = vec![self.path_pattern()?];
        while self.eat(&TokenKind::Comma).is_some() {
            patterns.push(self.path_pattern()?);
        }
        self.check_search_clause(&patterns)?;
        Ok(patterns)
    }

    /// Refuses the GQL match modes and path modes at the start of a `MATCH` (`TRAIL`,
    /// `DIFFERENT EDGES`, ...) by name. A path search prefix (`ANY SHORTEST`, `SHORTEST 3`,
    /// issue #41) is read by [`Parser::path_pattern`] when `search` allows it (a `MATCH`
    /// clause), else refused here too (the short body of `EXISTS { }`).
    fn check_match_prefix(&self, search: bool) -> PResult<()> {
        let token = self.peek();
        if search && token.keyword() == Some(Keyword::Shortest) {
            return Ok(());
        }
        if token.kind != TokenKind::Ident || self.nth(1).kind == TokenKind::Eq {
            return Ok(());
        }
        const PREFIXES: &[&str] = &[
            "ANY",
            "ALL",
            "WALK",
            "TRAIL",
            "ACYCLIC",
            "SIMPLE",
            "DIFFERENT",
            "REPEATABLE",
            "KEEP",
        ];
        let word = token.text.to_ascii_uppercase();
        if search && matches!(word.as_str(), "ANY" | "ALL") {
            return Ok(());
        }
        if PREFIXES.contains(&word.as_str()) {
            let span = token.span.to(self.nth(1).span);
            let (what, alternative) = if self.nth(1).keyword() == Some(Keyword::Shortest) {
                (
                    "shortest path search",
                    "write the search in a MATCH clause, as in MATCH p = ANY SHORTEST \
                     (a)-[:knows]->+(b) RETURN p",
                )
            } else {
                (
                    "a path search prefix or match mode",
                    "MATCH binds each edge at most once per clause (DIFFERENT EDGES, the GQL \
                     default); write the pattern without a prefix",
                )
            };
            return Err(self.not_yet(span, what, alternative));
        }
        Ok(())
    }

    fn path_pattern(&mut self) -> PResult<PathPattern> {
        let variable = self.path_variable();
        let search = self.path_search()?;
        let mut start = self.implicit_node();
        self.path_node(&mut start)?;
        let mut steps = Vec::new();
        let mut groups: Vec<GroupStep> = Vec::new();
        while self.path_step(&mut steps, &mut groups)? {}
        if let Some((_, true)) = search {
            self.expect(&TokenKind::RParen, &["`)`"])?;
        }
        let first = variable.as_ref().map_or(start.span, |v| v.span);
        let mut pattern = PathPattern {
            span: first.to(self.last),
            variable,
            start,
            steps,
            groups,
        };
        if let Some((search, _)) = search {
            self.attach_search(&mut pattern, search)?;
        }
        Ok(pattern)
    }

    /// The path search before a path pattern (issue #41), with whether it is a Neo4j-style
    /// function whose `)` closes the pattern: ISO `ANY SHORTEST`, `ALL SHORTEST`, `SHORTEST
    /// k`, `SHORTEST [k] GROUP(S)`, `ANY [k]`, each with an optional path mode (`TRAIL` only:
    /// Graphersal matches trails) and `PATH` / `PATHS`; `shortestPath(` / `allShortestPaths(`.
    /// `ALL` without `SHORTEST` and the other path modes are not yet supported. Out of line
    /// (rare), like the other frames under [`Parser::path_pattern`].
    #[inline(never)]
    fn path_search(&mut self) -> PResult<Option<(PathSearch, bool)>> {
        use super::ast::SearchForm;
        let token = self.peek();
        let word = token.text.to_ascii_uppercase();
        if token.kind == TokenKind::Ident && self.nth(1).kind == TokenKind::LParen {
            let form = match word.as_str() {
                "SHORTESTPATH" => Some((SearchForm::ShortestPath, PathSelector::Paths(1))),
                "ALLSHORTESTPATHS" => Some((SearchForm::AllShortestPaths, PathSelector::Groups(1))),
                _ => None,
            };
            if let Some((form, selector)) = form {
                let span = self.advance().span;
                self.advance();
                return Ok(Some((
                    PathSearch {
                        selector,
                        form,
                        span,
                    },
                    true,
                )));
            }
        }
        let shortest = token.keyword() == Some(Keyword::Shortest);
        if !shortest && (token.kind != TokenKind::Ident || !matches!(word.as_str(), "ANY" | "ALL"))
        {
            return Ok(None);
        }
        let start = self.advance().span;
        let selector = if shortest {
            let count = self.search_count()?;
            self.search_mode()?;
            let groups = self.peek().kind == TokenKind::Ident
                && matches!(
                    self.peek().text.to_ascii_uppercase().as_str(),
                    "GROUP" | "GROUPS"
                );
            if groups {
                self.advance();
                PathSelector::Groups(count.unwrap_or(1))
            } else {
                match count {
                    Some(k) => PathSelector::Paths(k),
                    None => {
                        let b = self.unexpected(&["a count", "GROUP"]).alternative(
                            "give the number of paths, as in MATCH p = SHORTEST 3 \
                             (a)-[:knows]->+(b) RETURN p, or write ALL SHORTEST",
                        );
                        return Err(Box::new(b));
                    }
                }
            }
        } else if self.at_kw(Keyword::Shortest) {
            self.advance();
            self.search_mode()?;
            if word == "ANY" {
                PathSelector::Paths(1)
            } else {
                PathSelector::Groups(1)
            }
        } else if word == "ANY" {
            let count = self.search_count()?;
            self.search_mode()?;
            PathSelector::Paths(count.unwrap_or(1))
        } else {
            return Err(self.not_yet(
                start.to(self.peek().span),
                "the ALL path search without SHORTEST",
                "leave ALL out: MATCH returns every match already (trails, each edge at most \
                 once); ALL SHORTEST selects the shortest ones, as in MATCH p = ALL SHORTEST \
                 (a)-[:knows]->+(b) RETURN p",
            ));
        };
        Ok(Some((
            PathSearch {
                selector,
                form: SearchForm::Iso,
                span: start.to(self.last),
            },
            false,
        )))
    }

    /// The optional count after `SHORTEST` / `ANY` (an unsigned integer literal, at least 1).
    fn search_count(&mut self) -> PResult<Option<u64>> {
        let TokenKind::Integer(k) = self.peek().kind else {
            return Ok(None);
        };
        let span = self.advance().span;
        if k == 0 {
            let b = self
                .syntax(span, "a path search selects at least one path")
                .alternative("write a count of 1 or more, as in SHORTEST 2");
            return Err(Box::new(b));
        }
        Ok(Some(k))
    }

    /// The optional path mode and `PATH` / `PATHS` of a path search: `TRAIL` is what
    /// Graphersal matches (no edge twice); `WALK`, `SIMPLE` and `ACYCLIC` are not yet
    /// supported.
    fn search_mode(&mut self) -> PResult<()> {
        if self.peek().kind != TokenKind::Ident {
            return Ok(());
        }
        let word = self.peek().text.to_ascii_uppercase();
        match word.as_str() {
            "TRAIL" => {
                self.advance();
            }
            "WALK" | "SIMPLE" | "ACYCLIC" => {
                return Err(self.not_yet(
                    self.peek().span,
                    &format!("the {word} path mode"),
                    "a path search finds trails (each edge at most once, the ISO TRAIL mode): \
                     write TRAIL or leave the mode out",
                ));
            }
            _ => {}
        }
        if self.peek().kind == TokenKind::Ident
            && matches!(
                self.peek().text.to_ascii_uppercase().as_str(),
                "PATH" | "PATHS"
            )
        {
            self.advance();
        }
        Ok(())
    }

    /// Puts `search` on the one edge of `pattern` (issue #41; a fixed-length edge as `{1,1}`),
    /// the only pattern shape a path search supports yet; checks the Neo4j-style lower bound
    /// (0 or 1).
    #[inline(never)]
    fn attach_search(&self, pattern: &mut PathPattern, search: PathSearch) -> PResult<()> {
        use super::ast::SearchForm;
        let function = search.form != SearchForm::Iso;
        let edge = match (pattern.groups.is_empty(), pattern.steps.as_mut_slice()) {
            (true, [step]) => &mut step.edge,
            _ => {
                let alternative = if function {
                    "search over one edge, as in MATCH p = \
                     shortestPath((a)-[:knows*..30]->(b)) RETURN p, or use Gremlin \
                     shortest_path() / repeat(), for example \
                     g.v(\"1\").repeat(__.out().simple_path()).until(__.has_id(\"5\")).path().limit(1)"
                } else {
                    "search over one edge, quantified or not, as in MATCH p = ANY SHORTEST \
                     (a)-[:knows]->+(b) RETURN p"
                };
                return Err(self.not_yet(
                    search.span,
                    "a shortest path search over a pattern other than one edge",
                    alternative,
                ));
            }
        };
        // A fixed-length edge is searched as `{1,1}` (one length: every pair's edges, ANY
        // SHORTEST keeping one of parallel edges), its variable one edge.
        let span = edge.span;
        let quantifier = edge.quantifier.get_or_insert(Quantifier {
            min: 1,
            max: Some(1),
            cypher: false,
            empty: false,
            span,
            search: None,
            single: true,
        });
        if function && quantifier.min > 1 {
            let name = self.text(search.span).to_string();
            let b = self
                .syntax(
                    quantifier.span,
                    format!(
                        "{name}() takes a variable-length edge whose lower bound is 0 or 1, \
                         not {}",
                        quantifier.min
                    ),
                )
                .alternative(
                    "write *..n or *0..n, or the ISO form, which takes any bounds: MATCH p = \
                     ANY SHORTEST (a)-[:knows]->{2,5}(b) RETURN p",
                );
            return Err(Box::new(b));
        }
        quantifier.search = Some(search);
        Ok(())
    }

    /// Refuses the other patterns of a `MATCH` clause next to a path search (issue #41): only
    /// node patterns may stand beside it (the edges of one clause differ from each other, which
    /// a selected path would have to be checked against).
    fn check_search_clause(&self, patterns: &[PathPattern]) -> PResult<()> {
        if !patterns.iter().any(path_search_of_pattern) {
            return Ok(());
        }
        let mut searches = 0;
        for pattern in patterns {
            let search = path_search_of_pattern(pattern);
            searches += usize::from(search);
            let edges = !pattern.steps.is_empty() || !pattern.groups.is_empty();
            if (edges && !search) || searches > 1 {
                return Err(self.not_yet(
                    pattern.span,
                    "another edge pattern in the MATCH clause of a shortest path search",
                    "write it in a MATCH clause of its own, as in MATCH (a)-[:knows]->(c) \
                     MATCH p = ANY SHORTEST (c)-[:knows]->+(b) RETURN p",
                ));
            }
        }
        Ok(())
    }

    /// One connector of a path after its first node: an edge with the node it leads to
    /// (pushed onto the steps of the last group, else onto `steps`), or a parenthesized path
    /// pattern with the node after it; `false` at the end of the path. Out of line, like every
    /// function between [`Parser::path_pattern`] and [`Parser::node_pattern`], so the frames
    /// under each nested expression stay small (unoptimized builds give every temporary a
    /// stack slot).
    #[inline(never)]
    fn path_step(
        &mut self,
        steps: &mut Vec<PatternStep>,
        groups: &mut Vec<GroupStep>,
    ) -> PResult<bool> {
        if self.group_ahead() {
            self.group_step(groups)?;
            return Ok(true);
        }
        let target = match groups.last_mut() {
            Some(group) => &mut group.steps,
            None => steps,
        };
        if !self.path_edge(false, target)? {
            return Ok(false);
        }
        if let Some(step) = target.last_mut() {
            self.path_node(&mut step.node)?;
        }
        Ok(true)
    }

    /// The edge of a path step with its quantifier, and the check that a node follows it,
    /// pushed onto `target` as a step with an implicit node for [`Parser::path_node`] to fill
    /// in place (no node or step moves through the frames between [`Parser::path_pattern`]
    /// and [`Parser::node_pattern`]); `false` at the end of the chain. In a parenthesized path
    /// pattern's body (`in_body`) a quantified edge is "not yet supported" (E17).
    #[inline(never)]
    fn path_edge(&mut self, in_body: bool, target: &mut Vec<PatternStep>) -> PResult<bool> {
        let Some(mut edge) = self.edge_pattern()? else {
            return Ok(false);
        };
        self.edge_quantifier(&mut edge)?;
        if in_body && let Some(quantifier) = &edge.quantifier {
            return Err(self.group_not_yet(GroupNotYet::QuantifiedEdge, quantifier.span));
        }
        if edge.quantifier.is_none() && !self.at(&TokenKind::LParen) {
            return Err(self.unexpected(&["`{`", "`*`", "`+`", "`(`"]));
        }
        let node = self.implicit_node();
        target.push(PatternStep { edge, node });
        Ok(true)
    }

    /// A node of a path where one may stand, written into `out`: the node pattern written
    /// there, or an implicit empty one before a parenthesized path pattern (stage 2e,
    /// [`PathPattern`]; `out` is left as it is, an implicit node).
    #[inline(never)]
    fn path_node(&mut self, out: &mut NodePattern) -> PResult<()> {
        if self.group_ahead() {
            return Ok(());
        }
        *out = self.node_pattern()?;
        self.check_node_quantifier()
    }

    /// An implicit empty node pattern, spanning nothing at the start of the current token.
    fn implicit_node(&self) -> NodePattern {
        let at = self.peek().span;
        NodePattern {
            variable: None,
            labels: None,
            properties: None,
            where_clause: None,
            span: Span {
                end: at.start,
                ..at
            },
        }
    }

    /// At `(`: whether a parenthesized path pattern starts here rather than a node pattern: a
    /// second `(`, or what only a parenthesized path pattern may hold first (a path variable
    /// `p =`, a path mode prefix such as `TRAIL (`), which the parser then refuses (E17). A
    /// node pattern never has these: a node's variable is followed by `:`, `IS`, `{`, `WHERE`
    /// or `)`.
    fn group_ahead(&self) -> bool {
        self.group_ahead_at(self.pos)
    }

    /// [`Parser::group_ahead`] at token `i` (a token scan for the lookaheads).
    fn group_ahead_at(&self, i: usize) -> bool {
        if self.token_at(i).kind != TokenKind::LParen {
            return false;
        }
        let next = self.token_at(i.saturating_add(1));
        let after = self.token_at(i.saturating_add(2));
        match &next.kind {
            TokenKind::LParen => true,
            TokenKind::QuotedIdent(_) => after.kind == TokenKind::Eq,
            TokenKind::Ident => {
                after.kind == TokenKind::Eq || self.prefix_word_index(i.saturating_add(1))
            }
            _ => false,
        }
    }

    /// Whether the token `i` ahead is a path mode or search prefix word ([`PATH_PREFIX_WORDS`])
    /// followed by what continues a prefix (`(`, a word, a count, `SHORTEST`), which no node
    /// pattern holds.
    fn prefix_word_at(&self, i: usize) -> bool {
        self.prefix_word_index(self.pos.saturating_add(i))
    }

    /// [`Parser::prefix_word_at`] at the absolute token index `i`.
    fn prefix_word_index(&self, i: usize) -> bool {
        let token = self.token_at(i);
        let next = self.token_at(i.saturating_add(1));
        token.kind == TokenKind::Ident
            && PATH_PREFIX_WORDS
                .iter()
                .any(|w| w.eq_ignore_ascii_case(token.text))
            && (matches!(
                next.kind,
                TokenKind::LParen | TokenKind::Ident | TokenKind::Integer(_)
            ) || next.keyword() == Some(Keyword::Shortest))
    }

    /// A parenthesized path pattern with its quantifier and the node juxtaposed after it (the
    /// written one, else an implicit one), pushed onto `groups`. One [`MAX_DEPTH`] level.
    #[inline(never)]
    fn group_step(&mut self, groups: &mut Vec<GroupStep>) -> PResult<()> {
        self.enter()?;
        let result = self.parenthesized_path();
        self.leave();
        let group = result?;
        let node = self.implicit_node();
        groups.push(GroupStep {
            group,
            node,
            steps: Vec::new(),
        });
        match groups.last_mut() {
            Some(step) if self.at(&TokenKind::LParen) => self.path_node(&mut step.node),
            _ => Ok(()),
        }
    }

    /// `( chain [WHERE expr] )` and its quantifier, at the `(`. The body is one chain with at
    /// least one edge and no quantifier; everything else GQL allows there is "not yet
    /// supported" (E17).
    #[inline(never)]
    fn parenthesized_path(&mut self) -> PResult<Box<ParenthesizedPath>> {
        let open = self.expect(&TokenKind::LParen, &["`(`"])?;
        self.check_group_body_start()?;
        let mut group = Box::new(ParenthesizedPath {
            start: self.implicit_node(),
            steps: Vec::new(),
            where_clause: None,
            quantifier: None,
            span: open,
        });
        self.path_node(&mut group.start)?;
        while self.body_step(&mut group.steps)? {}
        self.check_group_body_end()?;
        if self.eat_kw(Keyword::Where).is_some() {
            group.where_clause = Some(self.expr()?);
        }
        group.span =
            self.close_group(open, group.where_clause.is_some(), group.steps.is_empty())?;
        group.quantifier = self.group_quantifier()?;
        Ok(group)
    }

    /// One edge of a parenthesized path pattern's body with the node it leads to, pushed onto
    /// `steps`; `false` at the end of the chain. A quantified edge and a nested parenthesized
    /// path pattern are "not yet supported" (E17).
    #[inline(never)]
    fn body_step(&mut self, steps: &mut Vec<PatternStep>) -> PResult<bool> {
        if !self.path_edge(true, steps)? {
            return Ok(false);
        }
        if let Some(step) = steps.last_mut() {
            self.path_node(&mut step.node)?;
        }
        Ok(true)
    }

    /// Refuses what may open a parenthesized path pattern's body but is not yet supported
    /// there: a path variable, a path mode prefix, a nested parenthesized path pattern.
    fn check_group_body_start(&self) -> PResult<()> {
        let token = self.peek();
        match &token.kind {
            TokenKind::LParen if self.group_ahead() => {
                Err(self.group_not_yet(GroupNotYet::Nested, token.span))
            }
            _ if token.is_variable_name() && self.nth(1).kind == TokenKind::Eq => {
                Err(self.group_not_yet(GroupNotYet::PathVariable, token.span.to(self.nth(1).span)))
            }
            TokenKind::Ident if self.prefix_word_at(0) => {
                Err(self.group_not_yet(GroupNotYet::PathMode, token.span.to(self.nth(1).span)))
            }
            _ => Ok(()),
        }
    }

    /// Refuses what may follow a parenthesized path pattern's chain but is not yet supported
    /// there: a parenthesized path pattern juxtaposed inside it, a second pattern after `,`, a
    /// path pattern union `|` / `|+|`.
    fn check_group_body_end(&self) -> PResult<()> {
        let token = self.peek();
        if self.group_ahead() {
            return Err(self.group_not_yet(GroupNotYet::Nested, token.span));
        }
        match token.kind {
            TokenKind::Comma => Err(self.group_not_yet(GroupNotYet::SeveralPatterns, token.span)),
            TokenKind::Pipe => Err(self.group_not_yet(GroupNotYet::Alternation, token.span)),
            _ => Ok(()),
        }
    }

    /// The `)` of a parenthesized path pattern opened at `open`: the span from `(` to `)`. A
    /// body without an edge is "not yet supported" (E17), once its text is complete.
    fn close_group(&mut self, open: Span, has_where: bool, no_edge: bool) -> PResult<Span> {
        if !self.at(&TokenKind::RParen) {
            let expected: &[&str] = if has_where {
                &["`)`"]
            } else {
                &["an edge", "WHERE", "`)`"]
            };
            return Err(self.unexpected(expected));
        }
        self.advance();
        let span = open.to(self.last);
        if no_edge {
            return Err(self.group_not_yet(GroupNotYet::NoEdge, span));
        }
        Ok(span)
    }

    /// The quantifier after a parenthesized path pattern's `)`, if written: `{m,n}`, `{m,}`,
    /// `{,n}`, `{n}`, `*`, `+`, or `?` (`{0,1}`, GQL G037). A second quantifier is a syntax
    /// error.
    fn group_quantifier(&mut self) -> PResult<Option<Quantifier>> {
        let start = self.peek().span;
        let (min, max) = match self.peek().kind {
            TokenKind::Star => {
                self.advance();
                (0, None)
            }
            TokenKind::Plus => {
                self.advance();
                (1, None)
            }
            TokenKind::Question => {
                self.advance();
                (0, Some(1))
            }
            TokenKind::LBrace => self.braced_quantifier()?,
            _ => return Ok(None),
        };
        let quantifier = self.quantifier(min, max, false, start.to(self.last))?;
        if matches!(
            self.peek().kind,
            TokenKind::LBrace | TokenKind::Star | TokenKind::Plus | TokenKind::Question
        ) {
            let b = err(
                GqlErrorKind::Syntax,
                self.peek().span,
                "a parenthesized path pattern takes one quantifier",
            )
            .alternative("keep one quantifier, for example ((a)-->(b)){1,3}");
            return Err(Box::new(b));
        }
        Ok(Some(quantifier))
    }

    /// The "not yet supported" error of a construct inside a parenthesized path pattern (E17).
    fn group_not_yet(&self, what: GroupNotYet, span: Span) -> Box<GqlErrorBuilder> {
        let (text, alternative) = match what {
            GroupNotYet::Nested => (
                "a parenthesized path pattern nested in another one",
                "quantify the outer one only and write the inner path out, as in \
                 MATCH (a) ((x)-->(y)-->(z)){1,3} (b) RETURN b",
            ),
            GroupNotYet::QuantifiedEdge => (
                "a quantified edge inside a parenthesized path pattern",
                "write the edge out as often as needed inside the parentheses, as in \
                 ((x)-->()-->(y)){1,3}, or quantify the edge outside them, as in \
                 MATCH (a)-[:knows]->{1,3}(b) RETURN b",
            ),
            GroupNotYet::PathVariable => (
                "a path variable inside a parenthesized path pattern",
                "declare the path variable on the whole path, as in \
                 MATCH p = (a) ((x)-->(y)){1,3} (b) RETURN p",
            ),
            GroupNotYet::PathMode => (
                "a path mode or search prefix inside a parenthesized path pattern",
                "write the body without it: MATCH binds each edge at most once per clause \
                 (DIFFERENT EDGES, the GQL default)",
            ),
            GroupNotYet::SeveralPatterns => (
                "several path patterns inside a parenthesized path pattern",
                "write one chain inside the parentheses and the other pattern as a path of its \
                 own in the MATCH clause, as in MATCH (a) ((x)-->(y)){1,3} (b), (b)-->(c) \
                 RETURN c",
            ),
            GroupNotYet::Alternation => (
                "a path pattern union (| or |+|) inside a parenthesized path pattern",
                "use a label alternative on one edge, as in ((x)-[:knows|created]->(y)){1,3}, \
                 or write one query per alternative joined by UNION",
            ),
            GroupNotYet::NoEdge => (
                "a parenthesized path pattern without an edge",
                "put the condition on the node, as in MATCH (a WHERE a.age > 30) RETURN a, or \
                 give the body an edge, as in ((x)-->(y)){1,3}",
            ),
        };
        self.not_yet(span, text, alternative)
    }

    /// The path variable of `p = ...` with its `=`, if written.
    fn path_variable(&mut self) -> Option<Identifier> {
        let token = self.peek();
        if !token.is_variable_name() || self.nth(1).kind != TokenKind::Eq {
            return None;
        }
        let name = token.name().unwrap_or("").to_string();
        let span = self.advance().span;
        self.advance();
        if !self.variables.contains(&name) {
            self.variables.push(name.clone());
        }
        Some(Identifier { name, span })
    }

    /// Refuses a quantifier after a node pattern: GQL quantifies edges and parenthesized path
    /// patterns, never a single node.
    fn check_node_quantifier(&self) -> PResult<()> {
        let token = self.peek();
        if matches!(
            token.kind,
            TokenKind::LBrace | TokenKind::Star | TokenKind::Plus | TokenKind::Question
        ) {
            let b = err(
                GqlErrorKind::Syntax,
                token.span,
                "a quantifier cannot follow a node pattern; it repeats the edge before it",
            )
            .alternative(
                "quantify the edge, for example MATCH (a)-[:knows]->{1,3}(b) RETURN b, or \
                 repeat a pattern with its nodes as a quantified path pattern, for example \
                 MATCH (a) ((x:person)-[:knows]->(y)){1,3} (b) RETURN b",
            );
            return Err(Box::new(b));
        }
        Ok(())
    }

    /// A GQL quantifier after `edge` (`{m,n}`, `{m,}`, `{,n}`, `{n}`, `*`, `+`), if written.
    fn edge_quantifier(&mut self, edge: &mut EdgePattern) -> PResult<()> {
        let start = self.peek().span;
        let (min, max) = match self.peek().kind {
            TokenKind::Star => {
                self.advance();
                (0, None)
            }
            TokenKind::Plus => {
                self.advance();
                (1, None)
            }
            TokenKind::LBrace => self.braced_quantifier()?,
            _ => return Ok(()),
        };
        let span = start.to(self.last);
        if let Some(cypher) = &edge.quantifier {
            let b = err(
                GqlErrorKind::Syntax,
                span,
                "an edge takes one quantifier: the Cypher form inside the brackets or a GQL \
                 quantifier after the edge, not both",
            )
            .alternative(format!(
                "keep one of them, for example drop `{}` from the brackets",
                self.text(cypher.span)
            ));
            return Err(Box::new(b));
        }
        edge.quantifier = Some(self.quantifier(min, max, false, span)?);
        Ok(())
    }

    /// `{n}`, `{m,n}`, `{m,}`, `{,n}`, `{,}` from the `{`: the bounds.
    fn braced_quantifier(&mut self) -> PResult<(u64, Option<u64>)> {
        self.expect(&TokenKind::LBrace, &["`{`"])?;
        let lower = self.bound();
        if self.eat(&TokenKind::Comma).is_none() {
            let Some(n) = lower else {
                return Err(self.unexpected(&["an integer", "`,`"]));
            };
            self.expect(&TokenKind::RBrace, &["`,`", "`}`"])?;
            return Ok((n, Some(n)));
        }
        let upper = self.bound();
        if upper.is_none() {
            self.expect(&TokenKind::RBrace, &["an integer", "`}`"])?;
        } else {
            self.expect(&TokenKind::RBrace, &["`}`"])?;
        }
        Ok((lower.unwrap_or(0), upper))
    }

    /// An unsigned integer literal of a quantifier bound, if the current token is one.
    fn bound(&mut self) -> Option<u64> {
        match self.peek().kind {
            TokenKind::Integer(n) => {
                self.advance();
                Some(n)
            }
            _ => None,
        }
    }

    /// The quantifier `min..=max` written at `span`; when `min > max` a syntax error for the GQL
    /// form (ISO), the empty interval for the Cypher form (`*2..1` matches nothing, P0 U7).
    fn quantifier(
        &self,
        min: u64,
        max: Option<u64>,
        cypher: bool,
        span: Span,
    ) -> PResult<Quantifier> {
        if let Some(max) = max
            && min > max
        {
            if cypher {
                return Ok(Quantifier {
                    min: 0,
                    max: Some(0),
                    cypher,
                    empty: true,
                    span,
                    search: None,
                    single: false,
                });
            }
            let b = err(
                GqlErrorKind::Syntax,
                span,
                format!("the quantifier's lower bound {min} is greater than its upper bound {max}"),
            )
            .alternative(format!(
                "write the smaller bound first, for example {{{max},{min}}}"
            ));
            return Err(Box::new(b));
        }
        Ok(Quantifier {
            min,
            max,
            cypher,
            empty: false,
            span,
            search: None,
            single: false,
        })
    }

    /// Cypher's variable length inside the brackets of an edge, from the `*`: `*` (`{1,}`),
    /// `*n` (`{n}`), `*m..n`, `*..n` (`{1,n}`), `*m..` (`{m,}`); Memgraph's `*BFS` and the like
    /// are refused.
    fn cypher_quantifier(&mut self) -> PResult<Quantifier> {
        let star = self.peek().span;
        let next = self.nth(1);
        const MEMGRAPH: &[&str] = &["BFS", "DFS", "WSHORTEST", "ALLSHORTEST", "KSHORTEST"];
        if next.kind == TokenKind::Ident
            && MEMGRAPH.iter().any(|m| m.eq_ignore_ascii_case(next.text))
        {
            let b = err(
                GqlErrorKind::Refused,
                star.to(next.span),
                format!(
                    "*{} is a vendor path search extension, not part of GQL",
                    next.text
                ),
            )
            .alternative(
                "Gremlin repeat(), for example \
                 g.v(\"1\").repeat(__.out().simple_path()).until(__.has_id(\"5\")).path()",
            );
            return Err(Box::new(b));
        }
        self.advance();
        let lower = self.bound();
        let (min, max) = if self.eat(&TokenKind::DotDot).is_some() {
            (lower.unwrap_or(1), self.bound())
        } else {
            match lower {
                Some(n) => (n, Some(n)),
                None => (1, None),
            }
        };
        self.quantifier(min, max, true, star.to(self.last))
    }

    /// A variable declaration in a pattern: an identifier or a back-quoted identifier.
    fn pattern_variable(&mut self) -> PResult<Option<Identifier>> {
        let token = self.peek();
        match &token.kind {
            _ if token.is_variable_name() => {
                let name = token.name().unwrap_or("").to_string();
                let span = self.advance().span;
                if !self.variables.contains(&name) {
                    self.variables.push(name.clone());
                }
                Ok(Some(Identifier { name, span }))
            }
            _ => Ok(None),
        }
    }

    /// The variable, `:labels` / `IS labels`, inline map and `WHERE` of a node or edge.
    fn filler(&mut self, close: &TokenKind, close_text: &'static str) -> PResult<Filler> {
        let variable = self.pattern_variable()?;
        let token = self.peek();
        if let TokenKind::Keyword(k) = token.kind
            && variable.is_none()
            && !matches!(k, Keyword::Is | Keyword::Where)
        {
            if let Some(e) = self.construct_error() {
                return Err(e);
            }
            let b = err(
                GqlErrorKind::Syntax,
                token.span,
                format!("unexpected keyword {}", token.text),
            )
            .expected(["a variable", "`:`", "IS", "`{`", "WHERE", close_text])
            .alternative(format!(
                "{} is a keyword; to use it as a variable, write it back-quoted: `{}`",
                token.text, token.text
            ));
            return Err(Box::new(b));
        }
        let labels = if self.eat(&TokenKind::Colon).is_some() || self.eat_kw(Keyword::Is).is_some()
        {
            let (labels, height) = self.label_expr()?;
            self.inner_height = self.inner_height.max(height);
            Some(labels)
        } else {
            None
        };
        let quantifier = if close == &TokenKind::RBracket && self.at(&TokenKind::Star) {
            Some(self.cypher_quantifier()?)
        } else {
            None
        };
        let properties = if self.at(&TokenKind::LBrace) {
            let (map, height) = self.map_literal()?;
            self.inner_height = self.inner_height.max(height);
            Some(map)
        } else if let TokenKind::Parameter(_) = self.peek().kind {
            let b = err(
                GqlErrorKind::Syntax,
                self.peek().span,
                "a parameter cannot stand for the inline property map",
            )
            .alternative("write the properties one by one, for example {name: $name}");
            return Err(Box::new(b));
        } else {
            None
        };
        let where_clause = if self.eat_kw(Keyword::Where).is_some() {
            Some(self.expr()?)
        } else {
            None
        };
        if !self.at(close) {
            let mut expected = Vec::new();
            if labels.is_none() && properties.is_none() && where_clause.is_none() {
                if variable.is_none() {
                    expected.push("a variable");
                }
                expected.extend(["`:`", "IS"]);
            }
            // Cypher `[e:T*1..3]`: the quantifier follows the labels, inside the brackets.
            if close == &TokenKind::RBracket
                && quantifier.is_none()
                && properties.is_none()
                && where_clause.is_none()
            {
                expected.push("`*`");
            }
            if properties.is_none() && where_clause.is_none() {
                expected.push("`{`");
            }
            if where_clause.is_none() {
                expected.push("WHERE");
            }
            expected.push(close_text);
            return Err(self.unexpected(&expected));
        }
        Ok(Filler {
            variable,
            labels,
            properties,
            where_clause,
            quantifier,
        })
    }

    /// A node pattern at `(` (the callers check [`Parser::group_ahead`] first).
    fn node_pattern(&mut self) -> PResult<NodePattern> {
        let open = self.expect(&TokenKind::LParen, &["`(`"])?;
        let Filler {
            variable,
            labels,
            properties,
            where_clause,
            quantifier: _,
        } = self.filler(&TokenKind::RParen, "`)`")?;
        self.expect(&TokenKind::RParen, &["`)`"])?;
        Ok(NodePattern {
            variable,
            labels,
            properties,
            where_clause,
            span: open.to(self.last),
        })
    }

    /// The edge after a node, or `None` at the end of the path.
    fn edge_pattern(&mut self) -> PResult<Option<EdgePattern>> {
        let start = self.peek().span;
        let edge = |direction, abbreviated, span| EdgePattern {
            direction,
            abbreviated,
            variable: None,
            labels: None,
            properties: None,
            where_clause: None,
            quantifier: None,
            span,
        };
        match self.peek().kind {
            TokenKind::Minus => {
                self.advance();
                match self.peek().kind {
                    TokenKind::LBracket => self.bracketed_edge(start, false).map(Some),
                    TokenKind::RightArrow => {
                        self.advance();
                        Ok(Some(edge(EdgeDirection::Right, true, start.to(self.last))))
                    }
                    TokenKind::Minus => {
                        self.advance();
                        Ok(Some(edge(EdgeDirection::Any, true, start.to(self.last))))
                    }
                    TokenKind::LParen => {
                        Ok(Some(edge(EdgeDirection::Any, true, start.to(self.last))))
                    }
                    _ => Err(self.unexpected(&["`[`", "`->`", "`-`", "`(`"])),
                }
            }
            TokenKind::LeftArrow => {
                self.advance();
                match self.peek().kind {
                    TokenKind::LBracket => self.bracketed_edge(start, true).map(Some),
                    TokenKind::Minus => {
                        self.advance();
                        Ok(Some(edge(EdgeDirection::Left, true, start.to(self.last))))
                    }
                    TokenKind::RightArrow => {
                        self.advance();
                        Ok(Some(edge(EdgeDirection::Any, true, start.to(self.last))))
                    }
                    TokenKind::LParen => {
                        Ok(Some(edge(EdgeDirection::Left, true, start.to(self.last))))
                    }
                    // GQL `<->` (left or right), lexed as `<-` `>`.
                    TokenKind::Gt if self.last.touches(self.peek().span) => {
                        self.advance();
                        Ok(Some(edge(EdgeDirection::Any, true, start.to(self.last))))
                    }
                    _ => Err(self.unexpected(&["`[`", "`-`", "`->`", "`(`"])),
                }
            }
            TokenKind::RightArrow => {
                self.advance();
                Ok(Some(edge(EdgeDirection::Right, true, start.to(self.last))))
            }
            TokenKind::Tilde | TokenKind::TildeLeft | TokenKind::TildeRight => {
                Err(self.unexpected(&[]))
            }
            _ => Ok(None),
        }
    }

    /// `[filler]` and the closing arrow, after `-` (`left == false`) or `<-`.
    fn bracketed_edge(&mut self, start: Span, left: bool) -> PResult<EdgePattern> {
        self.expect(&TokenKind::LBracket, &["`[`"])?;
        let Filler {
            variable,
            labels,
            properties,
            where_clause,
            quantifier,
        } = self.filler(&TokenKind::RBracket, "`]`")?;
        self.expect(&TokenKind::RBracket, &["`]`"])?;
        let direction = match (left, &self.peek().kind) {
            (false, TokenKind::RightArrow) => EdgeDirection::Right,
            (false, TokenKind::Minus) => EdgeDirection::Any,
            (true, TokenKind::Minus) => EdgeDirection::Left,
            (true, TokenKind::RightArrow) => EdgeDirection::Any,
            (false, _) => return Err(self.unexpected(&["`->`", "`-`"])),
            (true, _) => return Err(self.unexpected(&["`-`", "`->`"])),
        };
        self.advance();
        Ok(EdgePattern {
            direction,
            abbreviated: false,
            variable,
            labels,
            properties,
            where_clause,
            quantifier,
            span: start.to(self.last),
        })
    }

    // ----- label expressions -----

    /// A label expression after `:`, `IS` or `IS LABELED`, with Cypher `:A:B` chaining.
    fn label_expr(&mut self) -> PResult<(LabelExpr, usize)> {
        let (mut expr, mut height) = self.label_or()?;
        if !self.at(&TokenKind::Colon) {
            return Ok((expr, height));
        }
        // Cypher `:A:B`: plain names only (mixing with `| & !` is ambiguous).
        if !matches!(expr.kind, LabelExprKind::Label(_)) {
            return Err(self.mixed_colon());
        }
        while self.eat(&TokenKind::Colon).is_some() {
            let (right, _) = self.label_or()?;
            if !matches!(right.kind, LabelExprKind::Label(_)) {
                return Err(self.mixed_colon_at(right.span));
            }
            let span = expr.span.to(right.span);
            height = self.height(height, span)?;
            expr = LabelExpr {
                kind: LabelExprKind::And(Box::new(expr), Box::new(right)),
                span,
            };
        }
        Ok((expr, height))
    }

    fn mixed_colon(&self) -> Box<GqlErrorBuilder> {
        self.mixed_colon_at(self.peek().span)
    }

    fn mixed_colon_at(&self, span: Span) -> Box<GqlErrorBuilder> {
        let b = err(
            GqlErrorKind::Syntax,
            span,
            "the Cypher form :A:B takes plain label names and cannot be mixed with | & !",
        )
        .alternative("write the conjunction with &, for example (v:A&(B|C))");
        Box::new(b)
    }

    fn label_or(&mut self) -> PResult<(LabelExpr, usize)> {
        let (mut expr, mut height) = self.label_and()?;
        while self.bar_ends != Some(self.open) && self.eat(&TokenKind::Pipe).is_some() {
            // Cypher spells a disjunction of edge types `:A|:B`: the colon after `|` is
            // optional (TCK Match3 [8]).
            self.eat(&TokenKind::Colon);
            let (right, right_height) = self.label_and()?;
            let span = expr.span.to(right.span);
            height = self.height(height.max(right_height), span)?;
            expr = LabelExpr {
                kind: LabelExprKind::Or(Box::new(expr), Box::new(right)),
                span,
            };
        }
        Ok((expr, height))
    }

    fn label_and(&mut self) -> PResult<(LabelExpr, usize)> {
        let (mut expr, mut height) = self.label_not()?;
        while self.eat(&TokenKind::Ampersand).is_some() {
            let (right, right_height) = self.label_not()?;
            let span = expr.span.to(right.span);
            height = self.height(height.max(right_height), span)?;
            expr = LabelExpr {
                kind: LabelExprKind::And(Box::new(expr), Box::new(right)),
                span,
            };
        }
        Ok((expr, height))
    }

    fn label_not(&mut self) -> PResult<(LabelExpr, usize)> {
        self.enter()?;
        let result = self.label_not_inner();
        self.leave();
        result
    }

    fn label_not_inner(&mut self) -> PResult<(LabelExpr, usize)> {
        let start = self.peek().span;
        match self.peek().kind {
            TokenKind::Bang => {
                self.advance();
                let (operand, height) = self.label_not()?;
                let span = start.to(operand.span);
                let height = self.height(height, span)?;
                Ok((
                    LabelExpr {
                        kind: LabelExprKind::Not(Box::new(operand)),
                        span,
                    },
                    height,
                ))
            }
            TokenKind::Percent => {
                self.advance();
                Ok((
                    LabelExpr {
                        kind: LabelExprKind::Wildcard,
                        span: start,
                    },
                    1,
                ))
            }
            TokenKind::LParen => {
                self.advance();
                let (inner, height) = self.label_or()?;
                self.expect(&TokenKind::RParen, &["`)`", "`|`", "`&`"])?;
                Ok((
                    LabelExpr {
                        kind: inner.kind,
                        span: start.to(self.last),
                    },
                    height,
                ))
            }
            _ => {
                let name = self.expect_name(&["a label", "`!`", "`%`", "`(`"])?;
                Ok((
                    LabelExpr {
                        span: name.span,
                        kind: LabelExprKind::Label(name),
                    },
                    1,
                ))
            }
        }
    }

    // ----- RETURN / ORDER BY -----

    fn return_clause(&mut self) -> PResult<ReturnClause> {
        let start = self.expect_kw(Keyword::Return, &["RETURN"])?;
        let (distinct, star, items) = self.projection()?;
        let span = start.to(self.last);
        let group_by = if self.at_group_by() {
            Some(self.group_by()?)
        } else {
            None
        };
        Ok(ReturnClause {
            distinct,
            star,
            items,
            group_by,
            span,
        })
    }

    /// Whether the current tokens are `GROUP BY` (`GROUP` is a name, not a reserved word).
    fn at_group_by(&self) -> bool {
        self.peek().kind == TokenKind::Ident
            && self.peek().text.eq_ignore_ascii_case("GROUP")
            && self.nth(1).keyword() == Some(Keyword::By)
    }

    /// `GROUP BY ('(' ')' | expr (',' expr)*)` (ISO GQL `<group by clause>`; the binder checks
    /// the keys against the items).
    fn group_by(&mut self) -> PResult<GroupBy> {
        let start = self.advance().span;
        self.expect_kw(Keyword::By, &["BY"])?;
        let mut keys = Vec::new();
        if self.at(&TokenKind::LParen) && self.nth(1).kind == TokenKind::RParen {
            self.advance();
            self.advance();
        } else {
            loop {
                keys.push(self.expr()?);
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
            }
        }
        Ok(GroupBy {
            keys,
            span: start.to(self.last),
        })
    }

    /// `DISTINCT? ('*' (',' item)* | item (',' item)*)` after `RETURN` or `WITH`.
    fn projection(&mut self) -> PResult<(bool, Option<Span>, Vec<ReturnItem>)> {
        let distinct = self.eat_kw(Keyword::Distinct).is_some();
        let mut star = None;
        let mut items = Vec::new();
        if let Some(span) = self.eat(&TokenKind::Star) {
            star = Some(span);
            if self.eat(&TokenKind::Comma).is_none() {
                return Ok((distinct, star, items));
            }
        }
        loop {
            if self.at(&TokenKind::Eof) && items.is_empty() && star.is_none() {
                return Err(self.unexpected(&["`*`", "an expression"]));
            }
            let expr = self.expr()?;
            let alias = if self.eat_kw(Keyword::As).is_some() {
                Some(self.expect_name(&["an alias"])?)
            } else {
                None
            };
            items.push(ReturnItem {
                span: expr.span.to(self.last),
                expr,
                alias,
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        Ok((distinct, star, items))
    }

    fn order_by(&mut self) -> PResult<OrderBy> {
        let start = self.expect_kw(Keyword::Order, &["ORDER BY"])?;
        self.expect_kw(Keyword::By, &["BY"])?;
        let mut items = Vec::new();
        loop {
            let expr = self.expr()?;
            let direction = match self.peek().keyword() {
                Some(Keyword::Asc | Keyword::Ascending) => {
                    self.advance();
                    SortDirection::Asc
                }
                Some(Keyword::Desc | Keyword::Descending) => {
                    self.advance();
                    SortDirection::Desc
                }
                _ => SortDirection::Asc,
            };
            if self.at_kw(Keyword::Nulls) {
                return Err(self.unexpected(&[]));
            }
            items.push(SortItem {
                span: expr.span.to(self.last),
                expr,
                direction,
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        Ok(OrderBy {
            items,
            span: start.to(self.last),
        })
    }

    // ----- expressions -----

    fn expr(&mut self) -> PResult<Expr> {
        let (expr, height) = self.expr_bp(0)?;
        self.inner_height = self.inner_height.max(height);
        Ok(expr)
    }

    /// An expression whose operators bind at least as tight as `min_bp`, with its tree height.
    fn expr_bp(&mut self, min_bp: u8) -> PResult<(Expr, usize)> {
        self.enter()?;
        let result = self.expr_bp_inner(min_bp);
        self.leave();
        result
    }

    // The recursive path of an expression (expr_bp -> expr_bp_inner -> prefix -> primary -> a
    // nested form -> expr_bp) is kept to thin dispatch functions: every arm with many
    // temporaries lives in a function of its own, so each nesting level costs little stack, also
    // in unoptimized builds (which give every temporary its own slot).

    fn expr_bp_inner(&mut self, min_bp: u8) -> PResult<(Expr, usize)> {
        let mut acc = self.prefix(min_bp)?;
        // Whether the last operator was a comparison, and whether `acc` is a chain of them.
        let (mut compared, mut chained) = (false, false);
        while let Some((infix, bp)) = self.infix() {
            if bp < min_bp {
                break;
            }
            if bp == BP_COMPARE && compared {
                acc = self.chained_comparison(acc, chained, infix)?;
                chained = true;
                continue;
            }
            compared = bp == BP_COMPARE;
            chained = false;
            acc = self.infix_rhs(acc, infix)?;
        }
        Ok(acc)
    }

    /// The operator at `infix` and its right operand. Out of line, so the recursive frame of
    /// [`Self::expr_bp_inner`] holds one result instead of one per operator form.
    #[inline(never)]
    fn infix_rhs(&mut self, acc: (Expr, usize), infix: Infix) -> PResult<(Expr, usize)> {
        match infix {
            Infix::Binary(op, bp) => self.binary_rhs(acc, op, bp + 1),
            Infix::LtMinus => self.lt_minus_rhs(acc),
            Infix::StartsWith => self.string_rhs(acc, BinaryOp::StartsWith),
            Infix::EndsWith => self.string_rhs(acc, BinaryOp::EndsWith),
            Infix::Is => self.is_rhs(acc),
        }
    }

    /// A chained comparison `a < b < c` (Cypher compatibility form, P0 U5): `a < b AND b < c`,
    /// the middle operand copied into the next comparison (evaluated once per comparison;
    /// every expression is pure). `acc` is the comparison before, or the chain so far
    /// (`chained`: an `AND` whose right operand is its last comparison). Out of line, so the
    /// recursive frame of [`Self::expr_bp_inner`] stays small.
    #[inline(never)]
    fn chained_comparison(
        &mut self,
        acc: (Expr, usize),
        chained: bool,
        infix: Infix,
    ) -> PResult<(Expr, usize)> {
        let last = match &acc.0.kind {
            ExprKind::Binary { right, .. } if chained => &**right,
            _ => &acc.0,
        };
        let middle = match &last.kind {
            ExprKind::Binary { right, .. } => ((**right).clone(), acc.1),
            _ => return Err(self.unexpected(&[])),
        };
        let comparison = match infix {
            Infix::Binary(op, bp) => self.binary_rhs(middle, op, bp + 1)?,
            Infix::LtMinus => self.lt_minus_rhs(middle)?,
            // Only comparisons have `BP_COMPARE`.
            Infix::StartsWith | Infix::EndsWith | Infix::Is => return Err(self.unexpected(&[])),
        };
        self.binary(BinaryOp::And, acc, comparison)
    }

    /// The operator token, then its right operand at `rbp`.
    fn binary_rhs(&mut self, left: (Expr, usize), op: BinaryOp, rbp: u8) -> PResult<(Expr, usize)> {
        self.advance();
        let right = self.expr_bp(rbp)?;
        self.binary(op, left, right)
    }

    /// `a<-1`: the `<-` token is `<` and a unary minus on the right operand.
    fn lt_minus_rhs(&mut self, left: (Expr, usize)) -> PResult<(Expr, usize)> {
        let arrow = self.advance().span;
        self.pending_minus = Some(Span {
            start: arrow.start.saturating_add(1),
            column: arrow.column.saturating_add(1),
            ..arrow
        });
        let right = self.expr_bp(BP_COMPARE + 1)?;
        self.binary(BinaryOp::Lt, left, right)
    }

    /// `STARTS WITH` / `ENDS WITH` and the right operand.
    fn string_rhs(&mut self, left: (Expr, usize), op: BinaryOp) -> PResult<(Expr, usize)> {
        self.advance();
        self.expect_kw(Keyword::With, &["WITH"])?;
        let right = self.expr_bp(BP_PREDICATE + 1)?;
        self.binary(op, left, right)
    }

    fn binary(
        &self,
        op: BinaryOp,
        (left, left_height): (Expr, usize),
        (right, right_height): (Expr, usize),
    ) -> PResult<(Expr, usize)> {
        let span = left.span.to(right.span);
        let height = self.height(left_height.max(right_height), span)?;
        Ok((
            Expr {
                kind: ExprKind::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            },
            height,
        ))
    }

    /// `IS [NOT] NULL`, `IS [NOT] LABELED labels`, `IS [NOT] SOURCE OF e`,
    /// `IS [NOT] DESTINATION OF e`.
    fn is_rhs(&mut self, (operand, height): (Expr, usize)) -> PResult<(Expr, usize)> {
        self.advance();
        let negated = self.eat_kw(Keyword::Not).is_some();
        if self.eat_kw(Keyword::Null).is_some() {
            let span = operand.span.to(self.last);
            let height = self.height(height, span)?;
            return Ok((
                Expr {
                    kind: ExprKind::IsNull {
                        operand: Box::new(operand),
                        negated,
                    },
                    span,
                },
                height,
            ));
        }
        if self.eat_kw(Keyword::Labeled).is_some() {
            let (labels, label_height) = self.label_expr()?;
            let span = operand.span.to(labels.span);
            let height = self.height(height.max(label_height), span)?;
            return Ok((
                Expr {
                    kind: ExprKind::IsLabeled {
                        operand: Box::new(operand),
                        labels,
                        negated,
                    },
                    span,
                },
                height,
            ));
        }
        if let Some(end) = endpoint_word(self.peek())
            && is_word(self.nth(1), "OF")
        {
            return self.is_endpoint_rhs((operand, height), end, negated);
        }
        if let Some(Keyword::True | Keyword::False | Keyword::Unknown) = self.peek().keyword() {
            return Err(self.not_yet(
                self.peek().span,
                "a truth value test (IS TRUE / IS FALSE / IS UNKNOWN)",
                "compare with = TRUE / = FALSE, or test IS NULL",
            ));
        }
        if negated {
            Err(self.unexpected(&["NULL", "LABELED", "SOURCE", "DESTINATION"]))
        } else {
            Err(self.unexpected(&["NOT", "NULL", "LABELED", "SOURCE", "DESTINATION"]))
        }
    }

    /// `SOURCE OF e` / `DESTINATION OF e` after `IS [NOT]`.
    fn is_endpoint_rhs(
        &mut self,
        (operand, height): (Expr, usize),
        end: Endpoint,
        negated: bool,
    ) -> PResult<(Expr, usize)> {
        self.advance();
        self.advance();
        let (edge, edge_height) = self.expr_bp(BP_PREDICATE + 1)?;
        let span = operand.span.to(edge.span);
        let height = self.height(height.max(edge_height), span)?;
        Ok((
            Expr {
                kind: ExprKind::IsEndpoint {
                    operand: Box::new(operand),
                    edge: Box::new(edge),
                    end,
                    negated,
                },
                span,
            },
            height,
        ))
    }

    /// The infix operator at the current token and its binding power.
    fn infix(&self) -> Option<(Infix, u8)> {
        let token = self.peek();
        let binary = |op, bp| Some((Infix::Binary(op, bp), bp));
        match &token.kind {
            TokenKind::Keyword(k) => match k {
                Keyword::Or => binary(BinaryOp::Or, BP_OR),
                Keyword::Xor => binary(BinaryOp::Xor, BP_XOR),
                Keyword::And => binary(BinaryOp::And, BP_AND),
                Keyword::Is => Some((Infix::Is, BP_PREDICATE)),
                Keyword::In => binary(BinaryOp::In, BP_PREDICATE),
                Keyword::Contains => binary(BinaryOp::Contains, BP_PREDICATE),
                Keyword::Starts if self.nth(1).keyword() == Some(Keyword::With) => {
                    Some((Infix::StartsWith, BP_PREDICATE))
                }
                Keyword::Ends if self.nth(1).keyword() == Some(Keyword::With) => {
                    Some((Infix::EndsWith, BP_PREDICATE))
                }
                _ => None,
            },
            TokenKind::Eq => binary(BinaryOp::Eq, BP_COMPARE),
            TokenKind::RegexMatch => binary(BinaryOp::RegexMatch, BP_PREDICATE),
            TokenKind::Ne => binary(BinaryOp::Ne, BP_COMPARE),
            TokenKind::Lt => binary(BinaryOp::Lt, BP_COMPARE),
            TokenKind::Le => binary(BinaryOp::Le, BP_COMPARE),
            TokenKind::Gt => binary(BinaryOp::Gt, BP_COMPARE),
            TokenKind::Ge => binary(BinaryOp::Ge, BP_COMPARE),
            TokenKind::LeftArrow => Some((Infix::LtMinus, BP_COMPARE)),
            TokenKind::Plus => binary(BinaryOp::Add, BP_ADD),
            TokenKind::Minus => binary(BinaryOp::Sub, BP_ADD),
            TokenKind::Concat => binary(BinaryOp::Concat, BP_ADD),
            TokenKind::Star => binary(BinaryOp::Mul, BP_MUL),
            TokenKind::Slash => binary(BinaryOp::Div, BP_MUL),
            TokenKind::Percent => binary(BinaryOp::Mod, BP_MUL),
            TokenKind::Caret => binary(BinaryOp::Pow, BP_POW),
            _ => None,
        }
    }

    /// A prefix operator with its operand, or a postfix expression.
    fn prefix(&mut self, min_bp: u8) -> PResult<(Expr, usize)> {
        if let Some(minus) = self.pending_minus.take() {
            return self.negate(minus);
        }
        match self.peek().kind {
            TokenKind::Keyword(Keyword::Not) => self.not_prefix(min_bp),
            TokenKind::Minus => {
                let minus = self.advance().span;
                self.negate(minus)
            }
            TokenKind::Plus => self.plus_prefix(),
            _ => {
                let (primary, height) = self.primary()?;
                self.postfix(primary, height)
            }
        }
    }

    fn not_prefix(&mut self, min_bp: u8) -> PResult<(Expr, usize)> {
        let start = self.peek().span;
        // Allowed where a NOT operand or anything looser may stand (`NOT NOT x`), not as the
        // operand of a comparison or a tighter operator (`a = NOT b`).
        if min_bp > BP_NOT + 1 {
            let b = err(
                GqlErrorKind::Syntax,
                start,
                "NOT binds looser than this operator",
            )
            .alternative("put the negated condition in parentheses: (NOT x)");
            return Err(Box::new(b));
        }
        self.advance();
        let operand = self.expr_bp(BP_NOT + 1)?;
        self.unary(UnaryOp::Not, start, operand)
    }

    fn plus_prefix(&mut self) -> PResult<(Expr, usize)> {
        let start = self.advance().span;
        let operand = self.expr_bp(BP_UNARY)?;
        self.unary(UnaryOp::Plus, start, operand)
    }

    /// The operand of a unary minus at `minus`; a number literal right after it is folded.
    fn negate(&mut self, minus: Span) -> PResult<(Expr, usize)> {
        if let Some(literal) = self.folded_number(minus)? {
            return self.postfix(literal, 1);
        }
        let operand = self.expr_bp(BP_UNARY)?;
        self.unary(UnaryOp::Minus, minus, operand)
    }

    /// A number literal right after a minus, negated (`-9223372036854775808` is `i64::MIN`).
    fn folded_number(&mut self, minus: Span) -> PResult<Option<Expr>> {
        let token = self.peek();
        let literal = match token.kind {
            TokenKind::Integer(n) => match 0i64.checked_sub_unsigned(n) {
                Some(value) => Literal::Integer(value),
                None => return Err(self.syntax(token.span, out_of_range(token.text))),
            },
            TokenKind::Float(f) => Literal::Float(-f),
            _ => return Ok(None),
        };
        self.advance();
        Ok(Some(Expr {
            kind: ExprKind::Literal(literal),
            span: minus.to(self.last),
        }))
    }

    fn unary(
        &self,
        op: UnaryOp,
        start: Span,
        (operand, height): (Expr, usize),
    ) -> PResult<(Expr, usize)> {
        let span = start.to(operand.span);
        let height = self.height(height, span)?;
        Ok((
            Expr {
                kind: ExprKind::Unary {
                    op,
                    operand: Box::new(operand),
                },
                span,
            },
            height,
        ))
    }

    /// Property access `.key`, Cypher `:Label` and a map projection `v {..}` after a primary.
    fn postfix(&mut self, mut expr: Expr, mut height: usize) -> PResult<(Expr, usize)> {
        loop {
            match self.peek().kind {
                TokenKind::Dot => {
                    self.advance();
                    let key = self.expect_name(&["a property name"])?;
                    let span = expr.span.to(key.span);
                    if self.at(&TokenKind::LParen) {
                        // A call continues the loop: `duration.between(a, b).days`.
                        (expr, height) = self.qualified_call(expr, key, span)?;
                        continue;
                    }
                    height = self.height(height, span)?;
                    expr = Expr {
                        kind: ExprKind::Property {
                            target: Box::new(expr),
                            key,
                        },
                        span,
                    };
                }
                TokenKind::Colon => {
                    self.advance();
                    let (labels, label_height) = self.label_expr()?;
                    let span = expr.span.to(labels.span);
                    height = self.height(height.max(label_height), span)?;
                    expr = Expr {
                        kind: ExprKind::IsLabeled {
                            operand: Box::new(expr),
                            labels,
                            negated: false,
                        },
                        span,
                    };
                }
                TokenKind::LBracket => (expr, height) = self.subscript(expr, height)?,
                TokenKind::LBrace if matches!(expr.kind, ExprKind::Variable(_)) => {
                    (expr, height) = self.map_projection(expr, height)?;
                }
                _ => return Ok((expr, height)),
            }
        }
    }

    /// `[i]`, `[a..b]`, `[a..]` or `[..b]` after `target`, at the `[` (stage 3f): an
    /// [`ExprKind::Index`]; `target['key']` with a string literal is the property access
    /// `target.key` (one meaning, the same plan: property pushdown and indexes serve it).
    #[inline(never)]
    fn subscript(&mut self, target: Expr, height: usize) -> PResult<(Expr, usize)> {
        self.enter()?;
        let result = self.subscript_parts();
        self.leave();
        let (subscript, brackets, inner) = result?;
        let span = target.span.to(brackets);
        let height = self.height(height.max(inner), span)?;
        let kind = match subscript {
            Subscript::At(Expr {
                kind: ExprKind::Literal(Literal::String(name)),
                span: key_span,
            }) => ExprKind::Property {
                target: Box::new(target),
                key: Identifier {
                    name,
                    span: key_span,
                },
            },
            subscript => ExprKind::Index(Box::new(IndexExpr {
                target,
                subscript,
                brackets,
            })),
        };
        Ok((Expr { kind, span }, height))
    }

    /// The part of a subscript from its `[` through its `]`, the span of the brackets and the
    /// greatest height of its expressions.
    fn subscript_parts(&mut self) -> PResult<(Subscript, Span, usize)> {
        let open = self.advance().span;
        let mut height = 0;
        let mut bound = |this: &mut Self| -> PResult<Option<Expr>> {
            if matches!(this.peek().kind, TokenKind::DotDot | TokenKind::RBracket) {
                return Ok(None);
            }
            let (expr, h) = this.expr_bp(0)?;
            height = height.max(h);
            Ok(Some(expr))
        };
        let from = bound(self)?;
        let subscript = if self.eat(&TokenKind::DotDot).is_some() {
            let to = bound(self)?;
            Subscript::Slice { from, to }
        } else {
            match from {
                Some(index) => Subscript::At(index),
                None => return Err(self.unexpected(&["an expression", "`..`"])),
            }
        };
        self.expect(&TokenKind::RBracket, &["`]`"])?;
        Ok((subscript, open.to(self.last), height))
    }

    /// `X.name(` after a primary, at the `(` (stage 3g): a call of a qualified temporal
    /// function when `X` is a plain name and `X.name` is a [`FUNCTIONS`] row (`date.truncate`,
    /// `duration.between`, ...), its not-yet / refused error when it is one of
    /// [`NOT_YET_FUNCTIONS`] (`time.truncate`, `datetime.realtime`), else the namespaced-function
    /// refusal. Out of line: the postfix loop is recursive.
    #[inline(never)]
    fn qualified_call(
        &mut self,
        target: Expr,
        key: Identifier,
        span: Span,
    ) -> PResult<(Expr, usize)> {
        let qualified = match &target.kind {
            ExprKind::Variable(root) => format!("{}.{}", root.name, key.name),
            _ => return Err(self.namespaced_function(&target, &key, span)),
        };
        if !is_qualified_function(&qualified) {
            return Err(self.namespaced_function(&target, &key, span));
        }
        if let Some(unsupported) = lookup_unsupported_function(&qualified)
            && lookup_function(&qualified).is_none()
        {
            return Err(unsupported_function(unsupported, &qualified, span));
        }
        let Some(spec) = lookup_function(&qualified) else {
            return Err(self.namespaced_function(&target, &key, span));
        };
        let name = Identifier {
            name: qualified,
            span,
        };
        self.expect(&TokenKind::LParen, &["`(`"])?;
        self.check_call_modifiers(spec)?;
        let (args, height) = self.expr_list(&TokenKind::RParen, &["`,`", "`)`"])?;
        self.finish_call(spec, name, false, args, height)
    }

    /// The error for `a.b.c(...)`: a vendor function or procedure.
    fn namespaced_function(
        &self,
        target: &Expr,
        key: &Identifier,
        span: Span,
    ) -> Box<GqlErrorBuilder> {
        let mut root = target;
        while let ExprKind::Property { target, .. } = &root.kind {
            root = target;
        }
        let name = format!("{}()", self.text(span));
        let vendor = matches!(&root.kind, ExprKind::Variable(id)
            if ["apoc", "db", "dbms", "gds", "genai", "tx"]
                .iter()
                .any(|v| v.eq_ignore_ascii_case(&id.name)));
        let message = if vendor {
            format!("{name} is a vendor function, not part of GQL")
        } else {
            format!(
                "{name}: namespaced functions are not supported (`.{}` is not a property read here)",
                key.name
            )
        };
        let b = err(GqlErrorKind::Refused, span, message).alternative(
            "write what the function does as Gremlin steps after gql(), or use one of the gql() \
             functions: conversions (CAST, toString, toInteger, ...), strings (substring, \
             replace, split, btrim, upper, lower, ...), numbers (round, abs, sqrt, ...), lists \
             and elements (head, last, range, keys, properties, nodes, ...), dates and times \
             (date, localtime, localdatetime, datetime, duration, date.truncate, \
             duration.between, ...)",
        );
        Box::new(b)
    }

    fn text(&self, span: Span) -> &str {
        self.src.get(span.start..span.end).unwrap_or("")
    }

    /// The query with the text at `span` replaced by `with`, as a runnable `g.gql(..)` (rule
    /// 6); `None` when it is too long to quote.
    fn rewritten(&self, span: Span, with: &str) -> Option<String> {
        let before = self.src.get(..span.start)?;
        let after = self.src.get(span.end..)?;
        let quoted = crate::value::literal::rhai_query(&format!("{before}{with}{after}"))?;
        Some(format!("g.gql({quoted})"))
    }

    /// Dispatches on the first token of a primary expression (nested forms in own functions).
    fn primary(&mut self) -> PResult<(Expr, usize)> {
        match &self.peek().kind {
            TokenKind::LParen if self.pattern_ahead() => self.pattern_predicate(),
            TokenKind::LParen => self.parenthesized(),
            TokenKind::LBracket => self.list(),
            TokenKind::LBrace => self.map_expr(),
            TokenKind::Ident if self.record_ahead() => self.record_constructor(),
            TokenKind::Keyword(Keyword::Case) => self.case_expr(),
            // One arm for `EXISTS`, `COUNT {` and `COLLECT {`: every arm costs a stack slot of
            // this recursive function.
            _ if self.keyword_subquery_ahead() => self.keyword_subquery(),
            TokenKind::Ident | TokenKind::QuotedIdent(_) | TokenKind::Keyword(_)
                if self.nth(1).kind == TokenKind::LParen =>
            {
                self.function_call()
            }
            TokenKind::Ident if self.temporal_literal_ahead() => self.temporal_literal(),
            _ => self.atom().map(|atom| (atom, 1)),
        }
    }

    /// Whether a temporal literal (`DATE '..'`, `TIME '..'`, `ZONED TIME '..'`, ...) or a bare
    /// clock (`CURRENT_DATE`, `CURRENT_TIME`, `CURRENT_TIMESTAMP`, `LOCAL_TIME`,
    /// `LOCAL_TIMESTAMP`) starts at the current plain identifier (temporal v2, module docs).
    fn temporal_literal_ahead(&self) -> bool {
        let first = self.peek().text;
        if temporal_clock(first).is_some() {
            return true;
        }
        let second = self.nth(1);
        if temporal_literal_word(first, None).is_some() {
            return matches!(second.kind, TokenKind::Str(_));
        }
        second.kind == TokenKind::Ident
            && temporal_literal_word(first, Some(second.text)).is_some()
            && matches!(self.nth(2).kind, TokenKind::Str(_))
    }

    /// A temporal literal or a bare clock, at its first word ([`temporal_literal_ahead`]
    /// holds): the call of the constructor it stands for, `DATE '2024-01-05'` as
    /// `date('2024-01-05')`, `CURRENT_TIME` as `zoned_time()`. `TIME '..'` and
    /// `DATETIME '..'` / `TIMESTAMP '..'` are the zoned type when the text has an offset or a
    /// zone, the local one otherwise (ISO GQL); `ZONED X '..'` needs an offset or a zone and
    /// `LOCAL X '..'` refuses one (its constructor's error).
    ///
    /// [`temporal_literal_ahead`]: Parser::temporal_literal_ahead
    #[inline(never)]
    fn temporal_literal(&mut self) -> PResult<(Expr, usize)> {
        let first = self.advance();
        if let Some(function) = temporal_clock(first.text) {
            let call = ExprKind::FunctionCall {
                name: Identifier {
                    name: function.to_string(),
                    span: first.span,
                },
                distinct: false,
                args: CallArgs::Exprs(Vec::new()),
            };
            return Ok((
                Expr {
                    kind: call,
                    span: first.span,
                },
                1,
            ));
        }
        let qualifier = match self.peek().kind {
            TokenKind::Ident => Some(self.advance().text),
            _ => None,
        };
        let text = self.advance();
        let span = first.span.to(text.span);
        let TokenKind::Str(value) = &text.kind else {
            return Err(self.syntax(span, "a temporal literal needs a string literal"));
        };
        let Some(word) = temporal_literal_word(first.text, qualifier) else {
            return Err(self.syntax(span, "not a temporal literal"));
        };
        let function = match word {
            LiteralWord::Fixed(function) => function,
            LiteralWord::Time if has_zone(TemporalKind::Time, value) => "zoned_time",
            LiteralWord::Time => "local_time",
            LiteralWord::DateTime if has_zone(TemporalKind::LocalDateTime, value) => {
                "zoned_datetime"
            }
            LiteralWord::DateTime => "local_datetime",
            LiteralWord::Zoned(function, kind) => {
                if !has_zone(kind, value) {
                    let written = match qualifier {
                        Some(second) => format!("{} {}", first.text, second),
                        None => first.text.to_string(),
                    };
                    return Err(self.syntax(
                        span,
                        format!(
                            "a {} literal needs a UTC offset or a time zone in its text, as \
                             in '10:00:00+01:00'",
                            written.to_ascii_uppercase()
                        ),
                    ));
                }
                function
            }
        };
        let literal = Expr {
            kind: ExprKind::Literal(Literal::String(value.clone())),
            span: text.span,
        };
        let call = ExprKind::FunctionCall {
            name: Identifier {
                name: function.to_string(),
                span: first.span,
            },
            distinct: false,
            args: CallArgs::Exprs(vec![literal]),
        };
        let height = self.height(1, span)?;
        Ok((Expr { kind: call, span }, height))
    }

    /// A literal, parameter or variable (never recursive).
    fn atom(&mut self) -> PResult<Expr> {
        let token = self.peek();
        let span = token.span;
        let kind = match &token.kind {
            TokenKind::Integer(n) => match i64::try_from(*n) {
                Ok(value) => ExprKind::Literal(Literal::Integer(value)),
                Err(_) => return Err(self.syntax(span, out_of_range(token.text))),
            },
            TokenKind::Float(f) => ExprKind::Literal(Literal::Float(*f)),
            TokenKind::Str(s) => ExprKind::Literal(Literal::String(s.clone())),
            TokenKind::Parameter(name) => ExprKind::Parameter(name.clone()),
            TokenKind::Keyword(Keyword::True) => ExprKind::Literal(Literal::Bool(true)),
            TokenKind::Keyword(Keyword::False) => ExprKind::Literal(Literal::Bool(false)),
            TokenKind::Keyword(Keyword::Null) => ExprKind::Literal(Literal::Null),
            _ if token.is_variable_name() => ExprKind::Variable(Identifier {
                name: token.name().unwrap_or("").to_string(),
                span,
            }),
            _ => return Err(self.unexpected(&["an expression"])),
        };
        self.advance();
        Ok(Expr { kind, span })
    }

    // ----- subqueries: EXISTS and pattern predicates -----

    /// The token at index `i` (the end of input past the last one).
    fn token_at(&self, i: usize) -> &Token<'a> {
        self.tokens.get(i).unwrap_or(&self.eof)
    }

    /// The index after the bracket group that opens at token `i` (`(`, `[` or `{`, nested groups
    /// of any kind counted alike), or `None` when token `i` opens none or the group is not
    /// closed.
    fn skip_group(&self, i: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut j = i;
        loop {
            match self.token_at(j).kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return j.checked_add(1);
                    }
                }
                TokenKind::Eof => return None,
                _ => {}
            }
            if depth == 0 {
                return None;
            }
            j = j.checked_add(1)?;
        }
    }

    /// The edge starting at token `i` (right after a node pattern) and the index after it, if
    /// the tokens there read as one.
    fn edge_ahead(&self, i: usize) -> Option<(usize, EdgeAhead)> {
        let first = self.token_at(i);
        let next = self.token_at(i.saturating_add(1));
        let adjacent = if first.span.touches(next.span) {
            EdgeAhead::Strong
        } else {
            EdgeAhead::Weak
        };
        let after = i.saturating_add(2);
        match (&first.kind, &next.kind) {
            (TokenKind::RightArrow, _) => Some((i.saturating_add(1), EdgeAhead::Decisive)),
            (TokenKind::Minus | TokenKind::LeftArrow, TokenKind::LBracket) => {
                let close = self.skip_group(i.saturating_add(1))?;
                match self.token_at(close).kind {
                    TokenKind::RightArrow => Some((close.saturating_add(1), EdgeAhead::Decisive)),
                    TokenKind::Minus => Some((close.saturating_add(1), EdgeAhead::Strong)),
                    _ => None,
                }
            }
            (TokenKind::Minus | TokenKind::LeftArrow, TokenKind::RightArrow) => {
                Some((after, EdgeAhead::Decisive))
            }
            (TokenKind::LeftArrow, TokenKind::Gt) if adjacent == EdgeAhead::Strong => {
                Some((after, EdgeAhead::Decisive))
            }
            (TokenKind::Minus | TokenKind::LeftArrow, TokenKind::Minus) => Some((after, adjacent)),
            (TokenKind::Minus | TokenKind::LeftArrow, TokenKind::LParen) => {
                Some((i.saturating_add(1), EdgeAhead::Weak))
            }
            _ => None,
        }
    }

    /// At `(` where an expression stands: whether a Cypher pattern predicate starts here (a
    /// node pattern, then an edge no expression operator could mean). A bounded token scan, no
    /// parse: `(a) - (b)` and `(a)<-(b)` stay arithmetic / a comparison, `(a)-->(b)`,
    /// `(a)--(b)`, `(a)-[:T]-(b)` and `(a)-(b)-->(c)` are patterns (module docs).
    fn pattern_ahead(&self) -> bool {
        self.pattern_ahead_at(self.pos)
    }

    /// [`Parser::pattern_ahead`] at token `i`. Stage 2e: a parenthesized path pattern counts
    /// as a pattern element where it stands ([`Parser::group_predicate_at`]), and a node
    /// followed by `((` is a pattern (a juxtaposed parenthesized path pattern: `(n) (` is no
    /// expression).
    fn pattern_ahead_at(&self, i: usize) -> bool {
        self.chain_ahead_at(i, true)
    }

    /// The scan of [`Parser::pattern_ahead_at`]; `groups` false reads `((` as a node group
    /// (the body of a parenthesized path pattern, so the scan never recurses).
    #[inline(never)]
    fn chain_ahead_at(&self, mut i: usize, groups: bool) -> bool {
        for _ in 0..=PREDICATE_LOOKAHEAD_EDGES {
            if self.token_at(i).kind != TokenKind::LParen {
                return false;
            }
            if groups && self.token_at(i.saturating_add(1)).kind == TokenKind::LParen {
                return self.group_predicate_at(i);
            }
            let Some(end) = self.skip_group(i) else {
                return false;
            };
            if groups
                && self.token_at(end).kind == TokenKind::LParen
                && self.token_at(end.saturating_add(1)).kind == TokenKind::LParen
            {
                return true;
            }
            let Some((after, edge)) = self.edge_ahead(end) else {
                return false;
            };
            if edge == EdgeAhead::Decisive {
                return true;
            }
            let Some(j) = self.edge_quantifier_end(after) else {
                return false;
            };
            if self.token_at(j).kind != TokenKind::LParen {
                return false;
            }
            if edge == EdgeAhead::Strong {
                return true;
            }
            i = j;
        }
        false
    }

    /// At `((` where an expression stands: whether a parenthesized path pattern opens at token
    /// `i` rather than a parenthesized expression. Its body must read as a pattern (a decisive
    /// or strong edge) ending at the closing `)` or at its `WHERE`, and something only a
    /// pattern continues with must follow the `)`: a quantifier `{..}` or `?`, a node or
    /// another parenthesized path pattern `(`, an edge that is no operator, or `*` / `+` not
    /// followed by an operand (`((a)-->(b)) * 2` stays arithmetic). So `((a)-->(b))` alone
    /// stays a parenthesized pattern predicate.
    #[inline(never)]
    fn group_predicate_at(&self, i: usize) -> bool {
        let body = i.saturating_add(1);
        let Some(close) = self.skip_group(i) else {
            return false;
        };
        let body_ends_at_close = self.pattern_end(body).is_some_and(|end| {
            let token = self.token_at(end);
            (token.kind == TokenKind::RParen && end.saturating_add(1) == close)
                || token.keyword() == Some(Keyword::Where)
        });
        if !body_ends_at_close || !self.chain_ahead_at(body, false) {
            return false;
        }
        match self.token_at(close).kind {
            TokenKind::LBrace | TokenKind::Question | TokenKind::LParen => true,
            TokenKind::Star | TokenKind::Plus => !self.operand_ahead(close.saturating_add(1)),
            _ => self
                .edge_ahead(close)
                .is_some_and(|(_, edge)| edge != EdgeAhead::Weak),
        }
    }

    /// Whether token `i` starts an operand of an arithmetic operator rather than continuing a
    /// pattern (a node `(` or an edge reads as the pattern: arithmetic on a pattern predicate's
    /// boolean is a type error anyway).
    fn operand_ahead(&self, i: usize) -> bool {
        let token = self.token_at(i);
        match &token.kind {
            TokenKind::LParen => false,
            TokenKind::Minus | TokenKind::LeftArrow if self.edge_ahead(i).is_some() => false,
            TokenKind::Ident
            | TokenKind::QuotedIdent(_)
            | TokenKind::Parameter(_)
            | TokenKind::Integer(_)
            | TokenKind::Float(_)
            | TokenKind::Str(_)
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::Minus
            | TokenKind::Plus => true,
            TokenKind::Keyword(k) => matches!(
                k,
                Keyword::Not
                    | Keyword::Null
                    | Keyword::True
                    | Keyword::False
                    | Keyword::Case
                    | Keyword::Exists
            ),
            _ => false,
        }
    }

    /// The index after an edge's quantifier (`{..}`, `*`, `+`) starting at token `j`, `j`
    /// itself when there is none; `None` for an unclosed `{`.
    fn edge_quantifier_end(&self, j: usize) -> Option<usize> {
        match self.token_at(j).kind {
            TokenKind::LBrace => self.skip_group(j),
            TokenKind::Star | TokenKind::Plus => Some(j.saturating_add(1)),
            _ => Some(j),
        }
    }

    /// A Cypher pattern predicate `(a)-[:T]->(b)`: an alias of `EXISTS { pattern }`.
    fn pattern_predicate(&mut self) -> PResult<(Expr, usize)> {
        self.enter()?;
        let saved_height = std::mem::replace(&mut self.inner_height, 0);
        let saved_variables = self.variables.len();
        let result = self.path_pattern();
        let inner = std::mem::replace(&mut self.inner_height, saved_height);
        self.variables.truncate(saved_variables);
        self.leave();
        let pattern = result?;
        let span = pattern.span;
        let clause = MatchClause {
            optional: false,
            patterns: vec![pattern],
            where_clause: None,
            span,
        };
        let body = (vec![clause], None);
        self.subquery(
            SubqueryKind::Exists,
            SubqueryForm::PatternPredicate,
            body,
            span,
            inner,
        )
    }

    /// The subquery expression of a parsed body whose own trees are at most `inner` high.
    fn subquery(
        &self,
        kind: SubqueryKind,
        form: SubqueryForm,
        (matches, query): SubqueryBody,
        span: Span,
        inner: usize,
    ) -> PResult<(Expr, usize)> {
        let height = self.height(inner, span)?;
        let subquery = SubqueryExpr {
            kind,
            form,
            matches,
            query,
            span,
        };
        Ok((
            Expr {
                kind: ExprKind::Subquery(Box::new(subquery)),
                span,
            },
            height,
        ))
    }

    /// `EXISTS { .. }` or `EXISTS ( .. )`, at `EXISTS`.
    fn exists_expr(&mut self) -> PResult<(Expr, usize)> {
        let keyword = self.advance().span;
        let (form, close, close_text) = match self.peek().kind {
            TokenKind::LBrace => (SubqueryForm::Braces, TokenKind::RBrace, "`}`"),
            TokenKind::LParen => (SubqueryForm::Parens, TokenKind::RParen, "`)`"),
            _ => return Err(self.unexpected(&["`{`", "`(`"])),
        };
        if form == SubqueryForm::Parens && !self.subquery_body_ahead() {
            return Err(self.exists_on_value(keyword));
        }
        self.subquery_after(SubqueryKind::Exists, form, keyword, &close, close_text)
    }

    /// Whether `EXISTS`, `COUNT {` or `COLLECT {` starts here.
    fn keyword_subquery_ahead(&self) -> bool {
        let token = self.peek();
        token.keyword() == Some(Keyword::Exists)
            || (self.nth(1).kind == TokenKind::LBrace && counted_kind(token).is_some())
    }

    /// `EXISTS ..`, or `COUNT { .. }` / `COLLECT { .. }` (openCypher compatibility forms, stage
    /// 2d), at the word.
    fn keyword_subquery(&mut self) -> PResult<(Expr, usize)> {
        let Some(kind) = counted_kind(self.peek()) else {
            return self.exists_expr();
        };
        let keyword = self.advance().span;
        self.subquery_after(
            kind,
            SubqueryForm::Braces,
            keyword,
            &TokenKind::RBrace,
            "`}`",
        )
    }

    /// The subquery whose word (`EXISTS`, `COUNT`, `COLLECT`) is `keyword`, at its opening
    /// bracket.
    fn subquery_after(
        &mut self,
        kind: SubqueryKind,
        form: SubqueryForm,
        keyword: Span,
        close: &TokenKind,
        close_text: &'static str,
    ) -> PResult<(Expr, usize)> {
        self.advance();
        self.enter()?;
        let saved_height = std::mem::replace(&mut self.inner_height, 0);
        let saved_variables = self.variables.len();
        let place = match (kind, form) {
            (SubqueryKind::Exists, SubqueryForm::Parens) => "EXISTS ( )",
            (SubqueryKind::Exists, _) => "EXISTS { }",
            (SubqueryKind::Count, _) => "COUNT { }",
            (SubqueryKind::Collect, _) => "COLLECT { }",
        };
        let saved_ban = self.write_ban.replace(place);
        let result = self.subquery_body(kind, form, close, close_text);
        self.write_ban = saved_ban;
        let inner = std::mem::replace(&mut self.inner_height, saved_height);
        self.variables.truncate(saved_variables);
        self.leave();
        let body = result?;
        self.subquery(kind, form, body, keyword.to(self.last), inner)
    }

    /// After `EXISTS (`: whether the next token can start a body (a pattern, `MATCH`, a clause
    /// refused inside a body, or the closing parenthesis) rather than a value (Cypher 4
    /// `exists(n.p)`).
    fn subquery_body_ahead(&self) -> bool {
        let token = self.nth(1);
        match &token.kind {
            TokenKind::LParen | TokenKind::RParen => true,
            _ if token.is_variable_name() && self.nth(2).kind == TokenKind::Eq => true,
            TokenKind::Ident | TokenKind::QuotedIdent(_) => false,
            TokenKind::Keyword(k) => matches!(
                k,
                Keyword::Match
                    | Keyword::Optional
                    | Keyword::With
                    | Keyword::Let
                    | Keyword::Filter
                    | Keyword::For
                    | Keyword::Unwind
                    | Keyword::Return
                    | Keyword::Call
            ),
            _ => false,
        }
    }

    /// The refusal of Cypher 4 `exists(value)`, at its `(`.
    fn exists_on_value(&self, keyword: Span) -> Box<GqlErrorBuilder> {
        let open = self.peek().span;
        let (span, argument) = match self.skip_group(self.pos) {
            Some(after) => {
                let close = self.token_at(after.saturating_sub(1)).span;
                let inside = Span {
                    start: open.end,
                    end: close.start,
                    ..open
                };
                (keyword.to(close), self.text(inside).trim())
            }
            None => (keyword.to(open), ""),
        };
        let mut alternative = "test a property with n.p IS NOT NULL".to_string();
        if !argument.is_empty() && argument.len() <= 80 && !argument.contains('\n') {
            alternative.push_str(&format!(", here {argument} IS NOT NULL"));
        }
        alternative.push_str(
            "; EXISTS tests a graph pattern, as in \
             MATCH (p:person) WHERE EXISTS { (p)-[:created]->() } RETURN p.name",
        );
        let b = err(
            GqlErrorKind::Refused,
            span,
            "exists(value), the Cypher 4 property test, is not supported: EXISTS takes a graph \
             pattern or MATCH clauses",
        )
        .alternative(alternative);
        Box::new(b)
    }

    /// The body of `EXISTS { .. }` / `EXISTS ( .. )` (`COUNT { .. }`, `COLLECT { .. }`) after
    /// its opening bracket, through `close`: `MATCH` clauses, a comma-separated pattern list
    /// with an optional `WHERE`, or in braces a whole query ending in `RETURN` (stage 2d).
    fn subquery_body(
        &mut self,
        kind: SubqueryKind,
        form: SubqueryForm,
        close: &TokenKind,
        close_text: &'static str,
    ) -> PResult<SubqueryBody> {
        if form == SubqueryForm::Braces && self.whole_query_body() {
            return self.whole_query_subquery(kind);
        }
        self.match_subquery_body(kind, form, close, close_text)
    }

    /// The body of [`Self::subquery_body`] that is `MATCH` clauses or a pattern list. Out of
    /// line, as are its errors, so the recursive path of whole-query bodies stays small.
    #[inline(never)]
    fn match_subquery_body(
        &mut self,
        kind: SubqueryKind,
        form: SubqueryForm,
        close: &TokenKind,
        close_text: &'static str,
    ) -> PResult<SubqueryBody> {
        let mut matches = Vec::new();
        let block = matches!(
            self.peek().keyword(),
            Some(Keyword::Match | Keyword::Optional)
        );
        if block {
            while let Some(Keyword::Match | Keyword::Optional) = self.peek().keyword() {
                if self.at_kw(Keyword::Optional) {
                    return Err(self.optional_in_subquery(kind));
                }
                matches.push(self.match_clause()?);
            }
        } else {
            let (start, patterns) = self.short_body_patterns(kind, form)?;
            let where_clause = if self.eat_kw(Keyword::Where).is_some() {
                Some(self.expr()?)
            } else {
                None
            };
            matches.push(MatchClause {
                optional: false,
                patterns,
                where_clause,
                span: start.to(self.last),
            });
        }
        if self.eat(close).is_some() {
            return Ok((matches, None));
        }
        Err(self.subquery_body_end(kind, form, &matches, block, close_text))
    }

    /// The refusal of `OPTIONAL MATCH` in a subquery body, at `OPTIONAL`.
    #[inline(never)]
    fn optional_in_subquery(&self, kind: SubqueryKind) -> Box<GqlErrorBuilder> {
        self.not_yet(
            self.peek().span.to(self.nth(1).span),
            &format!("OPTIONAL MATCH inside {}", kind_name(kind)),
            "leave the OPTIONAL MATCH out: an optional part never changes whether \
             EXISTS finds a match",
        )
    }

    /// The pattern list of a short subquery body (no `MATCH`) and the span of its start.
    #[inline(never)]
    fn short_body_patterns(
        &mut self,
        kind: SubqueryKind,
        form: SubqueryForm,
    ) -> PResult<(Span, Vec<PathPattern>)> {
        if let Some(e) = self.subquery_clause_error(kind, form) {
            return Err(e);
        }
        self.check_match_prefix(false)?;
        let path_variable = self.peek().is_variable_name() && self.nth(1).kind == TokenKind::Eq;
        if !self.at(&TokenKind::LParen) && !path_variable {
            return Err(self.unexpected(&["MATCH", "`(`"]));
        }
        let start = self.peek().span;
        let mut patterns = vec![self.path_pattern()?];
        while self.eat(&TokenKind::Comma).is_some() {
            patterns.push(self.path_pattern()?);
        }
        if let Some(pattern) = patterns.iter().find(|p| path_search_of_pattern(p)) {
            return Err(self.not_yet(
                pattern.span,
                &format!(
                    "a shortest path search in the short body of {}",
                    kind_name(kind)
                ),
                "write the body with MATCH, as in EXISTS { MATCH p = ANY SHORTEST \
                 (a)-[:knows]->+(b) }",
            ));
        }
        Ok((start, patterns))
    }

    /// The error at a token that does not continue a subquery body of `MATCH` clauses or a
    /// pattern list and is not its closing bracket.
    #[inline(never)]
    fn subquery_body_end(
        &self,
        kind: SubqueryKind,
        form: SubqueryForm,
        matches: &[MatchClause],
        block: bool,
        close_text: &'static str,
    ) -> Box<GqlErrorBuilder> {
        if let Some(e) = self.subquery_clause_error(kind, form) {
            return e;
        }
        let mut expected = Vec::new();
        if matches.last().is_some_and(|m| m.where_clause.is_none()) {
            expected.extend(["`,`", "WHERE"]);
        }
        if block {
            expected.push("MATCH");
        }
        expected.push(close_text);
        self.unexpected(&expected)
    }

    /// After the `{` of a subquery: whether its body is a whole query (stage 2d) rather than
    /// `MATCH` clauses or a pattern list: a bounded token scan up to the closing `}` finds a
    /// clause keyword other than `MATCH` at the body's own bracket level (`WITH` after `STARTS`
    /// / `ENDS` is an operator). `ORDER BY`, `OFFSET`, `LIMIT`, `UNION` and `NEXT` without a
    /// `RETURN` keep the stage 2b errors.
    fn whole_query_body(&self) -> bool {
        // The brackets open inside the body; a closing one that does not match (an unclosed
        // group in a broken pattern) ends the scan: the stage 2b parse reports it.
        let mut open: Vec<&TokenKind> = Vec::new();
        let mut i = self.pos;
        loop {
            let token = self.token_at(i);
            match &token.kind {
                kind @ (TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace) => {
                    open.push(kind);
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    let matching = match open.pop() {
                        Some(TokenKind::LParen) => token.kind == TokenKind::RParen,
                        Some(TokenKind::LBracket) => token.kind == TokenKind::RBracket,
                        Some(_) => token.kind == TokenKind::RBrace,
                        None => false,
                    };
                    if !matching {
                        return false;
                    }
                }
                TokenKind::Eof => return false,
                TokenKind::Keyword(keyword) if open.is_empty() => match keyword {
                    Keyword::Optional
                    | Keyword::Let
                    | Keyword::Filter
                    | Keyword::For
                    | Keyword::Unwind
                    | Keyword::Return
                    | Keyword::Call => return true,
                    Keyword::With => {
                        let operator = i.checked_sub(1).is_some_and(|before| {
                            matches!(
                                self.token_at(before).keyword(),
                                Some(Keyword::Starts | Keyword::Ends)
                            )
                        });
                        if !operator {
                            return true;
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
            i = match i.checked_add(1) {
                Some(next) => next,
                None => return false,
            };
        }
    }

    /// A whole-query body of `EXISTS` / `COUNT` / `COLLECT { .. }` after its `{`, through `}`.
    fn whole_query_subquery(&mut self, kind: SubqueryKind) -> PResult<SubqueryBody> {
        let ctx = Body::Subquery(kind);
        let body = self.composite(ctx)?;
        if self.eat(&TokenKind::RBrace).is_none() {
            return Err(self.after_query(&body, ctx));
        }
        Ok((Vec::new(), Some(body)))
    }

    /// The "not yet" error for a clause other than `MATCH` inside a pattern body or a
    /// parenthesized body (braces take a whole query, stage 2d).
    fn subquery_clause_error(
        &self,
        kind: SubqueryKind,
        form: SubqueryForm,
    ) -> Option<Box<GqlErrorBuilder>> {
        let token = self.peek();
        let word = match token.keyword()? {
            Keyword::With
            | Keyword::Let
            | Keyword::Filter
            | Keyword::For
            | Keyword::Unwind
            | Keyword::Return
            | Keyword::Offset
            | Keyword::Skip
            | Keyword::Limit => token.text.to_ascii_uppercase(),
            Keyword::Order => "ORDER BY".to_string(),
            Keyword::Call | Keyword::Union | Keyword::Next => token.text.to_ascii_uppercase(),
            _ => return None,
        };
        let open = if form == SubqueryForm::Parens {
            format!("{} ( )", kind_name(kind))
        } else {
            format!("{} {{ }}", kind_name(kind))
        };
        Some(self.not_yet(
            token.span,
            &format!("{word} inside {open} (a nested query)"),
            "EXISTS takes MATCH clauses in this version; write the condition into the WHERE \
             of a MATCH clause, as in MATCH (p:person) WHERE EXISTS { MATCH \
             (p)-[:created]->(s) WHERE s.lang = 'java' } RETURN p.name",
        ))
    }

    fn parenthesized(&mut self) -> PResult<(Expr, usize)> {
        let open = self.advance().span;
        let (inner, height) = self.expr_bp(0)?;
        self.expect(&TokenKind::RParen, &["`)`", "an operator"])?;
        Ok((
            Expr {
                kind: inner.kind,
                span: open.to(self.last),
            },
            height,
        ))
    }

    fn list(&mut self) -> PResult<(Expr, usize)> {
        if self.list_comprehension_ahead() {
            return self.list_comprehension();
        }
        if self.pattern_comprehension_ahead() {
            return self.pattern_comprehension();
        }
        let open = self.advance().span;
        let (items, height) = self.expr_list(&TokenKind::RBracket, &["`,`", "`]`"])?;
        let span = open.to(self.last);
        let height = self.height(height, span)?;
        Ok((
            Expr {
                kind: ExprKind::List(items),
                span,
            },
            height,
        ))
    }

    // ----- stage 2c: map projections and comprehensions -----

    /// At `{` after the variable `target`: the map projection `target {items}`.
    fn map_projection(&mut self, target: Expr, height: usize) -> PResult<(Expr, usize)> {
        self.enter()?;
        let result = self.projection_items();
        self.leave();
        let (items, braces, items_height) = result?;
        let span = target.span.to(braces);
        let height = self.height(height.max(items_height), span)?;
        Ok((
            Expr {
                kind: ExprKind::MapProjection(Box::new(MapProjection {
                    target,
                    items,
                    braces,
                })),
                span,
            },
            height,
        ))
    }

    /// The items of a map projection from its `{` through its `}`, the span of the braces and the
    /// greatest height of the item values.
    fn projection_items(&mut self) -> PResult<(Vec<ProjectionItem>, Span, usize)> {
        let open = self.advance().span;
        let mut items = Vec::new();
        let mut height = 0;
        if self.eat(&TokenKind::RBrace).is_some() {
            return Ok((items, open.to(self.last), height));
        }
        loop {
            if let Some(dot) = self.eat(&TokenKind::Dot) {
                if let Some(star) = self.eat(&TokenKind::Star) {
                    items.push(ProjectionItem::AllProperties(dot.to(star)));
                } else {
                    let key = self.expect_name(&["a property name", "`*`"])?;
                    items.push(ProjectionItem::Property(key));
                }
            } else {
                let variable = self.peek().is_variable_name();
                let key = self.expect_name(&["`.`", "a variable", "a key"])?;
                if self.eat(&TokenKind::Colon).is_some() {
                    let (value, value_height) = self.expr_bp(0)?;
                    height = height.max(value_height);
                    items.push(ProjectionItem::Entry(MapEntry { key, value }));
                } else if variable {
                    items.push(ProjectionItem::Variable(key));
                } else {
                    return Err(self.unexpected(&["`:`"]));
                }
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect(&TokenKind::RBrace, &["`,`", "`}`"])?;
        Ok((items, open.to(self.last), height))
    }

    /// At `[`: whether a list comprehension starts (a name, then `IN`).
    fn list_comprehension_ahead(&self) -> bool {
        self.nth(1).is_variable_name() && self.nth(2).keyword() == Some(Keyword::In)
    }

    /// `[x IN list WHERE cond | expr]`, at `[`.
    fn list_comprehension(&mut self) -> PResult<(Expr, usize)> {
        let open = self.advance().span;
        self.enter()?;
        let saved_bar = self.bar_ends;
        let saved_ban = self.write_ban.replace("a list comprehension");
        let result = self.comprehension_parts();
        self.write_ban = saved_ban;
        self.bar_ends = saved_bar;
        self.leave();
        let (comprehension, height) = result?;
        let span = open.to(self.last);
        let height = self.height(height, span)?;
        Ok((
            Expr {
                kind: ExprKind::ListComprehension(comprehension),
                span,
            },
            height,
        ))
    }

    /// The parts of a list comprehension after its `[` through its `]`, with the greatest
    /// height among them.
    /// Boxed and filled in place, so each nesting level's frame holds one pointer, not the
    /// comprehension.
    fn comprehension_parts(&mut self) -> PResult<(Box<ListComprehension>, usize)> {
        let token = self.advance();
        let variable = Identifier {
            name: token.name().unwrap_or("").to_string(),
            span: token.span,
        };
        self.advance();
        self.bar_ends = Some(self.open);
        let (list, mut height) = self.expr_bp(0)?;
        let mut comprehension = Box::new(ListComprehension {
            form: ComprehensionForm::List,
            variable,
            list,
            filter: None,
            map: None,
        });
        if self.eat_kw(Keyword::Where).is_some() {
            let (filter, filter_height) = self.expr_bp(0)?;
            height = height.max(filter_height);
            comprehension.filter = Some(filter);
        }
        if self.eat(&TokenKind::Pipe).is_some() {
            self.bar_ends = None;
            let (map, map_height) = self.expr_bp(0)?;
            height = height.max(map_height);
            comprehension.map = Some(map);
        }
        let expected: &[&str] = match (&comprehension.filter, &comprehension.map) {
            (_, Some(_)) => &["`]`"],
            (Some(_), None) => &["`|`", "`]`"],
            (None, None) => &["WHERE", "`|`", "`]`"],
        };
        self.comprehension_close(expected)?;
        Ok((comprehension, height))
    }

    /// At `[`: whether a pattern comprehension starts: a path pattern (after an optional
    /// `p =`) by the pattern-predicate lookahead, whose end is followed by `WHERE` or `|`.
    fn pattern_comprehension_ahead(&self) -> bool {
        let mut i = self.pos.saturating_add(1);
        if self.token_at(i).is_variable_name()
            && self.token_at(i.saturating_add(1)).kind == TokenKind::Eq
        {
            i = i.saturating_add(2);
        }
        if !self.pattern_ahead_at(i) {
            return false;
        }
        self.pattern_end(i).is_some_and(|end| {
            let token = self.token_at(end);
            token.kind == TokenKind::Pipe || token.keyword() == Some(Keyword::Where)
        })
    }

    /// The index after the path pattern whose first node pattern opens at token `i`, read as
    /// [`Parser::path_pattern`] reads it (node groups, parenthesized path patterns with their
    /// quantifier and juxtaposed `(`, edges as [`Parser::edge_ahead`] reads them, GQL
    /// quantifiers); `None` when the tokens there are no complete pattern. A token scan, no
    /// parse: every step moves forward, so it ends.
    fn pattern_end(&self, mut i: usize) -> Option<usize> {
        loop {
            if self.token_at(i).kind != TokenKind::LParen {
                return None;
            }
            let group = self.group_ahead_at(i);
            let mut end = self.skip_group(i)?;
            if group {
                end = match self.token_at(end).kind {
                    TokenKind::Question => end.saturating_add(1),
                    _ => self.edge_quantifier_end(end)?,
                };
            }
            if self.token_at(end).kind == TokenKind::LParen && (group || self.group_ahead_at(end)) {
                i = end;
                continue;
            }
            let Some((after, _)) = self.edge_ahead(end) else {
                return Some(end);
            };
            let j = self.edge_quantifier_end(after)?;
            if self.token_at(j).kind != TokenKind::LParen {
                return None;
            }
            i = j;
        }
    }

    /// `[p = (a)-[:T]->(b) WHERE cond | expr]`, at `[`. Like a subquery, the names declared in
    /// it do not feed the missing-`RETURN` alternative, and it is one level taller than the
    /// tallest tree inside it.
    fn pattern_comprehension(&mut self) -> PResult<(Expr, usize)> {
        let open = self.advance().span;
        self.enter()?;
        let saved_height = std::mem::replace(&mut self.inner_height, 0);
        let saved_variables = self.variables.len();
        let saved_bar = self.bar_ends;
        let saved_ban = self.write_ban.replace("a pattern comprehension");
        let result = self.pattern_comprehension_parts();
        self.write_ban = saved_ban;
        self.bar_ends = saved_bar;
        let inner = std::mem::replace(&mut self.inner_height, saved_height);
        self.variables.truncate(saved_variables);
        self.leave();
        let comprehension = result?;
        let span = open.to(self.last);
        let height = self.height(inner, span)?;
        Ok((
            Expr {
                kind: ExprKind::PatternComprehension(Box::new(comprehension)),
                span,
            },
            height,
        ))
    }

    /// The parts of a pattern comprehension after its `[` through its `]`.
    fn pattern_comprehension_parts(&mut self) -> PResult<PatternComprehension> {
        let pattern = self.path_pattern()?;
        self.bar_ends = Some(self.open);
        let where_clause = if self.eat_kw(Keyword::Where).is_some() {
            Some(self.expr()?)
        } else {
            None
        };
        let body = MatchClause {
            optional: false,
            span: pattern.span.to(self.last),
            patterns: vec![pattern],
            where_clause,
        };
        let expected: &[&str] = if body.where_clause.is_some() {
            &["`|`"]
        } else {
            &["WHERE", "`|`"]
        };
        self.expect(&TokenKind::Pipe, expected)?;
        self.bar_ends = None;
        let map = self.expr()?;
        self.comprehension_close(&["`]`"])?;
        Ok(PatternComprehension { body, map })
    }

    /// The `]` closing a comprehension; a `|` in its place most likely ended a label
    /// alternative too early (module docs), which the error explains.
    fn comprehension_close(&mut self, expected: &[&str]) -> PResult<()> {
        if self.eat(&TokenKind::RBracket).is_some() {
            return Ok(());
        }
        let error = self.unexpected(expected);
        if !self.at(&TokenKind::Pipe) {
            return Err(error);
        }
        Err(Box::new((*error).alternative(
            "a `|` in a comprehension ends its list or its WHERE condition; write a label \
             alternative there in parentheses, as in [x IN l WHERE x:(A|B) | x.name]",
        )))
    }

    /// Comma-separated expressions up to and including `close` (possibly none), with the
    /// greatest height among them.
    fn expr_list(&mut self, close: &TokenKind, expected: &[&str]) -> PResult<(Vec<Expr>, usize)> {
        let mut items = Vec::new();
        let mut height = 0;
        if self.eat(close).is_some() {
            return Ok((items, height));
        }
        loop {
            let (item, item_height) = self.expr_bp(0)?;
            height = height.max(item_height);
            items.push(item);
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect(close, expected)?;
        Ok((items, height))
    }

    fn map_expr(&mut self) -> PResult<(Expr, usize)> {
        let (map, height) = self.map_literal()?;
        Ok((
            Expr {
                span: map.span,
                kind: ExprKind::Map(map),
            },
            height,
        ))
    }

    /// At a name: whether the record constructor `RECORD {k: expr, ...}` starts. `RECORD` (any
    /// case, not back-quoted) followed by `{` and then `}` or `name :` is the constructor;
    /// followed by `{` and anything else (`.key`, `.*`, a variable item) it stays a variable
    /// with a map projection (module docs, "Record constructor").
    fn record_ahead(&self) -> bool {
        is_word(self.peek(), "RECORD")
            && self.nth(1).kind == TokenKind::LBrace
            && (self.nth(2).kind == TokenKind::RBrace
                || (self.nth(2).name().is_some() && self.nth(3).kind == TokenKind::Colon))
    }

    /// `RECORD {k: expr, ...}`, at `RECORD`: the same map value as the literal `{k: expr, ...}`.
    fn record_constructor(&mut self) -> PResult<(Expr, usize)> {
        let keyword = self.advance().span;
        let (map, height) = self.map_literal()?;
        Ok((
            Expr {
                span: keyword.to(map.span),
                kind: ExprKind::Map(map),
            },
            height,
        ))
    }

    fn map_literal(&mut self) -> PResult<(MapLiteral, usize)> {
        let open = self.expect(&TokenKind::LBrace, &["`{`"])?;
        let mut entries = Vec::new();
        let mut height = 0;
        if self.eat(&TokenKind::RBrace).is_none() {
            loop {
                let key = self.expect_name(&["a property name"])?;
                self.expect(&TokenKind::Colon, &["`:`"])?;
                let (value, value_height) = self.expr_bp(0)?;
                height = height.max(value_height);
                entries.push(MapEntry { key, value });
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
            }
            self.expect(&TokenKind::RBrace, &["`,`", "`}`"])?;
        }
        let span = open.to(self.last);
        let height = self.height(height, span)?;
        Ok((MapLiteral { entries, span }, height))
    }

    fn case_expr(&mut self) -> PResult<(Expr, usize)> {
        let start = self.advance().span;
        let mut height = 0;
        let operand = if self.at_kw(Keyword::When) {
            None
        } else {
            let (operand, operand_height) = self.expr_bp(0)?;
            height = operand_height;
            Some(operand)
        };
        let mut whens = Vec::new();
        while self.eat_kw(Keyword::When).is_some() {
            let (when, when_height) = self.expr_bp(0)?;
            self.expect_kw(Keyword::Then, &["THEN"])?;
            let (then, then_height) = self.expr_bp(0)?;
            height = height.max(when_height).max(then_height);
            whens.push(CaseWhen { when, then });
        }
        if whens.is_empty() {
            return Err(self.unexpected(&["WHEN"]));
        }
        let else_result = if self.eat_kw(Keyword::Else).is_some() {
            let (result, result_height) = self.expr_bp(0)?;
            height = height.max(result_height);
            Some(result)
        } else {
            None
        };
        self.case_end(&else_result)?;
        let span = start.to(self.last);
        let height = self.height(height, span)?;
        Ok((
            Expr {
                kind: ExprKind::Case(Box::new(CaseExpr {
                    operand,
                    whens,
                    else_result,
                })),
                span,
            },
            height,
        ))
    }

    fn case_end(&mut self, else_result: &Option<Expr>) -> PResult<Span> {
        let expected: &[&str] = if else_result.is_some() {
            &["END"]
        } else {
            &["WHEN", "ELSE", "END"]
        };
        self.expect_kw(Keyword::End, expected)
    }

    fn function_call(&mut self) -> PResult<(Expr, usize)> {
        if let Some(form) = list_function(self.peek().name().unwrap_or("")) {
            return self.list_function(form);
        }
        let spec = self.function_spec()?;
        let token = self.advance();
        let name = Identifier {
            name: token.name().unwrap_or("").to_string(),
            span: token.span,
        };
        self.expect(&TokenKind::LParen, &["`(`"])?;
        if spec.kind == FunctionKind::Aggregate {
            return self.aggregate_call(spec, name);
        }
        self.check_call_modifiers(spec)?;
        match spec.function {
            Function::Cast => return self.cast_call(name),
            Function::Trim => return self.trim_call(spec, name),
            Function::Substring => return self.substring_call(spec, name),
            _ => {}
        }
        let (args, height) = self.expr_list(&TokenKind::RParen, &["`,`", "`)`"])?;
        self.finish_call(spec, name, false, args, height)
    }

    /// Cypher's `all` / `any` / `none` / `single(x IN list WHERE cond)` (`form` the predicate)
    /// and `reduce(acc = init, x IN list | expr)` (`form` `None`), at the name (stage 2d, user
    /// decision D23): one [`ListComprehension`] node with its [`ComprehensionForm`]. One
    /// [`MAX_DEPTH`] level, like a list comprehension.
    #[inline(never)]
    fn list_function(&mut self, form: Option<ListPredicate>) -> PResult<(Expr, usize)> {
        let name = self.advance().span;
        self.expect(&TokenKind::LParen, &["`(`"])?;
        self.enter()?;
        let saved_bar = self.bar_ends;
        let place = match form {
            Some(ListPredicate::All) => "all( )",
            Some(ListPredicate::Any) => "any( )",
            Some(ListPredicate::None) => "none( )",
            Some(ListPredicate::Single) => "single( )",
            None => "reduce( )",
        };
        let saved_ban = self.write_ban.replace(place);
        let result = self.list_function_parts(form);
        self.write_ban = saved_ban;
        self.bar_ends = saved_bar;
        self.leave();
        let (comprehension, height) = result?;
        let span = name.to(self.last);
        let height = self.height(height, span)?;
        Ok((
            Expr {
                kind: ExprKind::ListComprehension(Box::new(comprehension)),
                span,
            },
            height,
        ))
    }

    /// The parts of [`Self::list_function`] after its `(` through its `)`, with the greatest
    /// height among them. Inside `reduce` a `|` at its own bracket level ends the list, as in a
    /// list comprehension.
    fn list_function_parts(
        &mut self,
        form: Option<ListPredicate>,
    ) -> PResult<(ListComprehension, usize)> {
        let mut height = 0;
        let accumulator = match form {
            Some(_) => None,
            None => {
                let variable = self.local_variable()?;
                self.expect(&TokenKind::Eq, &["`=`"])?;
                let (init, init_height) = self.expr_bp(0)?;
                height = init_height;
                self.expect(&TokenKind::Comma, &["`,`"])?;
                Some(ReduceAccumulator { variable, init })
            }
        };
        let variable = self.local_variable()?;
        self.expect_kw(Keyword::In, &["IN"])?;
        if accumulator.is_some() {
            self.bar_ends = Some(self.open);
        }
        let (list, list_height) = self.expr_bp(0)?;
        height = height.max(list_height);
        let (filter, map) = if accumulator.is_some() {
            self.expect(&TokenKind::Pipe, &["`|`"])?;
            self.bar_ends = None;
            let (map, map_height) = self.expr_bp(0)?;
            height = height.max(map_height);
            (None, Some(map))
        } else {
            self.expect_kw(Keyword::Where, &["WHERE"])?;
            let (filter, filter_height) = self.expr_bp(0)?;
            height = height.max(filter_height);
            (Some(filter), None)
        };
        self.expect(&TokenKind::RParen, &["`)`"])?;
        let form = match (form, accumulator) {
            (Some(predicate), _) => ComprehensionForm::Predicate(predicate),
            (None, Some(accumulator)) => ComprehensionForm::Reduce(Box::new(accumulator)),
            (None, None) => ComprehensionForm::List,
        };
        Ok((
            ListComprehension {
                form,
                variable,
                list,
                filter,
                map,
            },
            height,
        ))
    }

    /// The local variable of a list function: a plain or back-quoted name.
    fn local_variable(&mut self) -> PResult<Identifier> {
        if !self.peek().is_variable_name() {
            return Err(self.unexpected(&["a variable"]));
        }
        let token = self.advance();
        Ok(Identifier {
            name: token.name().unwrap_or("").to_string(),
            span: token.span,
        })
    }

    /// `CAST(operand AS type)` after its `(`.
    fn cast_call(&mut self, name: Identifier) -> PResult<(Expr, usize)> {
        let (operand, height) = self.expr_bp(0)?;
        self.expect_kw(Keyword::As, &["AS"])?;
        let (target, target_span) = self.cast_target()?;
        self.expect(&TokenKind::RParen, &["`)`"])?;
        let span = name.span.to(self.last);
        let height = self.height(height, span)?;
        Ok((
            Expr {
                kind: ExprKind::FunctionCall {
                    name,
                    distinct: false,
                    args: CallArgs::Cast {
                        operand: Box::new(operand),
                        target,
                        target_span,
                    },
                },
                span,
            },
            height,
        ))
    }

    /// The type name of `CAST`: one or two words (`CAST_TYPES`); a GQL type Graphersal has
    /// no values of is "not yet supported", an unknown name a syntax error with a suggestion.
    fn cast_target(&mut self) -> PResult<(CastTarget, Span)> {
        let first = self.peek().clone();
        let Some(word) = first.name() else {
            return Err(self.unexpected(&["a type name"]));
        };
        let second = self.nth(1).clone();
        let two = second
            .name()
            .filter(|_| second.kind != TokenKind::RParen)
            .map(|next| format!("{word} {next}"));
        let found = |text: &str| {
            CAST_TYPES
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(text))
                .map(|(_, target)| *target)
        };
        let (target, span, written) = match two
            .as_deref()
            .and_then(|two| found(two).map(|target| (target, two.to_string())))
        {
            Some((target, written)) => {
                self.advance();
                self.advance();
                (target, first.span.to(second.span), written)
            }
            None => match found(word) {
                Some(target) => {
                    self.advance();
                    (target, first.span, word.to_string())
                }
                None => (None, first.span, word.to_string()),
            },
        };
        if let Some(target) = target {
            return Ok((target, span));
        }
        let supported = "CAST supports INTEGER, FLOAT, STRING and BOOLEAN";
        if CAST_TYPES
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(&written))
            || UNSUPPORTED_CAST_TYPES
                .iter()
                .any(|name| name.eq_ignore_ascii_case(word))
        {
            return Err(self.not_yet(
                span,
                &format!("CAST to {}", written.to_ascii_uppercase()),
                supported,
            ));
        }
        let mut b = err(
            GqlErrorKind::Syntax,
            first.span,
            format!("unknown type {word} in CAST"),
        )
        .expected(["INTEGER", "FLOAT", "STRING", "BOOLEAN"])
        .alternative(supported);
        if let Some(close) = CAST_TYPES
            .iter()
            .filter(|(_, target)| target.is_some())
            .filter_map(|(name, _)| close_to(word, name).map(|d| (d, *name)))
            .min_by_key(|(d, _)| *d)
            .map(|(_, name)| name)
        {
            b = b.suggestion(close);
        }
        Err(Box::new(b))
    }

    /// `TRIM(...)` after its `(`: the SQL forms `TRIM([LEADING | TRAILING | BOTH] [c] FROM s)`
    /// become [`CallArgs::Trim`]; `TRIM(s)` and `trim(list, n)` are ordinary calls. The side
    /// words and `FROM` are contextual: a side word followed by `)`, `,`, `.` or an operator is
    /// a variable.
    fn trim_call(&mut self, spec: &FunctionSpec, name: Identifier) -> PResult<(Expr, usize)> {
        let side = trim_side(self.peek()).filter(|_| starts_operand(self.nth(1)));
        if let Some(side) = side {
            self.advance();
            let character = if is_word(self.peek(), "FROM") && starts_operand(self.nth(1)) {
                None
            } else {
                let (character, height) = self.expr_bp(0)?;
                if !is_word(self.peek(), "FROM") {
                    let b = err(
                        GqlErrorKind::Syntax,
                        self.peek().span,
                        format!("unexpected {}", describe(self.peek())),
                    )
                    .expected(["FROM"])
                    .alternative(
                        "write TRIM(LEADING 'x' FROM s), TRIM(LEADING FROM s) or ltrim(s)",
                    );
                    return Err(Box::new(b));
                }
                Some((character, height))
            };
            return self.trim_from(name, side, character);
        }
        if is_word(self.peek(), "FROM") && starts_operand(self.nth(1)) {
            return self.trim_from(name, TrimSide::Both, None);
        }
        let first = self.expr_bp(0)?;
        if is_word(self.peek(), "FROM") {
            return self.trim_from(name, TrimSide::Both, Some(first));
        }
        self.rest_of_call(spec, name, first)
    }

    /// From the `FROM` of a SQL `TRIM` to its `)`.
    fn trim_from(
        &mut self,
        name: Identifier,
        side: TrimSide,
        character: Option<(Expr, usize)>,
    ) -> PResult<(Expr, usize)> {
        self.advance();
        let (source, source_height) = self.expr_bp(0)?;
        self.expect(&TokenKind::RParen, &["`)`"])?;
        let span = name.span.to(self.last);
        let child = character
            .as_ref()
            .map_or(0, |(_, height)| *height)
            .max(source_height);
        let height = self.height(child, span)?;
        Ok((
            Expr {
                kind: ExprKind::FunctionCall {
                    name,
                    distinct: false,
                    args: CallArgs::Trim {
                        side,
                        character: character.map(|(character, _)| Box::new(character)),
                        source: Box::new(source),
                    },
                },
                span,
            },
            height,
        ))
    }

    /// `substring(...)` after its `(`; the SQL form `SUBSTRING(s FROM a [FOR b])` is refused
    /// with the alternative.
    fn substring_call(&mut self, spec: &FunctionSpec, name: Identifier) -> PResult<(Expr, usize)> {
        let first = self.expr_bp(0)?;
        if is_word(self.peek(), "FROM") || self.at_kw(Keyword::For) {
            let b = err(
                GqlErrorKind::Syntax,
                self.peek().span,
                "SUBSTRING(s FROM a FOR b) is SQL, not GQL",
            )
            .alternative(
                "use substring(s, start, length) with a 0-based start, as in \
                 substring('graph', 1, 3) = 'rap', or left(s, n) / right(s, n)",
            );
            return Err(Box::new(b));
        }
        self.rest_of_call(spec, name, first)
    }

    /// The arguments after the first one (already parsed) to the `)`, then the call.
    fn rest_of_call(
        &mut self,
        spec: &FunctionSpec,
        name: Identifier,
        (first, mut height): (Expr, usize),
    ) -> PResult<(Expr, usize)> {
        let mut args = vec![first];
        while self.eat(&TokenKind::Comma).is_some() {
            let (arg, arg_height) = self.expr_bp(0)?;
            height = height.max(arg_height);
            args.push(arg);
        }
        self.expect(&TokenKind::RParen, &["`,`", "`)`"])?;
        self.finish_call(spec, name, false, args, height)
    }

    /// The arguments of an aggregate after its `(`: `DISTINCT` allowed, `*` only for `count`
    /// (and not with `DISTINCT`). Where an aggregate may stand is the binder's check.
    fn aggregate_call(&mut self, spec: &FunctionSpec, name: Identifier) -> PResult<(Expr, usize)> {
        let distinct = self.eat_kw(Keyword::Distinct).is_some();
        if self.at(&TokenKind::Star) {
            return self.count_star(spec, name, distinct);
        }
        let (args, height) = self.expr_list(&TokenKind::RParen, &["`,`", "`)`"])?;
        self.finish_call(spec, name, distinct, args, height)
    }

    /// `count(*)` from the `*`.
    fn count_star(
        &mut self,
        spec: &FunctionSpec,
        name: Identifier,
        distinct: bool,
    ) -> PResult<(Expr, usize)> {
        let star = self.peek().span;
        if spec.function != Function::Count {
            return Err(self.syntax(
                star,
                format!("only count(*) takes `*`, not {}()", spec.name()),
            ));
        }
        if distinct {
            let b = err(
                GqlErrorKind::Syntax,
                star,
                "count(DISTINCT *) is not allowed: DISTINCT needs an expression",
            )
            .alternative(
                "count(*) counts the rows; count(DISTINCT x) counts the distinct values of x",
            );
            return Err(Box::new(b));
        }
        self.advance();
        self.expect(&TokenKind::RParen, &["`)`"])?;
        let span = name.span.to(self.last);
        Ok((
            Expr {
                kind: ExprKind::FunctionCall {
                    name,
                    distinct: false,
                    args: CallArgs::Star(star),
                },
                span,
            },
            1,
        ))
    }

    /// The table entry of the function named by the current token, or the error for an unknown,
    /// refused or not yet supported one.
    fn function_spec(&self) -> PResult<&'static FunctionSpec> {
        let token = self.peek();
        let name = token.name().unwrap_or("");
        let span = token.span;
        let spec = lookup_function(name);
        // A write clause before `(` (`CREATE (n)` where an expression stands): its own error.
        if let TokenKind::Keyword(
            Keyword::Insert
            | Keyword::Create
            | Keyword::Set
            | Keyword::Remove
            | Keyword::Delete
            | Keyword::Merge,
        ) = token.kind
        {
            if let Some(e) = self.construct_error() {
                return Err(e);
            }
            let b = err(
                GqlErrorKind::Syntax,
                span,
                format!(
                    "{} is a clause and cannot stand inside an expression",
                    name.to_ascii_uppercase()
                ),
            )
            .alternative(format!(
                "write {} as a clause of its own, after the clauses that find its rows",
                name.to_ascii_uppercase()
            ));
            return Err(Box::new(b));
        }
        if spec.is_none() && name.eq_ignore_ascii_case("id") {
            return Err(self.cypher_id(span));
        }
        if name.eq_ignore_ascii_case("shortestPath")
            || name.eq_ignore_ascii_case("allShortestPaths")
        {
            return Err(self.not_yet(
                span,
                &format!("{name}() inside an expression"),
                &format!(
                    "search in a MATCH clause and read the path variable, as in MATCH p = \
                     {name}((a)-[:knows*..30]->(b)) RETURN p, length(p)"
                ),
            ));
        }
        if spec.is_none()
            && let Some(unsupported) = lookup_unsupported_function(name)
        {
            return Err(unsupported_function(unsupported, name, span));
        }
        let Some(spec) = spec else {
            let mut b = err(
                GqlErrorKind::Syntax,
                span,
                format!("unknown function {name}()"),
            );
            if let Some(close) = suggest_function(name) {
                b = b.suggestion(format!("{close}()"));
            }
            return Err(Box::new(b));
        };
        Ok(spec)
    }

    /// Refuses `DISTINCT` and `*` in a scalar function call.
    fn check_call_modifiers(&self, spec: &FunctionSpec) -> PResult<()> {
        let token = self.peek();
        if token.keyword() == Some(Keyword::Distinct) {
            return Err(self.syntax(
                token.span,
                format!(
                    "DISTINCT is only allowed in aggregate functions, not in {}()",
                    spec.name()
                ),
            ));
        }
        if token.kind == TokenKind::Star {
            return Err(self.syntax(
                token.span,
                format!("only count(*) takes `*`, not {}()", spec.name()),
            ));
        }
        Ok(())
    }

    fn finish_call(
        &self,
        spec: &FunctionSpec,
        name: Identifier,
        distinct: bool,
        args: Vec<Expr>,
        height: usize,
    ) -> PResult<(Expr, usize)> {
        let span = name.span.to(self.last);
        if args.len() < spec.min_args || args.len() > spec.max_args {
            let wanted = match (spec.min_args, spec.max_args) {
                (min, usize::MAX) => format!("at least {min} argument{}", plural(min)),
                (min, max) if min == max => format!("{min} argument{}", plural(min)),
                (min, max) => format!("{min} to {max} arguments"),
            };
            return Err(self.syntax(
                span,
                format!("{}() takes {wanted}, got {}", spec.name(), args.len()),
            ));
        }
        let height = self.height(height, span)?;
        Ok((
            Expr {
                kind: ExprKind::FunctionCall {
                    name,
                    distinct,
                    args: CallArgs::Exprs(args),
                },
                span,
            },
            height,
        ))
    }

    /// Cypher `id(v)`, refused for `element_id(v)` (D15), naming the argument as written.
    fn cypher_id(&self, span: Span) -> Box<GqlErrorBuilder> {
        let mut argument = "v".to_string();
        // Read the argument text up to the matching `)` without parsing it.
        let mut depth = 0usize;
        let mut end = None;
        let open = self.nth(1).span;
        for i in 1.. {
            let token = self.nth(i);
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(token.span.start);
                        break;
                    }
                }
                TokenKind::Eof => break,
                _ => {}
            }
        }
        if let Some(end) = end {
            let text = self.src.get(open.end..end).unwrap_or("").trim();
            if !text.is_empty() {
                argument = text.to_string();
            }
        }
        let b = err(
            GqlErrorKind::Refused,
            span,
            "id() is not supported: in Cypher it returns an integer, Graphersal ids are strings",
        )
        .alternative(format!(
            "use element_id({argument}), the element's id as a string"
        ));
        Box::new(b)
    }
}

/// The type names of `CAST`, one or two words; `None`: a GQL type Graphersal has no values of.
const CAST_TYPES: &[(&str, Option<CastTarget>)] = &[
    ("INTEGER", Some(CastTarget::Integer)),
    ("INT", Some(CastTarget::Integer)),
    ("INT64", Some(CastTarget::Integer)),
    ("INTEGER64", Some(CastTarget::Integer)),
    ("BIGINT", Some(CastTarget::Integer)),
    ("SIGNED INTEGER", Some(CastTarget::Integer)),
    ("SIGNED INTEGER64", Some(CastTarget::Integer)),
    ("SIGNED BIGINT", Some(CastTarget::Integer)),
    ("FLOAT", Some(CastTarget::Float)),
    ("FLOAT64", Some(CastTarget::Float)),
    ("DOUBLE", Some(CastTarget::Float)),
    ("DOUBLE PRECISION", Some(CastTarget::Float)),
    ("REAL", Some(CastTarget::Float)),
    ("STRING", Some(CastTarget::String)),
    ("VARCHAR", Some(CastTarget::String)),
    ("CHAR VARYING", Some(CastTarget::String)),
    ("CHARACTER VARYING", Some(CastTarget::String)),
    ("BOOLEAN", Some(CastTarget::Boolean)),
    ("BOOL", Some(CastTarget::Boolean)),
    ("UNSIGNED INTEGER", None),
    ("ZONED DATETIME", None),
    ("LOCAL DATETIME", None),
    ("ZONED TIME", None),
    ("LOCAL TIME", None),
];

/// GQL type names (first word) that `CAST` does not support yet: "not yet", not "unknown".
const UNSUPPORTED_CAST_TYPES: &[&str] = &[
    "INT8",
    "INT16",
    "INT32",
    "INT128",
    "INT256",
    "SMALLINT",
    "UINT",
    "UINT8",
    "UINT16",
    "UINT32",
    "UINT64",
    "UINT128",
    "UINT256",
    "USMALLINT",
    "UBIGINT",
    "UNSIGNED",
    "SIGNED",
    "INTEGER8",
    "INTEGER16",
    "INTEGER32",
    "INTEGER128",
    "INTEGER256",
    "DECIMAL",
    "DEC",
    "FLOAT16",
    "FLOAT32",
    "FLOAT128",
    "FLOAT256",
    "CHAR",
    "CHARACTER",
    "BYTES",
    "BINARY",
    "VARBINARY",
    "DATE",
    "TIME",
    "DATETIME",
    "TIMESTAMP",
    "LOCAL",
    "ZONED",
    "DURATION",
    "LIST",
    "ARRAY",
    "RECORD",
    "PATH",
    "NODE",
    "VERTEX",
    "EDGE",
    "RELATIONSHIP",
    "ANY",
    "NOTHING",
    "NULL",
    "MAP",
];

/// The not yet supported (or refused) function `name` as its targeted error.
fn unsupported_function(
    unsupported: &UnsupportedFunction,
    name: &str,
    span: Span,
) -> Box<GqlErrorBuilder> {
    let (kind, message) = if unsupported.refused {
        (
            GqlErrorKind::Refused,
            format!(
                "{name}() is not supported: {} breaks LET / WITH substitution and plan determinism",
                unsupported.what
            ),
        )
    } else {
        (
            GqlErrorKind::NotYet,
            format!(
                "{name}() ({}) is not yet supported in this version",
                unsupported.what
            ),
        )
    };
    Box::new(err(kind, span, message).alternative(unsupported.alternative))
}

/// The "not yet" error of a whole-query subquery body that ends without `RETURN`, at its first
/// clause other than `MATCH` (`span`, its keywords `word`).
fn body_without_return(span: Span, word: &str, kind: SubqueryKind) -> Box<GqlErrorBuilder> {
    let b = err(
        GqlErrorKind::NotYet,
        span,
        format!(
            "{word} in the body of {} {{ }} without RETURN is not yet supported in this version",
            kind_name(kind)
        ),
    )
    .alternative(
        "end the body with RETURN (a body of other clauses than MATCH is a whole query), or \
         write only MATCH clauses, as in MATCH (p:person) WHERE EXISTS { MATCH \
         (p)-[:created]->(s) WHERE s.lang = 'java' } RETURN p.name",
    );
    Box::new(b)
}

/// An error of the form of a `SET` / `REMOVE` item (stage 3c): the SET advice, unless the
/// error chose its own.
fn set_topic(mut error: Box<GqlErrorBuilder>) -> Box<GqlErrorBuilder> {
    error.or_topic(GqlHelpTopic::Set);
    error
}

/// [`GqlHelpTopic::Merge`] for an error inside a `MERGE` clause (stage 3e), unless set
/// already.
fn merge_topic(mut error: Box<GqlErrorBuilder>) -> Box<GqlErrorBuilder> {
    error.or_topic(GqlHelpTopic::Merge);
    error
}

/// [`GqlHelpTopic::Delete`] for an error inside a `DELETE` clause, unless set already.
fn delete_topic(mut error: Box<GqlErrorBuilder>) -> Box<GqlErrorBuilder> {
    error.or_topic(GqlHelpTopic::Delete);
    error
}

/// An error of an insert pattern (designs W6 / W7): `fix` built from the failing pattern, then
/// a runnable `INSERT` of a correct one; the advice is the INSERT topic's (the MERGE topic's
/// for a `MERGE` pattern, stage 3e).
fn insert_error(span: Span, message: String, word: &str, fix: String) -> Box<GqlErrorBuilder> {
    let topic = if word == "MERGE" {
        GqlHelpTopic::Merge
    } else {
        GqlHelpTopic::Insert
    };
    let b = err(GqlErrorKind::Syntax, span, message)
        .alternative(format!(
            "{fix}; for example g.gql(\"{word} (a:person {{name: 'ann'}})-[:knows]->(b:person:admin)\")"
        ))
        .topic(topic);
    Box::new(b)
}

/// What a write pattern of `word` does with an element, for messages: `INSERT` creates it,
/// `MERGE` finds or creates it (stage 3e).
fn creates(word: &str) -> &'static str {
    if word == "MERGE" {
        "finds or creates"
    } else {
        "creates"
    }
}

/// The variable of a pattern element as GQL text (`default` when it has none).
fn variable_text(variable: Option<&Identifier>, default: &str) -> String {
    variable.map_or_else(|| default.to_string(), |v| gql_key(&v.name))
}

/// The label names in `labels`, in written order, each once (walked without recursion; a
/// negation's name counts too: it is the label most likely meant).
fn written_label_names(labels: &LabelExpr) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut pending = vec![labels];
    while let Some(label) = pending.pop() {
        match &label.kind {
            LabelExprKind::Label(name) => {
                let name = gql_key(&name.name);
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            LabelExprKind::And(left, right) | LabelExprKind::Or(left, right) => {
                pending.push(right);
                pending.push(left);
            }
            LabelExprKind::Not(inner) => pending.push(inner),
            LabelExprKind::Wildcard => {}
        }
    }
    names
}

/// The edge `edge` as a valid insert edge: its variable, `label` (else its first written label
/// name, else `T`) and `extra` inside the brackets, its direction (rightwards when it has
/// none).
fn insert_edge_text(edge: &EdgePattern, label: Option<&str>, extra: &str) -> String {
    let first = edge
        .labels
        .as_ref()
        .and_then(|labels| written_label_names(labels).into_iter().next());
    let label = label.map_or_else(|| first.unwrap_or_else(|| "T".to_string()), str::to_string);
    let variable = variable_text(edge.variable.as_ref(), "");
    let inner = format!("{variable}:{label}{extra}");
    match edge.direction {
        EdgeDirection::Left => format!("<-[{inner}]-"),
        EdgeDirection::Right | EdgeDirection::Any => format!("-[{inner}]->"),
    }
}

/// The names of a conjunction of label names (`A & B`, `A:B`) in written order, each once
/// (walked without recursion), or the span and description of the first other operator.
fn conjunction_names(labels: &LabelExpr) -> Result<Vec<Identifier>, (Span, &'static str)> {
    let mut names: Vec<Identifier> = Vec::new();
    let mut pending = vec![labels];
    while let Some(label) = pending.pop() {
        let operator = match &label.kind {
            LabelExprKind::Label(name) => {
                if !names.iter().any(|n| n.name == name.name) {
                    names.push(name.clone());
                }
                continue;
            }
            LabelExprKind::And(left, right) => {
                pending.push(right);
                pending.push(left);
                continue;
            }
            LabelExprKind::Or(..) => "`|` (a label alternative)",
            LabelExprKind::Not(_) => "`!` (a label negation)",
            LabelExprKind::Wildcard => "`%` (any label)",
        };
        return Err((label.span, operator));
    }
    Ok(names)
}

/// A node pattern of an `INSERT` (design W7): no `WHERE`; labels a conjunction of names.
fn check_insert_node(node: &NodePattern, word: &str) -> PResult<()> {
    let variable = variable_text(node.variable.as_ref(), "n");
    if let Some(condition) = &node.where_clause {
        return Err(insert_error(
            condition.span,
            format!(
                "a WHERE inside a node pattern cannot stand in {word}: it {} the node",
                creates(word)
            ),
            word,
            format!(
                "give the new node its properties in its map instead, as in ({variable}:Label \
                 {{k: 1}}), and test conditions in a WHERE or FILTER before the {word}"
            ),
        ));
    }
    let Some(labels) = &node.labels else {
        return Ok(());
    };
    // A conjunction is a left-deep tree of `And`; walked without recursion.
    let mut pending = vec![labels];
    while let Some(label) = pending.pop() {
        let operator = match &label.kind {
            LabelExprKind::Label(_) => continue,
            LabelExprKind::And(left, right) => {
                pending.push(right);
                pending.push(left);
                continue;
            }
            LabelExprKind::Or(..) => "`|` (a label alternative)",
            LabelExprKind::Not(_) => "`!` (a label negation)",
            LabelExprKind::Wildcard => "`%` (any label)",
        };
        let names = written_label_names(labels);
        let names = if names.is_empty() {
            "Label".to_string()
        } else {
            names.join("&")
        };
        return Err(insert_error(
            label.span,
            format!(
                "{operator} cannot stand in {word}: a new node gets the labels written, joined \
                 by `&` or `:`"
            ),
            word,
            format!("write the labels the new node gets, as in ({variable}:{names})"),
        ));
    }
    Ok(())
}

/// An edge pattern of an `INSERT` (design W6): directed, exactly one label name, no quantifier,
/// no `WHERE`. A `MERGE` edge may be undirected (stage 3e, W33).
fn check_insert_edge(edge: &EdgePattern, word: &str) -> PResult<()> {
    if edge.direction == EdgeDirection::Any && word != "MERGE" {
        let right = insert_edge_text(edge, None, "");
        let left = insert_edge_text(
            &EdgePattern {
                direction: EdgeDirection::Left,
                ..edge.clone()
            },
            None,
            "",
        );
        return Err(insert_error(
            edge.span,
            format!("{word} needs a direction; write -[e:T]-> or <-[e:T]-"),
            word,
            format!(
                "give the new edge its direction, from the node before it ({right}) or to it \
                 ({left})"
            ),
        ));
    }
    if let Some(quantifier) = &edge.quantifier {
        let one = insert_edge_text(edge, None, "");
        return Err(insert_error(
            quantifier.span,
            format!(
                "a quantifier cannot stand in {word}: each edge pattern {} one edge",
                creates(word)
            ),
            word,
            format!("write one edge pattern for each edge to create, as in (a){one}(m){one}(b)"),
        ));
    }
    match &edge.labels {
        None => {
            return Err(insert_error(
                edge.span,
                format!("an edge in {word} needs exactly one label, its type: write -[:T]->"),
                word,
                format!(
                    "give the new edge its type, as in {}",
                    insert_edge_text(edge, Some("T"), "")
                ),
            ));
        }
        Some(LabelExpr {
            kind: LabelExprKind::Label(_),
            ..
        }) => {}
        Some(labels) => {
            return Err(insert_error(
                labels.span,
                format!(
                    "an edge in {word} has exactly one label: a label expression cannot stand \
                     here"
                ),
                word,
                format!(
                    "give the new edge one label, as in {}",
                    insert_edge_text(edge, None, "")
                ),
            ));
        }
    }
    if let Some(condition) = &edge.where_clause {
        return Err(insert_error(
            condition.span,
            format!(
                "a WHERE inside an edge pattern cannot stand in {word}: it {} the edge",
                creates(word)
            ),
            word,
            format!(
                "give the new edge its properties in its map instead, as in {}, and test \
                 conditions in a WHERE or FILTER before the {word}",
                insert_edge_text(edge, None, " {k: 1}")
            ),
        ));
    }
    Ok(())
}

/// Whether `keyword` starts a pipeline clause other than `MATCH`, `RETURN` and `CALL`.
fn stage_keyword(keyword: Option<Keyword>) -> bool {
    matches!(
        keyword,
        Some(
            Keyword::Optional
                | Keyword::With
                | Keyword::Let
                | Keyword::Filter
                | Keyword::For
                | Keyword::Unwind
        )
    )
}

/// The word of a subquery kind, for messages.
fn kind_name(kind: SubqueryKind) -> &'static str {
    match kind {
        SubqueryKind::Exists => "EXISTS",
        SubqueryKind::Count => "COUNT",
        SubqueryKind::Collect => "COLLECT",
    }
}

/// The subquery kind a word before `{` names: `COUNT` or `COLLECT` (contextual words, any
/// case).
fn counted_kind(token: &Token<'_>) -> Option<SubqueryKind> {
    if is_word(token, "COUNT") {
        Some(SubqueryKind::Count)
    } else if is_word(token, "COLLECT") {
        Some(SubqueryKind::Collect)
    } else {
        None
    }
}

/// Moves a Cypher importing `WITH` at the start of `query` (an operand of a `CALL { }` body
/// without a scope clause) into [`LinearQuery::importing`]: a `WITH` of plain variables without
/// aliases, or of `*` alone, with no `DISTINCT`, `ORDER BY`, `OFFSET`, `LIMIT` or `WHERE`. Any
/// other first `WITH` stays a clause of the body.
fn importing_with(query: &mut LinearQuery) {
    let Some(Stage::With(with)) = query.stages.first() else {
        return;
    };
    let plain = !with.distinct
        && with.order_by.is_none()
        && with.offset.is_none()
        && with.limit.is_none()
        && with.where_clause.is_none();
    let variables: Option<Vec<Identifier>> = with
        .items
        .iter()
        .map(|item| match (&item.expr.kind, &item.alias) {
            (ExprKind::Variable(name), None) => Some(name.clone()),
            _ => None,
        })
        .collect();
    let importing = match (plain, with.star, variables) {
        (true, Some(star), Some(variables)) if variables.is_empty() => ImportingWith {
            star: Some(star),
            variables,
            span: with.span,
        },
        (true, None, Some(variables)) if !variables.is_empty() => ImportingWith {
            star: None,
            variables,
            span: with.span,
        },
        _ => return,
    };
    query.stages.remove(0);
    query.importing = Some(importing);
}

/// Whether `token` is the contextual word `word` (an identifier, any case).
fn is_word(token: &Token<'_>, word: &str) -> bool {
    token.kind == TokenKind::Ident && token.text.eq_ignore_ascii_case(word)
}

/// The `TRIM` side `token` spells, if any.
fn trim_side(token: &Token<'_>) -> Option<TrimSide> {
    [
        ("LEADING", TrimSide::Leading),
        ("TRAILING", TrimSide::Trailing),
        ("BOTH", TrimSide::Both),
    ]
    .into_iter()
    .find(|(word, _)| is_word(token, word))
    .map(|(_, side)| side)
}

/// The end `token` spells after `IS [NOT]`, if any.
fn endpoint_word(token: &Token<'_>) -> Option<Endpoint> {
    if is_word(token, "SOURCE") {
        Some(Endpoint::Source)
    } else if is_word(token, "DESTINATION") {
        Some(Endpoint::Destination)
    } else {
        None
    }
}

/// Whether `token` can start an operand (so a contextual word before it is not a variable):
/// not `)`, `,`, `.`, `:`, `[`, the end, or an infix operator.
fn starts_operand(token: &Token<'_>) -> bool {
    match &token.kind {
        TokenKind::RParen
        | TokenKind::Comma
        | TokenKind::Dot
        | TokenKind::Colon
        | TokenKind::LBracket
        | TokenKind::Eof
        | TokenKind::Eq
        | TokenKind::RegexMatch
        | TokenKind::Ne
        | TokenKind::Lt
        | TokenKind::Le
        | TokenKind::Gt
        | TokenKind::Ge
        | TokenKind::Plus
        | TokenKind::Concat
        | TokenKind::Star
        | TokenKind::Slash
        | TokenKind::Percent
        | TokenKind::Caret => false,
        TokenKind::Keyword(keyword) => !matches!(
            keyword,
            Keyword::And
                | Keyword::Or
                | Keyword::Xor
                | Keyword::Is
                | Keyword::In
                | Keyword::Contains
                | Keyword::Starts
                | Keyword::Ends
                | Keyword::As
        ),
        _ => true,
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn out_of_range(text: &str) -> String {
    format!(
        "integer literal {text} is out of range (the largest integer is {})",
        i64::MAX
    )
}

/// How a token is named in "unexpected ...".
fn describe(token: &Token<'_>) -> String {
    if token.kind == TokenKind::Eof {
        return token.kind.describe().into();
    }
    let mut text: String = token.text.chars().take(30).collect();
    if token.text.chars().count() > 30 {
        text.push_str("...");
    }
    match token.kind {
        TokenKind::Keyword(_) => format!("keyword {text}"),
        _ => format!("`{text}`"),
    }
}

/// The edit distance of two strings (Levenshtein, over characters).
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row.first().copied().unwrap_or(0);
        if let Some(first) = row.first_mut() {
            *first = i + 1;
        }
        for (j, cb) in b.iter().enumerate() {
            let above = row.get(j + 1).copied().unwrap_or(usize::MAX);
            let left = row.get(j).copied().unwrap_or(usize::MAX);
            let cost = usize::from(ca != *cb);
            let value = (diagonal.saturating_add(cost))
                .min(above.saturating_add(1))
                .min(left.saturating_add(1));
            diagonal = above;
            if let Some(cell) = row.get_mut(j + 1) {
                *cell = value;
            }
        }
    }
    row.last().copied().unwrap_or(0)
}

/// Whether `word` is close enough to `candidate` (case-insensitive) to suggest it (also the
/// binder's variable and parameter suggestions).
pub(crate) fn close_to(word: &str, candidate: &str) -> Option<usize> {
    let distance = edit_distance(&word.to_ascii_lowercase(), &candidate.to_ascii_lowercase());
    let allowed = if candidate.chars().count() <= 4 { 1 } else { 2 };
    (distance > 0 && distance <= allowed).then_some(distance)
}

/// The expected keyword closest to `word`, as written in `expected` (`ORDER BY` for `ODER`).
fn suggest_keyword(word: &str, expected: &[&str]) -> Option<String> {
    expected
        .iter()
        .filter_map(|e| {
            let first = e.split(' ').next().unwrap_or("");
            Keyword::from_word(first)?;
            close_to(word, first).map(|d| (d, *e))
        })
        .min_by_key(|(d, _)| *d)
        .map(|(_, e)| e.to_string())
}

/// The function name closest to `word` (every accepted spelling); a word of at least five
/// characters that begins a name suggests that name first (Cypher 9's `toInt` -> `toInteger`).
fn suggest_function(word: &str) -> Option<&'static str> {
    let names = || {
        FUNCTIONS
            .iter()
            .flat_map(|spec| spec.names.iter().copied())
            .chain(["element_id"])
    };
    let lower = word.to_ascii_lowercase();
    if word.chars().count() >= 5
        && let Some(name) = names().find(|name| name.to_ascii_lowercase().starts_with(&lower))
    {
        return Some(name);
    }
    names()
        .filter_map(|name| close_to(word, name).map(|d| (d, name)))
        .min_by_key(|(d, _)| *d)
        .map(|(_, name)| name)
}

#[cfg(test)]
mod tests;

/// Whether `pattern` carries a path search (on its one quantified edge, issue #41).
fn path_search_of_pattern(pattern: &PathPattern) -> bool {
    pattern
        .steps
        .iter()
        .any(|step| step.edge.quantifier.is_some_and(|q| q.search.is_some()))
}
