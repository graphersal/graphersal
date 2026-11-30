//! The abstract syntax tree of a GQL query.
//!
//! Every node carries the [`Span`] of the text it was parsed from, and [`Query`] keeps the
//! source text, so every later stage (binder, planner, lowering, errors) can point at the
//! offending text and derive column names from it ([`Query::text`]).
//!
//! Stage 1a covers `MATCH` (comma-separated path patterns, optional `WHERE`), `RETURN`
//! (`DISTINCT`, items with `AS`, `*`), `ORDER BY`, `OFFSET` / `SKIP`, `LIMIT`. Stage 1b adds the
//! linear pipeline of clauses before `RETURN` ([`LinearQuery::stages`]: `[OPTIONAL] MATCH`, `WITH`,
//! `LET`, `FILTER`), quantified edges ([`EdgePattern::quantifier`]), path variables
//! ([`PathPattern::variable`]) and aggregate calls (an [`ExprKind::FunctionCall`] of an aggregate
//! function, `DISTINCT` and `count(*)` included). A query written in the 1a subset has exactly
//! the 1a tree: every `MATCH` a non-optional [`Stage::Match`], no path variable, no quantifier.
//! Stage 2a adds `FOR` / Cypher `UNWIND` ([`Stage::For`]) and queries that start with `FOR`,
//! `LET`, `WITH`, `FILTER` or `RETURN` (no `MATCH`: [`LinearQuery::stages`] may be empty or start
//! with another stage).
//! Stage 2b adds the `EXISTS` predicate and Cypher pattern predicates ([`ExprKind::Subquery`]:
//! `EXISTS { MATCH .. }`, `EXISTS { pattern }`, `EXISTS ( .. )`, `(a)-[:T]->(b)` where an
//! expression stands); the body holds `MATCH` clauses only.
//! Stage 2c adds the openCypher list and map expressions: map projections
//! ([`ExprKind::MapProjection`], `v {.name, .*, x, k: expr}`), list comprehensions
//! ([`ExprKind::ListComprehension`], `[x IN list WHERE cond | expr]`) and pattern comprehensions
//! ([`ExprKind::PatternComprehension`], `[(a)-[:T]->(b) WHERE cond | expr]`).
//! Stage 2d adds composite queries and inline subqueries: a [`Query`] is a [`CompositeQuery`],
//! blocks of [`LinearQuery`] operands joined by `UNION [ALL | DISTINCT]` ([`QueryBlock`]),
//! chained by `NEXT` ([`NextBlock`]), and a pipeline stage may be `[OPTIONAL] CALL (vars | *)
//! { query }` ([`Stage::Call`], [`CallClause`]; Cypher's importing `CALL { WITH a .. }` as
//! [`LinearQuery::importing`]). A linear query has exactly the tree of the stages before:
//! [`Query`] dereferences to its first linear query, which is the whole query then.
//! Stage 2e adds parenthesized path patterns (quantified path patterns, `(a) ((x)-[e]->(y)
//! WHERE c){1,3} (b)`): [`PathPattern::groups`], each a [`ParenthesizedPath`] with its
//! juxtaposed node and the plain steps after it ([`GroupStep`]). A path without one has exactly
//! the tree of the stages before (`groups` empty).
//! Stage 3a adds the first write clause: `INSERT` and its Cypher alias `CREATE`
//! ([`Stage::Insert`], [`InsertClause`]), and linear queries without a result statement: one
//! ending in a write clause or in `FINISH` ([`LinearQuery::end`]). A query without writes has
//! exactly the tree of the stages before. Stage 3c adds `SET` ([`Stage::Set`], [`SetClause`])
//! and `REMOVE` ([`Stage::Remove`], [`RemoveClause`]). Stage 3d adds `[DETACH | NODETACH]
//! DELETE` ([`Stage::Delete`], [`DeleteClause`]). Stage 3e adds `MERGE` ([`Stage::Merge`],
//! [`MergeClause`]). Stage 3h adds calls of saved queries, `CALL folder.name(args) [YIELD ..]`
//! ([`Stage::Procedure`], [`ProcedureCall`]), which the resolution turns into a [`Stage::Call`]
//! with its [`CallClause::procedure`] set.

use super::lexer::Span;

/// A query: a [`CompositeQuery`] and the text it was parsed from. It dereferences to its first
/// [`LinearQuery`], which is the whole query when [`Query::is_linear`] holds (every query of the
/// stages before 2d).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Query {
    /// The query text as given (spans index into it).
    pub(crate) source: String,
    /// The statements: one linear query, or `UNION` / `NEXT` compositions of several.
    pub(crate) body: Box<CompositeQuery>,
}

impl Query {
    /// The source text of `span` (empty when the span does not fit the source, never a panic).
    pub(crate) fn text(&self, span: Span) -> &str {
        self.source.get(span.start..span.end).unwrap_or("")
    }

    /// Whether the query is one linear query (no `UNION`, no `NEXT`).
    pub(crate) fn is_linear(&self) -> bool {
        self.body.is_linear()
    }
}

impl std::ops::Deref for Query {
    type Target = LinearQuery;

    /// The first linear query (the whole query when it is linear).
    fn deref(&self) -> &LinearQuery {
        &self.body.first.first
    }
}

/// `block (NEXT block)*` (stage 2d): the top level of a query and the body of a `CALL`. `NEXT`
/// binds looser than `UNION`, so each block is a whole `UNION` chain.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompositeQuery {
    /// The first block.
    pub(crate) first: QueryBlock,
    /// The `NEXT` blocks in text order, each reading the result of the one before.
    pub(crate) next: Vec<NextBlock>,
    /// From the first clause to the end of the last block (a trailing `;` excluded).
    pub(crate) span: Span,
}

impl CompositeQuery {
    /// Whether it is one linear query (no `UNION`, no `NEXT`).
    #[cfg_attr(not(test), allow(dead_code, reason = "used by the tests"))]
    pub(crate) fn is_linear(&self) -> bool {
        self.next.is_empty() && self.first.unions.is_empty()
    }
}

/// `linear (UNION [ALL | DISTINCT] linear)*` (stage 2d).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QueryBlock {
    /// The first operand.
    pub(crate) first: LinearQuery,
    /// The further operands in text order, each with the `UNION` before it.
    pub(crate) unions: Vec<UnionOperand>,
    /// From the first operand to the end of the last.
    pub(crate) span: Span,
}

/// One `UNION [ALL | DISTINCT] linear` of a [`QueryBlock`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UnionOperand {
    /// Whether duplicates are kept (`UNION ALL`) or removed (`UNION`, `UNION DISTINCT`).
    pub(crate) kind: UnionKind,
    /// The keywords: `UNION`, `UNION ALL` or `UNION DISTINCT`.
    pub(crate) keyword: Span,
    /// The operand after them.
    pub(crate) query: LinearQuery,
}

/// The set semantics of a `UNION`. Closed by definition: GQL's `UNION` has exactly these two
/// forms (a bare `UNION` is `UNION DISTINCT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnionKind {
    /// `UNION` or `UNION DISTINCT`: duplicate records removed.
    Distinct,
    /// `UNION ALL`: every record kept.
    All,
}

/// `NEXT block` (stage 2d): the block reads the records the block before returned.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NextBlock {
    /// The `NEXT` keyword.
    pub(crate) keyword: Span,
    /// The block after it.
    pub(crate) block: QueryBlock,
}

/// A linear query: a pipeline of clauses, then the result statement.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LinearQuery {
    /// Every `[OPTIONAL] MATCH` clause of this linear query in text order ([`Stage::Match`]
    /// indexes into it; a `CALL` body holds its own).
    pub(crate) matches: Vec<MatchClause>,
    /// The clauses before `RETURN` in text order (empty for a query that is only a result
    /// statement). A 1a / 1b query starts with a [`Stage::Match`]; a 2a query may start with
    /// [`Stage::For`], [`Stage::Let`], [`Stage::With`] or [`Stage::Filter`]. A 1a query
    /// holds one `Stage::Match(i)` per entry of `matches`, in order.
    pub(crate) stages: Vec<Stage>,
    /// `RETURN`. A linear query without a result statement (stage 3a: it ends in a write
    /// clause or in `FINISH`, [`LinearQuery::end`]) holds an empty one: no items, no `*`, no
    /// `GROUP BY`, spanning the word `FINISH` or nothing; `order_by`, `offset` and `limit` are
    /// then `None`.
    pub(crate) ret: ReturnClause,
    /// `ORDER BY ...`.
    pub(crate) order_by: Option<OrderBy>,
    /// `OFFSET n` or its Cypher alias `SKIP n`.
    pub(crate) offset: Option<CountClause>,
    /// `LIMIT n`.
    pub(crate) limit: Option<CountClause>,
    /// Cypher's importing `WITH` (stage 2d): set only on an operand of the first block of a
    /// `CALL` body written without a variable scope clause ([`CallScope::Implicit`]) whose first
    /// clause is `WITH` of plain variables or `*` alone (no alias, expression, `DISTINCT`,
    /// `ORDER BY`, `OFFSET`, `LIMIT` or `WHERE`). That `WITH` is not in [`Self::stages`]: it
    /// names the outer variables the operand imports.
    pub(crate) importing: Option<ImportingWith>,
    /// The whole linear query.
    pub(crate) span: Span,
}

impl LinearQuery {
    /// How the linear query ends: `RETURN`, `FINISH`, or its last clause, which writes (W2).
    /// Read from [`LinearQuery::ret`], which every `RETURN` fills with an item or a `*`.
    pub(crate) fn end(&self) -> QueryEnd {
        let ret = &self.ret;
        if ret.star.is_some() || !ret.items.is_empty() {
            QueryEnd::Return
        } else if ret.span.start < ret.span.end {
            QueryEnd::Finish(ret.span)
        } else {
            QueryEnd::Write
        }
    }
}

/// How a [`LinearQuery`] ends. Closed by definition: GQL's result statement is `RETURN` or
/// `FINISH`, and a query whose last clause writes may leave it out (design W2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryEnd {
    /// `RETURN ...` ([`LinearQuery::ret`]).
    Return,
    /// `FINISH` (ISO GQL): no result; the span of the word.
    Finish(Span),
    /// No result statement after a last clause that writes: zero result rows (design W2).
    Write,
}

/// Cypher's importing `WITH a, b` / `WITH *` at the start of a `CALL { }` body (an alias of the
/// GQL variable scope clause `CALL (a, b) { }` / `CALL (*) { }`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ImportingWith {
    /// `WITH *`: every variable in scope.
    pub(crate) star: Option<Span>,
    /// The imported variables in written order (empty with `*`).
    pub(crate) variables: Vec<Identifier>,
    /// From `WITH` to its last item.
    pub(crate) span: Span,
}

/// A name as written: an identifier, a back-quoted identifier (unescaped) or a keyword used as a
/// name.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Identifier {
    /// The name.
    pub(crate) name: String,
    /// Where it stands (back-quotes included).
    pub(crate) span: Span,
}

/// One clause of the pipeline before `RETURN`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Stage {
    /// `[OPTIONAL] MATCH`: the index of the clause in [`LinearQuery::matches`].
    Match(usize),
    /// `WITH ...` (Cypher's form of the GQL linear pipeline).
    With(Box<WithClause>),
    /// `LET v = expr, ...`.
    Let(LetClause),
    /// `FILTER [WHERE] expr`.
    Filter(FilterClause),
    /// `FOR x IN expr [WITH ORDINALITY i | WITH OFFSET i]`, Cypher `UNWIND expr AS x`.
    For(ForClause),
    /// `[OPTIONAL] CALL (vars | *) { query }` and Cypher `CALL { .. }` (stage 2d).
    Call(Box<CallClause>),
    /// `INSERT pattern, ...` and its Cypher alias `CREATE pattern, ...` (stage 3a).
    Insert(InsertClause),
    /// `SET item, ...` (stage 3c).
    Set(SetClause),
    /// `REMOVE item, ...` (stage 3c).
    Remove(RemoveClause),
    /// `[DETACH | NODETACH] DELETE expr, ...` (stage 3d).
    Delete(DeleteClause),
    /// `MERGE [p =] pattern [ON CREATE SET ..] [ON MATCH SET ..]` (stage 3e, a Cypher
    /// compatibility form).
    Merge(Box<MergeClause>),
    /// `[OPTIONAL] CALL folder.name(args) [YIELD ..]` (stage 3h): a call of a saved query. The
    /// resolution (`procedure.rs`) replaces each one it reaches by a [`Stage::Call`] whose
    /// [`CallClause::procedure`] names the resolved saved query; one it cannot reach (inside a
    /// subquery expression) is refused by the binder.
    Procedure(Box<ProcedureCall>),
}

/// `[OPTIONAL] CALL folder.name(args) [YIELD item, .. [WHERE cond] | YIELD *]` (stage 3h,
/// design D1-D11 of 3h.P0): a call of the saved query `name` of the catalog folder
/// `folder` (the segments before the name joined by `/`; none: the root folder), its
/// arguments positional in the order the query first reads its parameters. `YIELD .. WHERE`
/// is parsed as the call followed by a [`Stage::Filter`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProcedureCall {
    /// `OPTIONAL CALL`: the `OPTIONAL` keyword.
    pub(crate) optional: Option<Span>,
    /// The `CALL` keyword.
    pub(crate) keyword: Span,
    /// The segments of the qualified name in order (at least one; the last is the saved
    /// query's name).
    pub(crate) name: Vec<Identifier>,
    /// The arguments in written order; `None` when written without parentheses (implicit
    /// arguments: the caller's parameters of the same names, design D5).
    pub(crate) args: Option<Vec<Expr>>,
    /// The `YIELD` part, when written.
    pub(crate) yields: Option<YieldClause>,
    /// The call is the whole query (a standalone call: no other clause, no `RETURN`); its
    /// result is every yielded column (every column of the saved query without `YIELD` or
    /// with `YIELD *`). The parser gives its linear query `RETURN *` spanning the call, which
    /// the resolution replaces by the yielded columns (or by `FINISH` for a saved query
    /// without columns).
    pub(crate) standalone: bool,
    /// The call, without `YIELD`, is the last clause of a query (or of a `CALL { }` body) that
    /// has no result statement: like a last clause that writes (design W2), a call of a VOID
    /// saved query (one without `RETURN`) may end it, with zero rows, as in Neo4j. The parser
    /// gives its linear query `RETURN *` spanning the call, which the resolution replaces by
    /// an empty result (`FINISH`); a saved query that returns columns is the error of an
    /// in-query call without `YIELD`.
    pub(crate) ends_query: bool,
    /// From `OPTIONAL` (or `CALL`) to the end of the call (`YIELD` items included, its
    /// `WHERE` not).
    pub(crate) span: Span,
}

impl ProcedureCall {
    /// The span of the qualified name.
    pub(crate) fn name_span(&self) -> Span {
        match (self.name.first(), self.name.last()) {
            (Some(first), Some(last)) => first.span.to(last.span),
            _ => self.keyword,
        }
    }

    /// The qualified name as written with dots (`test.my.proc`).
    pub(crate) fn dotted(&self) -> String {
        self.name
            .iter()
            .map(|segment| segment.name.as_str())
            .collect::<Vec<_>>()
            .join(".")
    }
}

/// The `YIELD` part of a [`ProcedureCall`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct YieldClause {
    /// `YIELD *` (every column, standalone calls only): the span of `*`.
    pub(crate) star: Option<Span>,
    /// The items in written order (empty with `*`).
    pub(crate) items: Vec<YieldItem>,
    /// From `YIELD` to the last item.
    pub(crate) span: Span,
}

/// One `YIELD` item: a column of the saved query's result, optionally renamed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct YieldItem {
    /// The column of the saved query's `RETURN`.
    pub(crate) column: Identifier,
    /// `AS alias`: the name it gets in the caller.
    pub(crate) alias: Option<Identifier>,
}

impl YieldItem {
    /// The name the column gets in the caller (the alias, else the column name).
    pub(crate) fn name(&self) -> &Identifier {
        self.alias.as_ref().unwrap_or(&self.column)
    }
}

/// What the resolution of a [`ProcedureCall`] left on the [`CallClause`] standing for it
/// (stage 3h).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProcedureRef {
    /// The index of the resolved call in the list the resolution returns
    /// (`procedure::ResolvedCall`).
    pub(crate) index: usize,
    /// The called query writes (its plan holds a write, a call of a writing one included).
    pub(crate) writes: bool,
    /// The qualified name as written (`test.my.proc`), for messages.
    pub(crate) dotted: String,
    /// The span of the qualified name.
    pub(crate) name: Span,
    /// The caller's `$parameters` the call reads (in its arguments, or by name for implicit
    /// arguments), each with the text that reads it: the binder records them like every other
    /// `$name` of the query.
    pub(crate) parameters: Vec<(String, Span)>,
}

/// `MERGE [p =] pattern { ON CREATE SET item, .. | ON MATCH SET item, .. }*` (stage 3e, design
/// W30-W37, a Cypher compatibility form without an ISO counterpart): once per incoming row, the
/// pattern is matched as a whole; every match is a row and gets the `ON MATCH` items, or, when
/// nothing matches, the whole pattern is created (nodes bound before are reused) and gets the
/// `ON CREATE` items.
///
/// The parser guarantees the merge form of the pattern (design W30, P0 C2): exactly one path
/// pattern, its path variable allowed (P0 E3, [`PathPattern::variable`]), no parenthesized path
/// pattern; nodes without `WHERE`, their labels a conjunction of names only; edges with exactly
/// one label name, no quantifier and no `WHERE`, in any direction (an undirected edge matches
/// either direction and is created from left to right, W33). Properties are inline maps of any
/// expressions.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MergeClause {
    /// The pattern (with its path variable, when written).
    pub(crate) pattern: PathPattern,
    /// The `ON CREATE SET` / `ON MATCH SET` parts in written order (any number of each, W35).
    pub(crate) actions: Vec<MergeAction>,
    /// The `MERGE` keyword as written.
    pub(crate) keyword: Span,
    /// From the keyword to the end of the last part.
    pub(crate) span: Span,
}

/// One `ON CREATE SET item, ..` or `ON MATCH SET item, ..` of a [`MergeClause`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MergeAction {
    /// `ON CREATE` (`false`: `ON MATCH`).
    pub(crate) on_create: bool,
    /// The comma-separated items in written order (at least one), as a `SET` writes them.
    pub(crate) items: Vec<SetItem>,
    /// From `ON` to `SET`.
    pub(crate) keyword: Span,
    /// From `ON` to the end of the last item.
    pub(crate) span: Span,
}

/// `[DETACH | NODETACH] DELETE expr, expr, ...` (stage 3d, design W27-W29): once per incoming
/// row, every element the targets hold is removed (an edge, a node, the elements of a path or
/// of a list; `NULL` is ignored). Without `DETACH` (`NODETACH`, the default) a node that keeps
/// an edge the clause does not remove is an error.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeleteClause {
    /// Written `DETACH DELETE`: a node's edges are removed with it.
    pub(crate) detach: bool,
    /// Written `NODETACH DELETE` (the default spelled out; `detach` is then `false`).
    pub(crate) explicit_nodetach: bool,
    /// The comma-separated target expressions in written order (at least one; never a label
    /// predicate `n:L`, which the parser refuses, design E1).
    pub(crate) targets: Vec<Expr>,
    /// The keywords as written: from `DETACH` / `NODETACH` (when written) to `DELETE`.
    pub(crate) keyword: Span,
    /// From the first keyword to the end of the last target.
    pub(crate) span: Span,
}

/// `SET item, item, ...` (stage 3c, design W20-W26): each item changes the element a variable
/// holds, once per incoming row, the items left to right (W22).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SetClause {
    /// The comma-separated items in written order (at least one).
    pub(crate) items: Vec<SetItem>,
    /// The `SET` keyword as written.
    pub(crate) keyword: Span,
    /// From the keyword to the end of the last item.
    pub(crate) span: Span,
}

/// One item of a [`SetClause`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SetItem {
    /// What it sets.
    pub(crate) kind: SetItemKind,
    /// The variable whose element it changes (the target, design D2: a plain variable).
    pub(crate) target: Identifier,
    /// The whole item.
    pub(crate) span: Span,
}

/// The kinds of [`SetItem`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SetItemKind {
    /// `v.key = expr` or `(v).key = expr`: sets one property (`NULL` removes it, W20).
    Property {
        /// The property key.
        key: Identifier,
        /// The new value.
        value: Expr,
    },
    /// `v = expr`: replaces every property by the entries of a map or the properties of an
    /// element (W23).
    Replace {
        /// The map or element.
        value: Expr,
    },
    /// `v += expr`: merges the entries of a map or the properties of an element (W24).
    Merge {
        /// The map or element.
        value: Expr,
    },
    /// `v:A:B`, `v:A&B`, `v IS A & B`: adds the labels (W26, design D1).
    Labels(LabelItem),
}

/// The labels of a `SET` / `REMOVE` label item (design D1): a conjunction of names as `INSERT`
/// writes a node's labels (`:A:B`, `:A&B`, `IS A & B`); the parser admits nothing else.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LabelItem {
    /// The names in written order, each once.
    pub(crate) labels: Vec<Identifier>,
    /// From `:` / `IS` to the last name.
    pub(crate) span: Span,
}

/// `REMOVE item, item, ...` (stage 3c, design W20, W26).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RemoveClause {
    /// The comma-separated items in written order (at least one).
    pub(crate) items: Vec<RemoveItem>,
    /// The `REMOVE` keyword as written.
    pub(crate) keyword: Span,
    /// From the keyword to the end of the last item.
    pub(crate) span: Span,
}

/// One item of a [`RemoveClause`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RemoveItem {
    /// What it removes.
    pub(crate) kind: RemoveItemKind,
    /// The variable whose element it changes (a plain variable, design D2).
    pub(crate) target: Identifier,
    /// The whole item.
    pub(crate) span: Span,
}

/// The kinds of [`RemoveItem`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RemoveItemKind {
    /// `v.key` or `(v).key`: removes one property.
    Property {
        /// The property key.
        key: Identifier,
    },
    /// `v:A:B`, `v IS A & B`: removes the labels.
    Labels(LabelItem),
}

/// `INSERT pattern, pattern, ...` or Cypher `CREATE pattern, ...` (stage 3a, design W-a): the
/// nodes and edges of the patterns are created once per incoming row.
///
/// The parser guarantees the insert form of each [`PathPattern`] (design W5-W7): no path
/// variable, no parenthesized path pattern; nodes without `WHERE`, their labels a conjunction
/// of names only ([`LabelExprKind::Label`] / [`LabelExprKind::And`]: `:A&B`, `:A:B`, `IS A &
/// B`); edges directed ([`EdgeDirection::Right`] / [`EdgeDirection::Left`]) with exactly one
/// label name, no quantifier and no `WHERE`. Properties are inline maps of any expressions.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InsertClause {
    /// The comma-separated patterns in written order (at least one).
    pub(crate) patterns: Vec<PathPattern>,
    /// Written as Cypher `CREATE` (one meaning for both spellings).
    pub(crate) cypher: bool,
    /// The keyword (`INSERT` or `CREATE` as written).
    pub(crate) keyword: Span,
    /// From the keyword to the end of the last pattern.
    pub(crate) span: Span,
}

/// `[OPTIONAL] CALL [(vars) | (*)] { query }`: an inline subquery run once per incoming row
/// (stage 2d, design item 8).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CallClause {
    /// `OPTIONAL CALL`: the `OPTIONAL` keyword.
    pub(crate) optional: Option<Span>,
    /// The variable scope clause.
    pub(crate) scope: CallScope,
    /// The body: a whole query ending in `RETURN` (the parser refuses a body without one).
    pub(crate) body: Box<CompositeQuery>,
    /// From `OPTIONAL` (or `CALL`) to the closing `}`.
    pub(crate) span: Span,
    /// Stage 3h: the resolved saved query this clause stands for (a [`ProcedureCall`]
    /// replaced by the resolution: its body is a synthesized `RETURN NULL AS <column>, ..`,
    /// or `FINISH` for a call without columns, that only gives the binder and the planner
    /// the shape of the call's rows; the lowering emits `gql:call_query` instead). `None` for
    /// a written `CALL { }`.
    pub(crate) procedure: Option<ProcedureRef>,
}

/// The variable scope clause of a [`CallClause`]: which outer variables the body reads.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CallScope {
    /// `CALL (a, b) { }`, `CALL () { }`: exactly these variables (none for `()`).
    Variables {
        /// The imported variables in written order.
        variables: Vec<Identifier>,
        /// From `(` to `)`.
        span: Span,
    },
    /// `CALL (*) { }`: every variable in scope (the span of `(*)`).
    All(Span),
    /// `CALL { }` without a scope clause: imports nothing (Neo4j Cypher 25), except what a
    /// Cypher importing `WITH` names ([`LinearQuery::importing`]).
    Implicit,
}

/// `[OPTIONAL] MATCH pattern, pattern, ... [WHERE expr]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MatchClause {
    /// `OPTIONAL MATCH`.
    pub(crate) optional: bool,
    /// The comma-separated path patterns; repeated variables join them.
    pub(crate) patterns: Vec<PathPattern>,
    /// The clause's `WHERE`.
    pub(crate) where_clause: Option<Expr>,
    /// From `OPTIONAL` (or `MATCH`) to the end of the clause.
    pub(crate) span: Span,
}

/// `WITH [DISTINCT] items [ORDER BY ..] [OFFSET|SKIP n] [LIMIT n] [WHERE expr]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WithClause {
    /// `DISTINCT`.
    pub(crate) distinct: bool,
    /// The `*` item (every variable in scope), when written.
    pub(crate) star: Option<Span>,
    /// The explicit items in written order.
    pub(crate) items: Vec<ReturnItem>,
    /// `ORDER BY ...`.
    pub(crate) order_by: Option<OrderBy>,
    /// `OFFSET n` or `SKIP n`.
    pub(crate) offset: Option<CountClause>,
    /// `LIMIT n`.
    pub(crate) limit: Option<CountClause>,
    /// The `WHERE` after the projection (reads the projected names).
    pub(crate) where_clause: Option<Expr>,
    /// From `WITH` to the end of the clause.
    pub(crate) span: Span,
}

/// `LET v = expr, w = expr, ...`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LetClause {
    /// The definitions in written order (at least one).
    pub(crate) bindings: Vec<LetBinding>,
    /// From `LET` to the last definition.
    pub(crate) span: Span,
}

/// One `v = expr` of a [`LetClause`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LetBinding {
    /// The new variable.
    pub(crate) variable: Identifier,
    /// Its value.
    pub(crate) value: Expr,
    /// From the variable to the end of the value.
    pub(crate) span: Span,
}

/// `FILTER [WHERE] expr`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FilterClause {
    /// The condition.
    pub(crate) condition: Expr,
    /// From `FILTER` to the end of the condition.
    pub(crate) span: Span,
}

/// `FOR x IN expr [WITH ORDINALITY i | WITH OFFSET i]` or Cypher `UNWIND expr AS x` (one
/// meaning for both spellings: one row per list item).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ForClause {
    /// The new variable bound to each item.
    pub(crate) variable: Identifier,
    /// The list expression.
    pub(crate) list: Expr,
    /// `WITH ORDINALITY i` / `WITH OFFSET i` (GQL only).
    pub(crate) ordinal: Option<Ordinal>,
    /// Written as Cypher `UNWIND expr AS x`.
    pub(crate) unwind: bool,
    /// From `FOR` (or `UNWIND`) to the end of the clause.
    pub(crate) span: Span,
}

/// The position variable of a [`ForClause`]: `WITH ORDINALITY i` or `WITH OFFSET i`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Ordinal {
    /// Which base the position counts from.
    pub(crate) kind: OrdinalKind,
    /// The new variable bound to the position.
    pub(crate) variable: Identifier,
    /// From `WITH` to the variable.
    pub(crate) span: Span,
}

/// The base of an [`Ordinal`]. Closed by definition: GQL defines exactly these two forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrdinalKind {
    /// `WITH ORDINALITY i`: 1, 2, ...
    Ordinality,
    /// `WITH OFFSET i`: 0, 1, ...
    Offset,
}

/// A path pattern: `[p =] node (edge node)*`, and since stage 2e parenthesized path patterns
/// between its nodes.
///
/// The text is a sequence of nodes and connectors (an edge or a parenthesized path pattern),
/// read as `start steps (group node steps)*`: the plain part up to the first parenthesized path
/// pattern is `start` and `steps` (the whole path when there is none, the tree of the stages
/// before 2e), each parenthesized path pattern opens a [`GroupStep`] that holds it, the node
/// after it and the plain steps up to the next one. Where the text has no node between two
/// connectors or at an end of the path (`((x)-->(y)){2}`, `(a)-->((x)-->(y))+`, `((a)-->(b))
/// ((c)-->(d))`), the parser puts an implicit empty node ([`NodePattern::is_implicit`]); it
/// merges with the adjacent node of a parenthesized path pattern like a written one (P0: the
/// node before a parenthesized path pattern is its first iteration's first node, the node after
/// it the last iteration's last node).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PathPattern {
    /// The path variable of `p = ...`.
    pub(crate) variable: Option<Identifier>,
    /// The first node.
    pub(crate) start: NodePattern,
    /// The following edges, each with the node it leads to, up to the first parenthesized path
    /// pattern.
    pub(crate) steps: Vec<PatternStep>,
    /// The parenthesized path patterns in text order, each with the node and the plain steps
    /// after it (stage 2e); empty for a path without one.
    pub(crate) groups: Vec<GroupStep>,
    /// The whole pattern (the `p =` of a path variable included).
    pub(crate) span: Span,
}

impl PathPattern {
    /// Every edge pattern with the node it leads to, in text order: the plain steps and the
    /// steps of every parenthesized path pattern's body (stage 2e; each body edge once).
    pub(crate) fn all_steps(&self) -> impl Iterator<Item = &PatternStep> {
        self.steps.iter().chain(
            self.groups
                .iter()
                .flat_map(|g| g.group.steps.iter().chain(&g.steps)),
        )
    }

    /// Every node and edge variable written in the pattern (not the path variable), in text
    /// order, those inside the parenthesized path patterns included.
    pub(crate) fn element_variables(&self) -> impl Iterator<Item = &Identifier> {
        let step = PatternStep::variables;
        let plain = self
            .start
            .variable
            .iter()
            .chain(self.steps.iter().flat_map(step));
        plain.chain(self.groups.iter().flat_map(move |g| {
            g.group
                .start
                .variable
                .iter()
                .chain(g.group.steps.iter().flat_map(step))
                .chain(&g.node.variable)
                .chain(g.steps.iter().flat_map(step))
        }))
    }
}

/// A parenthesized path pattern of a [`PathPattern`], the node juxtaposed after it and the plain
/// steps up to the next one (stage 2e).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GroupStep {
    /// The parenthesized path pattern; its first node merges with the node before it (the
    /// last node of the steps before).
    pub(crate) group: Box<ParenthesizedPath>,
    /// The node after it (implicit when not written); merges with its last node.
    pub(crate) node: NodePattern,
    /// The following edges, each with the node it leads to, up to the next parenthesized path
    /// pattern.
    pub(crate) steps: Vec<PatternStep>,
}

/// `( chain [WHERE expr] )` with an optional quantifier: a parenthesized path pattern (GQL
/// G035 / G037 / G050; Neo4j's quantified path pattern). Its body is one chain with at least
/// one edge; a body path variable, a path mode prefix, several patterns, an alternation, a
/// nested parenthesized path pattern and a quantified edge inside are refused by the parser
/// (E17, "not yet supported").
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParenthesizedPath {
    /// The body's first node.
    pub(crate) start: NodePattern,
    /// The body's edges, each with the node it leads to (at least one, none quantified).
    pub(crate) steps: Vec<PatternStep>,
    /// The body's `WHERE` (read per iteration).
    pub(crate) where_clause: Option<Expr>,
    /// `{m,n}`, `{m,}`, `{,n}`, `{n}`, `*`, `+` or `?` (`{0,1}`) after the `)`; `None`:
    /// written without one (exactly one iteration).
    pub(crate) quantifier: Option<Quantifier>,
    /// From `(` to `)` (the quantifier is not part of it, as for an edge).
    pub(crate) span: Span,
}

/// One edge of a path pattern and the node after it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PatternStep {
    /// The edge.
    pub(crate) edge: EdgePattern,
    /// The node it leads to.
    pub(crate) node: NodePattern,
}

impl PatternStep {
    /// The edge variable and the node variable, when written.
    fn variables(&self) -> impl Iterator<Item = &Identifier> {
        self.edge.variable.iter().chain(&self.node.variable)
    }
}

/// `(v:Label {k: expr} WHERE expr)`, every part optional.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NodePattern {
    /// The element variable.
    pub(crate) variable: Option<Identifier>,
    /// The label expression after `:` (or `IS`).
    pub(crate) labels: Option<LabelExpr>,
    /// The inline property map.
    pub(crate) properties: Option<MapLiteral>,
    /// The inline `WHERE`.
    pub(crate) where_clause: Option<Expr>,
    /// From `(` to `)`; empty (`start == end`) for an implicit node.
    pub(crate) span: Span,
}

impl NodePattern {
    /// An implicit empty node the parser put where the text has no node next to a
    /// parenthesized path pattern ([`PathPattern`]); every written node pattern spans at least
    /// its `()`.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read by the binder from stage 2e.T2 on")
    )]
    pub(crate) fn is_implicit(&self) -> bool {
        self.span.start == self.span.end
    }
}

/// The direction of an edge pattern. Undirected GQL edges (`~`) are refused: Graphersal edges
/// are always directed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EdgeDirection {
    /// `-[..]->`, `-->`.
    Right,
    /// `<-[..]-`, `<--`.
    Left,
    /// `-[..]-`, `--`, `-` (either direction; also GQL `<-[..]->`, `<->` and Cypher `<-->`).
    Any,
}

/// `-[e:Label {k: expr} WHERE expr]->` or an abbreviated form, possibly quantified.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EdgePattern {
    /// The direction.
    pub(crate) direction: EdgeDirection,
    /// Whether it is written without brackets (`-->`, `<--`, `--`, `<-->`, `->`, `<-`, `-`,
    /// `<->`).
    pub(crate) abbreviated: bool,
    /// The element variable.
    pub(crate) variable: Option<Identifier>,
    /// The label expression.
    pub(crate) labels: Option<LabelExpr>,
    /// The inline property map.
    pub(crate) properties: Option<MapLiteral>,
    /// The inline `WHERE`.
    pub(crate) where_clause: Option<Expr>,
    /// The quantifier: GQL `{m,n}`, `*`, `+` after the edge, or Cypher `*m..n` inside its
    /// brackets.
    pub(crate) quantifier: Option<Quantifier>,
    /// The whole edge, arrows included (a GQL quantifier after the edge is not part of it).
    pub(crate) span: Span,
}

/// How often a quantified edge (or a parenthesized path pattern) repeats: `min..=max` times
/// (`max` `None`: unbounded). The parser normalizes every spelling (module docs of `parser.rs`)
/// and guarantees `min <= max`: Cypher's empty interval (`*2..1`, `*..0`) is `{0}` with
/// [`Self::empty`] set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Quantifier {
    /// The fewest repetitions (0 allows the zero-length match).
    pub(crate) min: u64,
    /// The most repetitions; `None` for no upper bound.
    pub(crate) max: Option<u64>,
    /// Written in Cypher's bracket form (`[e*m..n]`, lower bound 1 by default), not GQL's.
    pub(crate) cypher: bool,
    /// Cypher's empty interval `*m..n` with `m > n` (also `*..0`; P0 U7): the edge matches
    /// nothing (no row; `min` and `max` are 0, so every bound-reading part sees a valid `{0}`).
    pub(crate) empty: bool,
    /// The quantifier text (`{1,3}`, `*`, `+`, `?` after a parenthesized path pattern, or
    /// `*1..3` inside the brackets).
    pub(crate) span: Span,
    /// The path search of the pattern this edge is the one edge of (issue #41: ISO `ANY
    /// SHORTEST`, `ALL SHORTEST`, `SHORTEST k`, `SHORTEST k GROUP`, `ANY k`, the Neo4j-style
    /// `shortestPath()` / `allShortestPaths()`): it selects among the edge's matches per pair of
    /// endpoints. The parser accepts a path search only on a pattern of one edge (a fixed-length one gets
    /// `{1,1}` and `single` set), so
    /// it rides on that edge's quantifier through the binder, the planner and the lowering;
    /// `None` everywhere else.
    pub(crate) search: Option<PathSearch>,
    /// A fixed-length edge written with a path search (`ANY SHORTEST (a)-[e]->(b)`): the
    /// search treats it as `{1,1}`, while its variable stays one edge, not a group variable.
    pub(crate) single: bool,
}

/// A path search prefix (ISO/IEC 39075 16.6 `<path pattern prefix>`) or a Neo4j-style
/// shortest-path function, normalized to what it selects per pair of endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathSearch {
    /// What is selected.
    pub(crate) selector: PathSelector,
    /// How it was written (decides the start-equals-target rule).
    pub(crate) form: SearchForm,
    /// The prefix text (`ANY SHORTEST`, `SHORTEST 3 GROUPS`) or the function name.
    pub(crate) span: Span,
}

/// What a [`PathSearch`] selects per pair of endpoints, among the trails the pattern matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathSelector {
    /// The `k` shortest trails (ties broken deterministically): `ANY SHORTEST` and
    /// `shortestPath()` are `Paths(1)`, `SHORTEST k` is `Paths(k)`; `ANY` / `ANY k` select
    /// any `k` paths, which the shortest ones are (`Paths(1)` / `Paths(k)`).
    Paths(u64),
    /// Every trail whose length is among the `k` smallest lengths: `ALL SHORTEST`,
    /// `SHORTEST GROUP` and `allShortestPaths()` are `Groups(1)`, `SHORTEST k GROUPS` is
    /// `Groups(k)`.
    Groups(u64),
}

/// How a [`PathSearch`] was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchForm {
    /// An ISO path search prefix.
    Iso,
    /// Neo4j-style `shortestPath(..)`.
    ShortestPath,
    /// Neo4j-style `allShortestPaths(..)`.
    AllShortestPaths,
}

/// A label expression.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LabelExpr {
    /// What it is.
    pub(crate) kind: LabelExprKind,
    /// Its text (parentheses included when written).
    pub(crate) span: Span,
}

/// The kinds of [`LabelExpr`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LabelExprKind {
    /// A label name.
    Label(Identifier),
    /// `%`: any label (the label set is not empty).
    Wildcard,
    /// `!expr`.
    Not(Box<LabelExpr>),
    /// `a & b`; also Cypher `:A:B`, whose span covers `A:B`.
    And(Box<LabelExpr>, Box<LabelExpr>),
    /// `a | b`.
    Or(Box<LabelExpr>, Box<LabelExpr>),
}

/// `{key: expr, ...}`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MapLiteral {
    /// The entries in written order.
    pub(crate) entries: Vec<MapEntry>,
    /// From `{` to `}`.
    pub(crate) span: Span,
}

/// One `key: value` entry of a [`MapLiteral`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MapEntry {
    /// The key.
    pub(crate) key: Identifier,
    /// The value.
    pub(crate) value: Expr,
}

/// An expression.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Expr {
    /// What it is.
    pub(crate) kind: ExprKind,
    /// Its text (the default column name of a `RETURN` item).
    pub(crate) span: Span,
}

/// A literal value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Literal {
    /// `NULL`.
    Null,
    /// `TRUE` / `FALSE`.
    Bool(bool),
    /// An integer (the parser folds a leading minus, so `i64::MIN` is reachable).
    Integer(i64),
    /// A float.
    Float(f64),
    /// A string (unescaped).
    String(String),
}

/// The kinds of [`Expr`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ExprKind {
    /// A literal.
    Literal(Literal),
    /// `[a, b, ...]`.
    List(Vec<Expr>),
    /// `{k: v, ...}`.
    Map(MapLiteral),
    /// `$name`.
    Parameter(String),
    /// A variable reference.
    Variable(Identifier),
    /// `target.key`.
    Property {
        /// The expression whose property is read.
        target: Box<Expr>,
        /// The property key.
        key: Identifier,
    },
    /// `target[index]` or a slice `target[from..to]` (stage 3f, Cypher list indexing): an item
    /// of a list, an entry of a map, a property of an element read by a computed key. The
    /// parser writes `target['key']` with a string literal as [`ExprKind::Property`].
    Index(Box<IndexExpr>),
    /// A prefix operator.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// Its operand.
        operand: Box<Expr>,
    },
    /// An infix operator.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
    },
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// The tested expression.
        operand: Box<Expr>,
        /// `IS NOT NULL`.
        negated: bool,
    },
    /// `expr IS [NOT] LABELED labels`; also Cypher `v:A` in an expression.
    IsLabeled {
        /// The tested expression.
        operand: Box<Expr>,
        /// The label expression.
        labels: LabelExpr,
        /// `IS NOT LABELED`.
        negated: bool,
    },
    /// `CASE ... END`.
    Case(Box<CaseExpr>),
    /// `expr IS [NOT] SOURCE OF edge` / `expr IS [NOT] DESTINATION OF edge` (GQL feature G112):
    /// whether the vertex is the stored source / target of the edge.
    IsEndpoint {
        /// The tested expression (a vertex).
        operand: Box<Expr>,
        /// The edge.
        edge: Box<Expr>,
        /// `SOURCE` or `DESTINATION`.
        end: Endpoint,
        /// `IS NOT ...`.
        negated: bool,
    },
    /// `name([DISTINCT] args)` or `name(*)`.
    FunctionCall {
        /// The function name as written.
        name: Identifier,
        /// `DISTINCT` before the arguments (aggregates).
        distinct: bool,
        /// The arguments.
        args: CallArgs,
    },
    /// A subquery in an expression: `EXISTS { .. }`, `EXISTS ( .. )` or a Cypher pattern
    /// predicate (stage 2b).
    Subquery(Box<SubqueryExpr>),
    /// `target {.key, .*, x, key: expr}`: a Cypher map projection (stage 2c).
    MapProjection(Box<MapProjection>),
    /// `[x IN list WHERE cond | expr]`: a Cypher list comprehension (stage 2c).
    ListComprehension(Box<ListComprehension>),
    /// `[(a)-[:T]->(b) WHERE cond | expr]`: a Cypher pattern comprehension (stage 2c).
    PatternComprehension(Box<PatternComprehension>),
}

/// `target[index]` or `target[from..to]` ([`ExprKind::Index`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IndexExpr {
    /// The list, map or element subscripted.
    pub(crate) target: Expr,
    /// What is read from it.
    pub(crate) subscript: Subscript,
    /// From `[` to `]`.
    pub(crate) brackets: Span,
}

/// The part between the brackets of an [`IndexExpr`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Subscript {
    /// `[i]`: a list item (negative from the end), a map entry, an element property.
    At(Expr),
    /// `[from..to]`, `[from..]`, `[..to]`: a sub-list; an omitted bound is the start / the end.
    Slice {
        /// The first index taken.
        from: Option<Expr>,
        /// The first index no longer taken.
        to: Option<Expr>,
    },
}

impl IndexExpr {
    /// The sub-expressions after the target, left to right.
    pub(crate) fn bounds(&self) -> impl Iterator<Item = &Expr> {
        let (a, b) = match &self.subscript {
            Subscript::At(index) => (Some(index), None),
            Subscript::Slice { from, to } => (from.as_ref(), to.as_ref()),
        };
        a.into_iter().chain(b)
    }

    /// The sub-expressions after the target, mutable.
    pub(crate) fn bounds_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        let (a, b) = match &mut self.subscript {
            Subscript::At(index) => (Some(index), None),
            Subscript::Slice { from, to } => (from.as_mut(), to.as_mut()),
        };
        a.into_iter().chain(b)
    }
}

/// A map projection `target {items}` (stage 2c, design item 7): a map built from the
/// properties of a vertex, an edge or a map, and from further entries.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MapProjection {
    /// The projected value: a variable as written (the binder may substitute a `LET` / `WITH`
    /// name by its expression).
    pub(crate) target: Expr,
    /// The items in written order (possibly none: `v {}`).
    pub(crate) items: Vec<ProjectionItem>,
    /// From `{` to `}`.
    pub(crate) braces: Span,
}

/// One item of a [`MapProjection`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProjectionItem {
    /// `.key`: the target's property or entry `key`, under that key.
    Property(Identifier),
    /// `.*`: every property or entry of the target (the span of `.*`).
    AllProperties(Span),
    /// `x`: the variable's value under its name.
    Variable(Identifier),
    /// `key: expr`.
    Entry(MapEntry),
}

/// A list comprehension `[x IN list WHERE cond | expr]` (stage 2c): the items of `list` for
/// which `cond` is TRUE, each mapped through `expr`. `variable` is local to `filter` and `map`.
///
/// Stage 2d (user decision D23) parses Cypher's list predicates and `reduce` into the same
/// node, told apart by [`Self::form`]: `all(x IN list WHERE cond)` has `filter` (always) and
/// no `map`; `reduce(acc = init, x IN list | expr)` has `map` (always), no `filter`, and its
/// accumulator in the form. Every walk over the parts visits [`Self::init`] too.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ListComprehension {
    /// What the node computes.
    pub(crate) form: ComprehensionForm,
    /// The item variable.
    pub(crate) variable: Identifier,
    /// The list iterated over.
    pub(crate) list: Expr,
    /// The `WHERE` condition.
    pub(crate) filter: Option<Expr>,
    /// The expression after `|`; the item itself when absent.
    pub(crate) map: Option<Expr>,
}

impl ListComprehension {
    /// The initial value of a `reduce` accumulator (evaluated outside the locals).
    pub(crate) fn init(&self) -> Option<&Expr> {
        match &self.form {
            ComprehensionForm::Reduce(accumulator) => Some(&accumulator.init),
            ComprehensionForm::List | ComprehensionForm::Predicate(_) => None,
        }
    }

    /// The initial value of a `reduce` accumulator, mutable.
    pub(crate) fn init_mut(&mut self) -> Option<&mut Expr> {
        match &mut self.form {
            ComprehensionForm::Reduce(accumulator) => Some(&mut accumulator.init),
            ComprehensionForm::List | ComprehensionForm::Predicate(_) => None,
        }
    }
}

/// What a [`ListComprehension`] node computes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ComprehensionForm {
    /// `[x IN list WHERE cond | expr]`: a list.
    List,
    /// `all` / `any` / `none` / `single(x IN list WHERE cond)`: a boolean (or `NULL`).
    Predicate(ListPredicate),
    /// `reduce(acc = init, x IN list | expr)`: the accumulator after the last item.
    Reduce(Box<ReduceAccumulator>),
}

/// Cypher's list predicates (openCypher compatibility forms, stage 2d, D23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListPredicate {
    /// `all(..)`: no item is FALSE.
    All,
    /// `any(..)`: some item is TRUE.
    Any,
    /// `none(..)`: no item is TRUE.
    None,
    /// `single(..)`: exactly one item is TRUE.
    Single,
}

impl ListPredicate {
    /// The function name, for messages.
    pub(crate) fn name(self) -> &'static str {
        match self {
            ListPredicate::All => "all",
            ListPredicate::Any => "any",
            ListPredicate::None => "none",
            ListPredicate::Single => "single",
        }
    }
}

/// The accumulator of `reduce(acc = init, x IN list | expr)`: a second local of the `|` part.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReduceAccumulator {
    /// The accumulator variable.
    pub(crate) variable: Identifier,
    /// Its initial value.
    pub(crate) init: Expr,
}

/// A pattern comprehension `[p = (a)-[:T]->(b) WHERE cond | expr]` (stage 2c): `expr` for every
/// match of the pattern, as a list. Like a subquery (stage 2b), the names bound before it are
/// imports and the new ones are local to it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PatternComprehension {
    /// The pattern (one path with at least one edge, a path variable allowed) and its `WHERE`,
    /// as one non-optional `MATCH` clause: the shape of a subquery body
    /// ([`SubqueryExpr::matches`]). Its span covers the pattern and the `WHERE`.
    pub(crate) body: MatchClause,
    /// The expression after `|`.
    pub(crate) map: Expr,
}

/// A subquery in an expression (stage 2b, design item 6): its body is bound as a nested query
/// whose names are the outer ones (imports) or local ones.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SubqueryExpr {
    /// What the subquery computes.
    pub(crate) kind: SubqueryKind,
    /// How it was written.
    pub(crate) form: SubqueryForm,
    /// The body: one or more non-optional `MATCH` clauses, each with its own `WHERE`. The
    /// pattern forms (`EXISTS { pattern, .. WHERE c }`, a pattern predicate) are one clause
    /// whose span is the pattern list (and its `WHERE`). Empty when [`Self::query`] holds the
    /// body.
    pub(crate) matches: Vec<MatchClause>,
    /// A whole-query body (stage 2d): `{ .. }` holding other clauses than `MATCH` (`OPTIONAL
    /// MATCH`, `WITH`, `LET`, `FILTER`, `FOR`, `CALL`, ...), ending in `RETURN`, possibly a
    /// `UNION` / `NEXT` composition. `None` for a body of `MATCH` clauses only, which is
    /// [`Self::matches`] exactly as in stage 2b.
    pub(crate) query: Option<Box<CompositeQuery>>,
    /// From `EXISTS` (`COUNT`, `COLLECT`) to the closing bracket; for a pattern predicate the
    /// pattern.
    pub(crate) span: Span,
}

/// What a [`SubqueryExpr`] computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubqueryKind {
    /// TRUE when the body has at least one match, else FALSE (never `NULL`).
    Exists,
    /// The list of one value per match of the body: a [`PatternComprehension`] (stage 2c; the
    /// binder binds it as a subquery of this kind) or the openCypher `COLLECT { .. RETURN x }`
    /// (stage 2d, [`SubqueryForm::Braces`]).
    Collect,
    /// The openCypher `COUNT { .. }` (stage 2d): the number of matches (or of returned rows) of
    /// the body.
    Count,
}

/// The spelling of a [`SubqueryExpr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubqueryForm {
    /// `EXISTS { MATCH .. }` or `EXISTS { pattern, .. [WHERE cond] }`; also `COUNT { .. }` and
    /// `COLLECT { .. }`.
    Braces,
    /// `EXISTS ( MATCH .. )` or `EXISTS ( pattern, .. [WHERE cond] )`.
    Parens,
    /// A Cypher pattern predicate, `(a)-[:T]->(b)` where an expression stands: an alias of
    /// `EXISTS { pattern }` that may not introduce a named variable (the binder's check).
    PatternPredicate,
    /// A pattern comprehension `[(a)-->(b) WHERE cond | expr]` ([`SubqueryKind::Collect`]).
    Comprehension,
}

/// Prefix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnaryOp {
    /// `NOT`.
    Not,
    /// `-`.
    Minus,
    /// `+`.
    Plus,
}

/// Infix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinaryOp {
    /// `OR`.
    Or,
    /// `XOR`.
    Xor,
    /// `AND`.
    And,
    /// `=`.
    Eq,
    /// `<>` (Cypher `!=`).
    Ne,
    /// `<`.
    Lt,
    /// `<=`.
    Le,
    /// `>`.
    Gt,
    /// `>=`.
    Ge,
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `%`.
    Mod,
    /// `^` (Cypher power, stage 3f: always a float, left-associative, binds tighter than `*`
    /// and looser than a unary minus).
    Pow,
    /// `||` (string concatenation).
    Concat,
    /// `IN`.
    In,
    /// `STARTS WITH`.
    StartsWith,
    /// `ENDS WITH`.
    EndsWith,
    /// `CONTAINS`.
    Contains,
    /// `=~` (Cypher's regular-expression match: the whole string, the Rust `regex` dialect).
    RegexMatch,
}

/// A `CASE` expression: simple (`CASE x WHEN v THEN ...`) when `operand` is set, searched
/// (`CASE WHEN cond THEN ...`) otherwise.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CaseExpr {
    /// The operand of a simple `CASE`.
    pub(crate) operand: Option<Expr>,
    /// The `WHEN ... THEN ...` arms in order (at least one).
    pub(crate) whens: Vec<CaseWhen>,
    /// The `ELSE` result.
    pub(crate) else_result: Option<Expr>,
}

/// One `WHEN ... THEN ...` arm.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CaseWhen {
    /// The value (simple `CASE`) or condition (searched `CASE`).
    pub(crate) when: Expr,
    /// The result.
    pub(crate) then: Expr,
}

/// The arguments of a function call.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CallArgs {
    /// `(*)`, as in `count(*)` (only `count` takes it).
    Star(Span),
    /// `(a, b, ...)`, possibly empty.
    Exprs(Vec<Expr>),
    /// `CAST(operand AS target)`.
    Cast {
        /// The converted expression.
        operand: Box<Expr>,
        /// The target type.
        target: CastTarget,
        /// The type name as written (one or two words).
        target_span: Span,
    },
    /// The SQL forms of `TRIM`: `TRIM([LEADING | TRAILING | BOTH] [character] FROM source)`.
    /// The plain forms `TRIM(s)` / `trim(list, n)` stay [`CallArgs::Exprs`].
    Trim {
        /// The side trimmed (`BOTH` when not written).
        side: TrimSide,
        /// The trimmed character (the space when not written).
        character: Option<Box<Expr>>,
        /// The trimmed string.
        source: Box<Expr>,
    },
}

impl CallArgs {
    /// The argument expressions in written order (`TRIM(c FROM s)`: `c`, then `s`).
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Expr> {
        let (list, first, second): (&[Expr], Option<&Expr>, Option<&Expr>) = match self {
            CallArgs::Star(_) => (&[], None, None),
            CallArgs::Exprs(args) => (args, None, None),
            CallArgs::Cast { operand, .. } => (&[], Some(operand), None),
            CallArgs::Trim {
                character, source, ..
            } => (&[], character.as_deref(), Some(source)),
        };
        list.iter().chain(first).chain(second)
    }
}

/// The target type of `CAST` (the types Graphersal has values of; other GQL types are refused
/// by the parser).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CastTarget {
    /// `INTEGER` (`INT`, `INT64`, `BIGINT`, `SIGNED INTEGER`).
    Integer,
    /// `FLOAT` (`FLOAT64`, `DOUBLE`, `DOUBLE PRECISION`, `REAL`).
    Float,
    /// `STRING` (`VARCHAR`, `CHAR VARYING`, `CHARACTER VARYING`).
    String,
    /// `BOOLEAN` (`BOOL`).
    Boolean,
}

impl CastTarget {
    /// The canonical GQL type name.
    #[cfg_attr(not(test), allow(dead_code, reason = "used by the tests"))]
    pub(crate) fn name(self) -> &'static str {
        match self {
            CastTarget::Integer => "INTEGER",
            CastTarget::Float => "FLOAT",
            CastTarget::String => "STRING",
            CastTarget::Boolean => "BOOLEAN",
        }
    }
}

/// The side of a SQL `TRIM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrimSide {
    /// `LEADING`: the start only.
    Leading,
    /// `TRAILING`: the end only.
    Trailing,
    /// `BOTH` (the default): both ends.
    Both,
}

/// Which end of an edge `IS SOURCE OF` / `IS DESTINATION OF` tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
    /// `SOURCE`: the stored source (Cypher `startNode(e)`).
    Source,
    /// `DESTINATION`: the stored target (Cypher `endNode(e)`).
    Destination,
}

/// `RETURN [DISTINCT] items`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReturnClause {
    /// `DISTINCT`.
    pub(crate) distinct: bool,
    /// The `*` item (every named variable), when written.
    pub(crate) star: Option<Span>,
    /// The explicit items in written order.
    pub(crate) items: Vec<ReturnItem>,
    /// `GROUP BY ...` after the items (ISO GQL `<group by clause>`); grouping stays implicit,
    /// the binder only checks that the keys are the items without an aggregate.
    pub(crate) group_by: Option<GroupBy>,
    /// From `RETURN` to the last item.
    pub(crate) span: Span,
}

/// `GROUP BY key, ...` or the empty grouping set `GROUP BY ()`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GroupBy {
    /// The grouping keys in written order (empty: `()`): a column name or an item's expression.
    pub(crate) keys: Vec<Expr>,
    /// From `GROUP` to the last key.
    pub(crate) span: Span,
}

/// `expr [AS alias]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReturnItem {
    /// The expression.
    pub(crate) expr: Expr,
    /// The `AS` alias (else the column name is the expression text).
    pub(crate) alias: Option<Identifier>,
    /// The whole item.
    pub(crate) span: Span,
}

/// `ORDER BY item, ...`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OrderBy {
    /// The sort keys in priority order.
    pub(crate) items: Vec<SortItem>,
    /// From `ORDER` to the last item.
    pub(crate) span: Span,
}

/// The direction of a sort key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortDirection {
    /// `ASC` / `ASCENDING`, the default.
    Asc,
    /// `DESC` / `DESCENDING`.
    Desc,
}

/// `expr [ASC|DESC]` (stage 1b may add `NULLS FIRST|LAST`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SortItem {
    /// The sort key.
    pub(crate) expr: Expr,
    /// The direction (`Asc` when not written).
    pub(crate) direction: SortDirection,
    /// The whole item.
    pub(crate) span: Span,
}

/// `OFFSET n` / `SKIP n` / `LIMIT n`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CountClause {
    /// The count (a literal or a parameter; the binder checks it).
    pub(crate) value: Expr,
    /// From the keyword to the value.
    pub(crate) span: Span,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: usize, end: usize) -> Span {
        Span {
            start,
            end,
            line: 1,
            column: start + 1,
        }
    }

    #[test]
    fn query_text_is_read_by_span_and_never_panics() {
        let source = "MATCH (a) RETURN a.name";
        let item = Expr {
            kind: ExprKind::Property {
                target: Box::new(Expr {
                    kind: ExprKind::Variable(Identifier {
                        name: "a".into(),
                        span: span(17, 18),
                    }),
                    span: span(17, 18),
                }),
                key: Identifier {
                    name: "name".into(),
                    span: span(19, 23),
                },
            },
            span: span(17, 23),
        };
        let linear = LinearQuery {
            matches: vec![MatchClause {
                optional: false,
                patterns: vec![PathPattern {
                    variable: None,
                    start: NodePattern {
                        variable: Some(Identifier {
                            name: "a".into(),
                            span: span(7, 8),
                        }),
                        labels: None,
                        properties: None,
                        where_clause: None,
                        span: span(6, 9),
                    },
                    steps: Vec::new(),
                    groups: Vec::new(),
                    span: span(6, 9),
                }],
                where_clause: None,
                span: span(0, 9),
            }],
            stages: vec![Stage::Match(0)],
            ret: ReturnClause {
                distinct: false,
                star: None,
                items: vec![ReturnItem {
                    expr: item.clone(),
                    alias: None,
                    span: span(17, 23),
                }],
                group_by: None,
                span: span(10, 23),
            },
            order_by: None,
            offset: None,
            limit: None,
            importing: None,
            span: span(0, 23),
        };
        let query = Query {
            source: source.into(),
            body: Box::new(CompositeQuery {
                first: QueryBlock {
                    first: linear,
                    unions: Vec::new(),
                    span: span(0, 23),
                },
                next: Vec::new(),
                span: span(0, 23),
            }),
        };
        assert!(query.is_linear());
        assert_eq!(query.text(item.span), "a.name");
        assert_eq!(query.text(query.matches[0].patterns[0].span), "(a)");
        assert_eq!(query.text(span(20, 99)), "");
        assert_eq!(query.text(span(9, 3)), "");
    }
}
