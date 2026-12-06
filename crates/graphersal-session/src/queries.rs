//! Saved queries in the session (`book/src/users_guide/saved_queries.md`): the operations behind
//! the playground's Saved queries menu, editor and run form, the dev server's
//! `/api/v1/queries*` endpoints and its MCP tools `list_saved_queries` / `run_saved_query`.
//!
//! Every operation works on the catalog of the graph the session serves (a Store's graph too:
//! a change is a commit like any other, journaled and recorded in the dev server's change
//! feed). A call may write only the data its body's inferred effects name, and only a query
//! saved as one that writes (enforced by the engine: `graphersal::script::saved_query_effects`);
//! managing them (define, replace, drop, move) is the playground's business, under its
//! authorizer. Saving a query here sets its dialect from the inferred effects
//! (`graphersal::script::with_inferred_dialect`), like the DSL's `g.define_query`.
//!
//! JSON forms:
//!
//! - an **entry** (`list_queries`, `get_query`): `{name, folder, description, params: [{name,
//!   schema, default?, required, description?}], status: "ok"|"error", error?, writes,
//!   effects: [effect], denied_writes: [effect], language, dialect}` with an effect `{action,
//!   element, label, text}` (`element` / `label` `null` when open); `status: "error"` means the query cannot
//!   run (unavailable: its body does not compile, its dialect is unknown, ...); `writes` says a
//!   call may write, `denied_writes` lists the writes of a read-only query's body that a call
//!   denies; `language` is `"rhai"` or `"gql"` (derived from the `dialect`, for example
//!   `graphersal-rhai/1` or `graphersal-gql/2`; an unknown dialect gives its own name);
//!   `get_query` adds `body` (the stored text) and `meta`;
//! - a **spec** (`define_query`): `{name, folder?, description?, params?: [{name, schema,
//!   default?}], language?, body, meta?, replaces?}`: `language` is `"rhai"` (the default) or
//!   `"gql"`; a Rhai `body` is the text of ONE Rhai function named `name` whose parameters are
//!   the declared ones, a GQL `body` is one plain GQL query (no `g.gql(..)` around it) whose
//!   `$name`s are exactly the declared parameters, stored in the declared order; `replaces`
//!   names the query an edit started from (a rename stores the new name and drops the old one
//!   in one commit);
//! - **field errors** (a refused `define_query`): `[{field, message, help?}]` with `field` one
//!   of `name`, `folder`, `description`, `meta`, `language`, `body`, `params`,
//!   `params.<parameter>`, or `general`, so an editor shows each next to its input.

use crate::error::SessionError;
use crate::session::Precondition;
use graphersal::auth::{AccessRequestBuf, Resource};
use graphersal::catalog::{
    Definition, DefinitionKind, GQL_QUERY_DIALECT, QueryDefinition, QueryParam,
};
use graphersal::catalog::{catalog_from_json, catalog_to_json};
use graphersal::changes::Mutation;
use graphersal::prelude::*;
use graphersal::script::{saved_query_effects, with_inferred_dialect};
use serde_json::{Map, Value, json};

use crate::Session;
pub use crate::client::check_integer_literals;
use crate::envelope::{ApiAnswer, QueryOptions};
use crate::problem::Problem;

/// The catalog of the session's graph as the saved-query analysis looks queries up
/// ([`CatalogLookup::query`]): a failing read is kept for [`CatalogLookup::finish`], never taken
/// for "no such query".
struct CatalogLookup<'a> {
    graph: &'a dyn crate::storage::SessionGraph,
    error: std::cell::RefCell<Option<graphersal::error::GraphError>>,
}

impl<'a> CatalogLookup<'a> {
    fn new(graph: &'a dyn crate::storage::SessionGraph) -> Self {
        Self {
            graph,
            error: std::cell::RefCell::new(None),
        }
    }

    /// The saved query `name`; `None` when there is none or the catalog could not be read.
    fn query(&self, name: &str) -> Option<QueryDefinition> {
        match self.graph.query(name) {
            Ok(query) => query,
            Err(err) => {
                self.error.borrow_mut().get_or_insert(err);
                None
            }
        }
    }

    /// The first failed read, if any.
    fn finish(&self) -> Result<(), SessionError> {
        match self.error.borrow_mut().take() {
            Some(err) => Err(err.into()),
            None => Ok(()),
        }
    }
}

/// How deep the call text of a parameter set may nest (the value depth bound of a script).
const MAX_LITERAL_DEPTH: usize = 128;

/// A refused definition: what is wrong with which field of the editor.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldError {
    /// `name`, `folder`, `description`, `meta`, `language`, `body`, `params`,
    /// `params.<parameter>`, `general`; a compression rule's and a property index's form add their own fields
    /// (`label`, `path`, `key`, ...).
    pub field: String,
    /// One line: what is wrong.
    pub message: String,
    /// How to fix it, when the engine knows.
    pub help: Option<String>,
}

impl FieldError {
    pub(crate) fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
            help: None,
        }
    }

    /// The field a catalog error belongs to, with the engine's message and help.
    pub(crate) fn of(err: &DefinitionError) -> Self {
        let field = match err {
            DefinitionError::InvalidName { .. } => "name".to_string(),
            DefinitionError::InvalidFolder { .. } => "folder".to_string(),
            DefinitionError::InvalidField { field, .. } => match field.as_str() {
                "source" | "dialect" => "body".to_string(),
                "description" | "meta" => field.clone(),
                _ => "general".to_string(),
            },
            DefinitionError::InvalidParameter { parameter, .. } => format!("params.{parameter}"),
            // What two definitions of the kind may not share: a compression rule's path, a
            // property index's key (the label and element kind come with it).
            DefinitionError::Conflict { kind, .. } if kind == "property index" => "key".to_string(),
            DefinitionError::Conflict { kind, .. } if kind == "compression rule" => {
                "path".to_string()
            }
            _ => "general".to_string(),
        };
        Self {
            field,
            message: err.to_string(),
            help: err.help(),
        }
    }

    pub(crate) fn to_value(&self) -> Value {
        let mut out = json!({"field": self.field, "message": self.message});
        if let Some(help) = &self.help {
            out["help"] = json!(help);
        }
        out
    }
}

/// JSON of a value of the engine (plain JSON; a uuid as its canonical text).
/// One effect of a saved query: `{action, element, label, text}` (`element` / `label` `null`
/// when open: every kind, every label).
pub(crate) fn effect_json(effect: &AccessRequestBuf) -> Value {
    let request = effect.as_request();
    let (element, label) = match request.resource {
        Resource::Data { element, label } => (element.map(|kind| kind.to_string()), label),
        _ => (None, None),
    };
    json!({
        "action": request.action.kind().name(),
        "element": element,
        "label": label,
        "text": effect.to_string(),
    })
}

pub(crate) fn value_json(value: &ElementProperty) -> Value {
    serde_json::to_value(crate::display::json_safe(value)).unwrap_or(Value::Null)
}

/// Whether `folder` is `prefix` or a folder below it (`""` matches everything).
fn in_folder(folder: Option<&str>, prefix: &str) -> bool {
    prefix.is_empty()
        || folder.is_some_and(|folder| {
            folder == prefix
                || folder
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

/// A Rhai string literal that parses back to `text` (quote, backslash and control characters
/// escaped; nothing is cut).
pub(crate) fn rhai_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A Rhai object-map key: bare when it is an identifier, a string literal otherwise.
fn rhai_key(key: &str) -> String {
    let mut chars = key.chars();
    let identifier = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if identifier {
        key.to_string()
    } else {
        rhai_string(key)
    }
}

/// The Rhai literal of a JSON value: `()`, `true`, `5`, `2.5`, `"x"`, `[..]`, `#{k: v}`.
pub(crate) fn rhai_literal(
    value: &Value,
    depth: usize,
    out: &mut String,
) -> Result<(), SessionError> {
    if depth > MAX_LITERAL_DEPTH {
        return Err(SessionError::coded(
            graphersal::error::ErrorCode::INVALID_PARAMETER,
            format!("the arguments nest deeper than {MAX_LITERAL_DEPTH} levels"),
        ));
    }
    match value {
        Value::Null => out.push_str("()"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(int), _) => out.push_str(&int.to_string()),
            (None, Some(float)) if float.is_finite() => {
                let abs = float.abs();
                let text = if abs != 0.0 && !(1e-6..1e16).contains(&abs) {
                    format!("{float:e}")
                } else {
                    format!("{float}")
                };
                out.push_str(&text);
                if !text.contains(['.', 'e']) {
                    out.push_str(".0");
                }
            }
            _ => {
                return Err(SessionError::coded(
                    graphersal::error::ErrorCode::INVALID_PARAMETER,
                    format!("the number {n} has no Rhai literal"),
                ));
            }
        },
        Value::String(text) => out.push_str(&rhai_string(text)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                rhai_literal(item, depth + 1, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push_str("#{");
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&rhai_key(key));
                out.push_str(": ");
                rhai_literal(item, depth + 1, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// The call text of the saved query `name` with the named arguments `args` (a JSON object;
/// `null` or `{}`: no arguments): `g.query("top", #{country: "DE", limit: 50})`. Values are
/// written as Rhai literals (strings escaped, nothing cut), so the text runs exactly that call;
/// the engine checks them against the parameter schemas when it runs.
pub fn query_call_text(name: &str, args: &Value) -> Result<String, SessionError> {
    call_text("g.query", name, args, SAVED_QUERY_ARGUMENTS)
}

/// What the arguments of a saved query are called in the error of a non-object.
const SAVED_QUERY_ARGUMENTS: &str = "the arguments of a saved query";

/// What the parameters of a GQL query are called in the error of a non-object.
const GQL_PARAMETERS: &str = "the parameters of a GQL query";

/// What the parameters of a Gremlin text are called in the error of a non-object.
const GREMLIN_PARAMETERS: &str = "the parameters of a Gremlin query";

/// The call text of the GQL query `query` with the parameters `params` (a JSON object, `$name`
/// in the query reads the entry `name`; `null` or `{}`: none): `g.gql("MATCH ..", #{min: 30})`.
/// The query is written as one Rhai string literal and the parameters as Rhai literals, so
/// parameter values are never spliced into the query text.
pub fn gql_call_text(query: &str, params: &Value) -> Result<String, SessionError> {
    call_text("g.gql", query, params, GQL_PARAMETERS)
}

/// Which saved queries a client may call by name: folders (each with its subfolders), names,
/// and names excluded from both. `graphersal-mcp` offers the selected queries as tools of their
/// own (`saved_query_tools` of its configuration), `graphersal-serve`'s allow-list mode answers
/// `POST /api/v1/query` only for them; one code for both.
///
/// ```
/// use graphersal_session::queries::SavedQuerySelection;
///
/// let selection = SavedQuerySelection::of(["memory"], ["ui_status"]).excluding(["memory_raw"]);
/// assert!(selection.selects("recall", Some("memory")));
/// assert!(selection.selects("recall", Some("memory/sub")));
/// assert!(!selection.selects("recall", Some("memory-old")));
/// assert!(selection.selects("ui_status", None));
/// assert!(!selection.selects("memory_raw", Some("memory")));
/// assert!(!selection.selects("other", None));
/// assert!(SavedQuerySelection::all().selects("other", None));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedQuerySelection {
    /// Folders (each with its subfolders); `None`: no restriction unless `names` is given.
    folders: Option<Vec<String>>,
    /// Query names; `None`: no selection by name.
    names: Option<Vec<String>>,
    /// Query names never selected.
    exclude: Vec<String>,
}

impl SavedQuerySelection {
    /// Every saved query (the default).
    pub fn all() -> Self {
        Self::default()
    }

    /// The saved queries in `folders` (each with its subfolders, segment-wise: `memory` holds
    /// `memory/sub`, not `memory-old`) and those named in `names`. Both empty: none.
    pub fn of<F, N>(folders: F, names: N) -> Self
    where
        F: IntoIterator,
        F::Item: Into<String>,
        N: IntoIterator,
        N::Item: Into<String>,
    {
        Self {
            folders: Some(folders.into_iter().map(Into::into).collect()),
            names: Some(names.into_iter().map(Into::into).collect()),
            exclude: Vec::new(),
        }
    }

    /// The selection as a configuration file states it: `folders` / `names` `None` when the
    /// key is absent (both absent: every saved query), `exclude` the names never selected.
    pub fn from_parts(
        folders: Option<Vec<String>>,
        names: Option<Vec<String>>,
        exclude: Vec<String>,
    ) -> Self {
        Self {
            folders,
            names,
            exclude,
        }
    }

    /// This selection without the queries named in `names` (added to the excluded ones).
    pub fn excluding<N>(mut self, names: N) -> Self
    where
        N: IntoIterator,
        N::Item: Into<String>,
    {
        self.exclude.extend(names.into_iter().map(Into::into));
        self
    }

    /// Whether the saved query `name` in `folder` (`None`: no folder) is selected.
    pub fn selects(&self, name: &str, folder: Option<&str>) -> bool {
        if self.exclude.iter().any(|n| n == name) {
            return false;
        }
        if self.folders.is_none() && self.names.is_none() {
            return true;
        }
        let by_name = self
            .names
            .as_ref()
            .is_some_and(|names| names.iter().any(|n| n == name));
        let by_folder = self.folders.as_ref().is_some_and(|folders| {
            folder.is_some_and(|folder| {
                folders.iter().any(|f| {
                    folder == f
                        || folder
                            .strip_prefix(f.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
        });
        by_name || by_folder
    }
}

/// `<head>("<first>"[, #{args}])`; `what` names the arguments in the error of a non-object.
fn call_text(head: &str, first: &str, args: &Value, what: &str) -> Result<String, SessionError> {
    let mut out = format!("{head}({}", rhai_string(first));
    match args {
        Value::Null => {}
        Value::Object(map) if map.is_empty() => {}
        Value::Object(_) => {
            out.push_str(", ");
            rhai_literal(args, 0, &mut out)?;
        }
        other => {
            return Err(SessionError::coded(
                graphersal::error::ErrorCode::INVALID_PARAMETER,
                format!(
                    "{what} are a JSON object (parameter name -> value), not {}",
                    match other {
                        Value::Array(_) => "an array",
                        Value::String(_) => "a string",
                        Value::Number(_) => "a number",
                        _ => "a boolean",
                    }
                ),
            ));
        }
    }
    out.push(')');
    Ok(out)
}

/// A text field of a spec: `None` when absent, `null` or empty.
fn spec_text(spec: &Value, key: &str) -> Result<Option<String>, FieldError> {
    match spec.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(FieldError::new(key, format!("{key} must be a string"))),
    }
}

impl Session {
    /// The saved queries of the graph (`folder`: only those in it and below it, segment-wise
    /// like `g.queries(folder)`), by name: the entries described in the module docs, with
    /// `status` from compiling each body (a body that no longer compiles is listed with its
    /// error). Other kinds of definitions are not listed.
    ///
    /// Fails when the catalog cannot be read ([`SessionError::Graph`]).
    pub fn list_queries(&self, folder: Option<&str>) -> Result<Value, SessionError> {
        let queries = self.graph.queries(folder)?;
        Ok(Value::Array(
            queries
                .iter()
                .map(|(name, query)| self.query_entry(name, query, false))
                .collect::<Result<_, _>>()?,
        ))
    }

    /// The saved query `name` (its entry plus `body` and `meta`), `null` when there is none.
    /// Fails like [`Self::list_queries`].
    pub fn get_query(&self, name: &str) -> Result<Value, SessionError> {
        match self.graph.query(name)? {
            Some(query) => self.query_entry(name, &query, true),
            None => Ok(Value::Null),
        }
    }

    /// Whether the graph holds the saved query `name` and `selection` selects it (by its name
    /// and folder): the check of `graphersal-serve`'s allow-list mode before a call, a lookup
    /// of the definition only (no listing entry, no compile, no effect analysis). Fails like
    /// [`Self::list_queries`].
    pub fn offers_saved_query(
        &self,
        name: &str,
        selection: &SavedQuerySelection,
    ) -> Result<bool, SessionError> {
        Ok(self
            .graph
            .query(name)?
            .is_some_and(|query| selection.selects(name, query.folder())))
    }

    /// How many saved queries the graph holds. Fails like [`Self::list_queries`].
    pub fn query_count(&self) -> Result<usize, SessionError> {
        Ok(self.graph.count_kind(DefinitionKind::QUERY)?)
    }

    fn query_entry(
        &self,
        name: &str,
        query: &QueryDefinition,
        full: bool,
    ) -> Result<Value, SessionError> {
        let params: Vec<Value> = query
            .params()
            .iter()
            .map(|(parameter, param)| {
                let mut entry = json!({
                    "name": parameter,
                    "schema": value_json(&param.schema().to_value()),
                    "required": param.is_required(),
                });
                if let Some(default) = param.default_value() {
                    entry["default"] = value_json(default);
                }
                if let Some(description) = param
                    .schema()
                    .annotations()
                    .and_then(|a| a.description.as_deref())
                {
                    entry["description"] = json!(description);
                }
                entry
            })
            .collect();
        let mut entry = json!({
            "name": name,
            "folder": query.folder(),
            "description": query.description(),
            "params": params,
        });
        let lookup = CatalogLookup::new(&*self.graph);
        let analysed = saved_query_effects(&self.engine, &|name| lookup.query(name), name, query);
        lookup.finish()?;
        let effects = match analysed {
            Ok(effects) => {
                entry["status"] = json!("ok");
                effects
            }
            Err(reason) => {
                entry["status"] = json!("error");
                entry["error"] = json!(reason);
                Default::default()
            }
        };
        entry["writes"] = json!(effects.writes);
        entry["effects"] = effects.effects.iter().map(effect_json).collect();
        entry["denied_writes"] = effects.denied_writes.iter().map(effect_json).collect();
        entry["language"] = json!(query.language());
        entry["dialect"] = json!(query.dialect());
        if full {
            entry["body"] = json!(query.source());
            entry["meta"] = json!(query.meta());
            entry["revision"] = json!(query_revision(name, query));
        }
        Ok(entry)
    }

    /// Defines (or replaces) a saved query from a spec (module docs): checked like the DSL's
    /// `g.define_query` (the catalog's rules, then the body compiled: exactly one function named
    /// like the query, its parameters the declared ones; a GQL body parsed, bound and lowered,
    /// its `$name`s the declared parameters), stored in ONE commit. Without
    /// `replaces` an existing query of that name is not overwritten (the editor's "New"); with
    /// `replaces` naming another query, the new name must be free and the old query is dropped
    /// in the same commit (a rename). Answers `{ok: true, query: <entry>}` or `{ok: false,
    /// errors: [{field, message, help?}]}`, never fails otherwise.
    pub fn define_query(&mut self, spec: &Value) -> Value {
        match self.define_query_checked(spec) {
            Ok(entry) => json!({"ok": true, "query": entry}),
            Err(errors) => json!({
                "ok": false,
                "errors": errors.iter().map(FieldError::to_value).collect::<Vec<_>>(),
                "code": crate::problem::codes::INVALID_SAVED_QUERY.code(),
            }),
        }
    }

    fn define_query_checked(&mut self, spec: &Value) -> Result<Value, Vec<FieldError>> {
        const KEYS: [&str; 8] = [
            "name",
            "folder",
            "description",
            "params",
            "language",
            "body",
            "meta",
            "replaces",
        ];
        let Some(object) = spec.as_object() else {
            return Err(vec![FieldError::new(
                "general",
                "the definition is a JSON object {name, folder?, description?, params?, \
                 language?, body, meta?, replaces?}",
            )]);
        };
        if let Some(unknown) = object.keys().find(|key| !KEYS.contains(&key.as_str())) {
            return Err(vec![FieldError::new(
                "general",
                format!("unknown key '{unknown}' (the keys are {})", KEYS.join(", ")),
            )]);
        }
        let mut errors = Vec::new();
        let mut text = |key: &str| match spec_text(spec, key) {
            Ok(value) => value,
            Err(err) => {
                errors.push(err);
                None
            }
        };
        let name = text("name")
            .map(|n| n.trim().to_string())
            .unwrap_or_default();
        let folder = text("folder").map(|f| f.trim().to_string());
        let description = text("description");
        let meta = text("meta");
        let language = text("language");
        let body = text("body").unwrap_or_default();
        let replaces = text("replaces").filter(|old| *old != name);
        let is_edit = spec
            .get("replaces")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());

        if name.is_empty() {
            errors.push(FieldError::new(
                "name",
                "a saved query needs a name (a Rhai identifier such as top_customers)",
            ));
        }
        let gql = match language.as_deref().map(str::trim) {
            None | Some("rhai") => false,
            Some("gql") => true,
            Some(other) => {
                errors.push(FieldError::new(
                    "language",
                    format!("unknown language '{other}' (the languages are rhai and gql)"),
                ));
                false
            }
        };
        if body.trim().is_empty() {
            errors.push(FieldError::new(
                "body",
                if gql {
                    "the body is empty: write the GQL query"
                } else {
                    "the body is empty: write the function's body"
                },
            ));
        }

        // Each field on its own, so every wrong field is reported at once.
        // Fields other than the name are checked on a definition named like the query, or with
        // a valid stand-in name while the name itself is wrong.
        let mut probe_name = name.as_str();
        if name.is_empty() {
            probe_name = "q";
        } else if let Err(err) =
            Definition::query(name.as_str(), QueryDefinition::new("fn")).validate()
        {
            errors.push(FieldError::of(&err));
            probe_name = "q";
        }
        let mut query = QueryDefinition::new(body.clone());
        if gql {
            // The language travels as the dialect; `with_inferred_dialect` keeps it and sets the
            // version the plan's writes give.
            query = query.with_dialect(GQL_QUERY_DIALECT);
        }
        if let Some(folder) = &folder {
            query = query.with_folder(folder.clone());
            if let Err(err) = Definition::query(
                probe_name,
                QueryDefinition::new("fn").with_folder(folder.clone()),
            )
            .validate()
            {
                errors.push(FieldError::of(&err));
            }
        }
        if let Some(description) = &description {
            query = query.with_description(description.clone());
        }
        if let Some(meta) = &meta {
            query = query.with_meta(meta.clone());
        }

        let mut declared: Vec<(String, QueryParam)> = Vec::new();
        match spec.get("params") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    let Some(parameter) = item.get("name").and_then(Value::as_str) else {
                        errors.push(FieldError::new(
                            "params",
                            format!("parameter {} has no name", index + 1),
                        ));
                        continue;
                    };
                    let parameter = parameter.trim().to_string();
                    let field = format!("params.{parameter}");
                    if declared.iter().any(|(known, _)| *known == parameter) {
                        errors.push(FieldError::new(
                            field,
                            format!("the parameter '{parameter}' is declared twice"),
                        ));
                        continue;
                    }
                    let mut declaration = Map::new();
                    for (key, value) in item.as_object().into_iter().flatten() {
                        if key != "name" {
                            declaration.insert(key.clone(), value.clone());
                        }
                    }
                    let value: ElementProperty =
                        match serde_json::from_value(Value::Object(declaration)) {
                            Ok(value) => value,
                            Err(err) => {
                                errors.push(FieldError::new(field, err.to_string()));
                                continue;
                            }
                        };
                    let checked = QueryParam::from_value(&parameter, &value).and_then(|param| {
                        Definition::query(
                            probe_name,
                            QueryDefinition::new("fn").with_param(parameter.clone(), param.clone()),
                        )
                        .validate()
                        .map(|()| param)
                    });
                    match checked {
                        Ok(param) => declared.push((parameter, param)),
                        Err(err) => {
                            let mut error = FieldError::of(&err);
                            error.field = field;
                            errors.push(error);
                        }
                    }
                }
            }
            Some(_) => errors.push(FieldError::new(
                "params",
                "params is a list [{name, schema, default?}]",
            )),
        }
        if !errors.is_empty() {
            return Err(errors);
        }

        // The parameters in the order of the function's signature (as `g.define_query` stores
        // them); a body that does not compile keeps the declared order and fails below. A GQL
        // query keeps the order of the editor.
        if !gql
            && let Ok(ast) = self.engine.compile(&body)
            && let Some(function) = ast.iter_fn_def().next()
        {
            let signature: Vec<String> = function.params.iter().map(|p| p.to_string()).collect();
            declared.sort_by_key(|(parameter, _)| {
                signature
                    .iter()
                    .position(|p| p == parameter)
                    .unwrap_or(usize::MAX)
            });
        }
        for (parameter, param) in declared {
            query = query.with_param(parameter, param);
        }
        if let Err(err) = Definition::query(name.as_str(), query.clone()).validate() {
            return Err(vec![FieldError::of(&err)]);
        }
        // The body checked like `g.define_query` checks it, and the dialect its effects give.
        let lookup = CatalogLookup::new(&*self.graph);
        let inferred =
            with_inferred_dialect(&self.engine, &|name| lookup.query(name), &name, query);
        lookup
            .finish()
            .map_err(|err| vec![FieldError::new("general", err.to_string())])?;
        let query = inferred.map_err(|reason| {
            vec![FieldError::new(
                "body",
                format!("The body is not a valid saved query: {reason}"),
            )]
        })?;
        let definition = Definition::query(name.as_str(), query);

        // New, replace or rename: the name rules of the editor.
        self.graph
            .store_query(definition, is_edit, replaces.as_deref())?;
        self.get_query(&name)
            .map_err(|err| vec![FieldError::new("general", err.to_string())])
    }

    /// The preview of a call of the saved query `name` with the named arguments `args` (a JSON
    /// object, as [`query_call_text`] takes them): the run form shows it before it runs a query
    /// that writes. The call runs as a dry run (`graphersal::script::eval_value_dry_run`, under
    /// the playground's authorizer) and everything is rolled back. Answers `{ok: true, changes:
    /// {vertices_added, vertices_dropped, edges_added, edges_dropped, properties_set,
    /// properties_removed, labels_changed, other}}` (counts of the net changes) or `{ok: false,
    /// error}` (the error JSON of a run).
    pub fn preview_query(&mut self, name: &str, args: &Value) -> Value {
        let script = match query_call_text(name, args) {
            Ok(script) => script,
            Err(message) => {
                let message = message.to_string();
                return json!({"ok": false, "error": {"message": message,
                    "code": graphersal::error::ErrorCode::INVALID_REQUEST.get(),
                    "diagnostic": message}});
            }
        };
        let any: std::sync::Arc<dyn graphersal::storage::AnyGraph> = self.graph.clone();
        let limits = &self.presets().limits.clone();
        match graphersal::script::eval_value_dry_run(
            any,
            &script,
            Default::default(),
            limits,
            crate::session::playground_authorizer(),
        ) {
            Ok((_, changes)) => {
                let mut counts = json!({
                    "vertices_added": 0, "vertices_dropped": 0, "edges_added": 0,
                    "edges_dropped": 0, "properties_set": 0, "properties_removed": 0,
                    "labels_changed": 0, "other": 0,
                });
                for mutation in changes.compact().mutations() {
                    let key = match mutation {
                        Mutation::AddVertex { .. } => "vertices_added",
                        Mutation::DropVertex { .. } => "vertices_dropped",
                        Mutation::AddEdge { .. } => "edges_added",
                        Mutation::DropEdge { .. } => "edges_dropped",
                        Mutation::SetProperty { .. } => "properties_set",
                        Mutation::RemoveProperty { .. } => "properties_removed",
                        Mutation::AddLabel { .. }
                        | Mutation::RemoveLabel { .. }
                        | Mutation::SetEdgeLabel { .. } => "labels_changed",
                        _ => "other",
                    };
                    counts[key] = json!(counts[key].as_u64().unwrap_or(0) + 1);
                }
                json!({"ok": true, "changes": counts})
            }
            Err(err) => json!({
                "ok": false,
                "error": crate::session::script_error(
                    &graphersal::script::map_eval_error(err, limits),
                    limits,
                ),
            }),
        }
    }

    /// Runs the saved query `name` with the named arguments `params` (a JSON object as
    /// [`query_call_text`] takes it; `null`: none) under `authorizer` with `options`, stopped by
    /// `cancel`: `POST /api/v1/query` of the dev server and the WebAssembly engine's
    /// `runSavedQuery` (behind the playground profile API's `query(name, params)`). One run like
    /// [`Self::execute_with_cancel`] (a unit, journaled, in the change feed), without the
    /// display and the drawn subgraph, on the client path (`client.rs`) for a query of any
    /// language: the arguments become values directly (typed as [`query_call_text`] types them),
    /// the query is called by name (its definition read once, by the call) and the answer is
    /// written once, rows included, with no Rhai text and no playground response.
    ///
    /// The answer ([`ApiAnswer`], `crate::envelope`): `200` with `{results, columns?, mutated,
    /// changes, counters, commit_seq, profile?}` (`results`: every result in the typed value
    /// encoding, never cut, at most `options.limit`; `columns` for a query written in GQL;
    /// `changes`: `{data, schema, definitions}`), or the problem document of the failure with
    /// its status (an unknown query `404`, a parameter the schema refuses, a write the
    /// authorizer denies `403`, ...; `profile` as an extension when asked).
    pub fn run_saved_query_text(
        &mut self,
        name: &str,
        params: &Value,
        options: &QueryOptions,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
    ) -> ApiAnswer {
        let args = match crate::client::json_params(params, SAVED_QUERY_ARGUMENTS) {
            Ok(args) => args,
            Err(err) => return ApiAnswer::failed(Problem::from(&err)),
        };
        self.run_client(
            crate::client::ClientCall::Saved { name, args },
            options,
            authorizer,
            cancel,
            || format!("the saved query \"{name}\" failed"),
        )
    }

    /// [`Self::run_saved_query_text`] on a READER: a session of [`Self::template`] on another
    /// thread, beside the one session that writes (graphersal-serve's reader pool). The query
    /// runs only when it is written in GQL and reads only (dialect `graphersal-gql/1`): one GQL
    /// query, which reads one committed state of the graph under one read lock, so no whole-run
    /// unit is opened (it would hold the graph's lock upgradable, one thread at a time) and the
    /// answer is that of [`Self::run_saved_query_text`] with `mutated: false` and no
    /// `changes`. `None` for any other query (one that may write, one written in Rhai, whose
    /// several statements the one session runs as one unit, one kept opaque): only its
    /// definition was read, nothing ran and nothing was counted; the host runs
    /// [`Self::run_saved_query_text`] on the session that writes. An unknown query, a refused
    /// argument and a denied call are answered here. Pass a reading authorizer
    /// ([`crate::authorizer_for`] with `read_only`): no write is ever attempted, it is the
    /// safety net.
    pub fn run_saved_query_text_reading(
        &mut self,
        name: &str,
        params: &Value,
        options: &QueryOptions,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
    ) -> Option<ApiAnswer> {
        let args = match crate::client::json_params(params, SAVED_QUERY_ARGUMENTS) {
            Ok(args) => args,
            Err(err) => return Some(ApiAnswer::failed(Problem::from(&err))),
        };
        self.run_client_on(
            crate::client::Lane::Reader,
            crate::client::ClientCall::Saved { name, args },
            options,
            authorizer,
            cancel,
            || format!("the saved query \"{name}\" failed"),
        )
    }

    /// [`Self::run_gql_text`] on a READER (see [`Self::run_saved_query_text_reading`]): the
    /// query runs only when its plan writes nothing, decided from the plan before anything runs
    /// (`ScriptGraphTraversalSource::execute_dynamic_reading`); one GQL query reads one
    /// committed state under one read lock. `None` for a query whose plan may write: nothing
    /// ran, the host runs [`Self::run_gql_text`] on the session that writes. A syntax error or a
    /// refused parameter is answered here (as the session would answer it). Pass a reading
    /// authorizer.
    pub fn run_gql_text_reading(
        &mut self,
        query: &str,
        params: &Value,
        options: &QueryOptions,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
    ) -> Option<ApiAnswer> {
        let params = match crate::client::json_params(params, GQL_PARAMETERS) {
            Ok(params) => params,
            Err(err) => return Some(ApiAnswer::failed(Problem::from(&err))),
        };
        self.run_client_on(
            crate::client::Lane::Reader,
            crate::client::ClientCall::Gql { query, params },
            options,
            authorizer,
            cancel,
            || "the GQL query failed".to_string(),
        )
    }

    /// Runs the GQL query `query` with the parameters `params` (a JSON object, `$name` in the
    /// query reads the entry `name`; `null` or `{}`: none) under `authorizer` with `options`,
    /// stopped by `cancel`: `POST /api/v1/gql` of the dev server. The query runs as
    /// [`gql_call_text`] writes it (`g.gql("..", #{..})`, the parameters typed from JSON exactly
    /// as the playground's GQL tabs and the MCP `gql` tool type them: an integer stays an
    /// integer, a float a float, an object a map), as ONE run like
    /// [`Self::execute_with_cancel`]: a write (`INSERT`, `SET`, `DELETE`, ...) commits when the
    /// run succeeds and is rolled back completely when it fails; journaled, in the change feed,
    /// without the display and the drawn subgraph. On the client path (`client.rs`): no Rhai
    /// text is parsed and the answer is written once, the rows straight from the execution.
    ///
    /// The answer is that of [`Self::run_saved_query_text`] (a syntax error `400`, a parameter
    /// the query reads but `params` lacks `400`, a write the authorizer denies `403`, ...), with
    /// `columns` (the `RETURN` names, `[]` for a write without one); with `options.profile` both
    /// a success and a failure carry `profile` (the traversal metrics, `execution.profile` of
    /// [`Self::execute`]; on a failure the partial metrics or `null`).
    pub fn run_gql_text(
        &mut self,
        query: &str,
        params: &Value,
        options: &QueryOptions,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
    ) -> ApiAnswer {
        let params = match crate::client::json_params(params, GQL_PARAMETERS) {
            Ok(params) => params,
            Err(err) => return ApiAnswer::failed(Problem::from(&err)),
        };
        self.run_client(
            crate::client::ClientCall::Gql { query, params },
            options,
            authorizer,
            cancel,
            || "the GQL query failed".to_string(),
        )
    }

    /// Runs the Gremlin text `query` (a script of the Rhai DSL, as `POST /api/ui/execute` takes it)
    /// with the parameters `params` (a JSON object; `null` or `{}`: none) under `authorizer`
    /// with `options`, stopped by `cancel`: `POST /api/v1/gremlin`. Each
    /// parameter is a script variable of its name, and all of them the map `params`, typed from
    /// JSON as [`Self::run_gql_text`] types its parameters (an integer that fits an `i64` stays an
    /// integer, any other number is a float, a string stays a string, an array is a list, an
    /// object a map); a value is never spliced into the text. A name must be an identifier and
    /// not a global of the DSL (`g`, `P`, `params`, ...). The text is parsed once per thread:
    /// sent again with other values, its compiled form is reused
    /// ([`graphersal::script::ScriptGraphTraversalSource::eval_from_host`]).
    ///
    /// ONE run like [`Self::execute_with_cancel`] on the client path (`client.rs`): every write of
    /// the text commits when the run succeeds and is rolled back completely when it fails;
    /// journaled, in the change feed. The answer is that of [`Self::run_saved_query_text`]: a
    /// text whose value is a traversal not run yet (`g.V().has("name", who).values("age")`) runs
    /// it, its rows written once straight from the execution (and profiled when asked); a value
    /// the text computed (`.to_list()`, a map, a number) is written as it is (`profile` null).
    pub fn run_gremlin_text(
        &mut self,
        query: &str,
        params: &Value,
        options: &QueryOptions,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
    ) -> ApiAnswer {
        let params = match crate::client::json_params(params, GREMLIN_PARAMETERS) {
            Ok(params) => params,
            Err(err) => return ApiAnswer::failed(Problem::from(&err)),
        };
        self.run_client(
            crate::client::ClientCall::Script {
                text: query,
                params,
            },
            options,
            authorizer,
            cancel,
            || "the Gremlin query failed".to_string(),
        )
    }

    /// [`Self::run_saved_query_text`] with default options, its answer in the legacy test form
    /// ([`legacy_answer`]): what the tests written before the one answer envelope compare.
    #[cfg(test)]
    pub(crate) fn run_saved_query(
        &mut self,
        name: &str,
        params: &Value,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
    ) -> Value {
        legacy_answer(self.run_saved_query_text(
            name,
            params,
            &QueryOptions::default(),
            authorizer,
            cancel,
        ))
    }

    /// [`Self::run_gql_text`] with the query options of `options` ([`query_options_of`]), its
    /// answer in the legacy test form ([`legacy_answer`]).
    #[cfg(test)]
    pub(crate) fn run_gql(
        &mut self,
        query: &str,
        params: &Value,
        options: &crate::RunOptions,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
    ) -> Value {
        legacy_answer(self.run_gql_text(
            query,
            params,
            &query_options_of(options),
            authorizer,
            cancel,
        ))
    }

    /// One run of `script` for an API caller, the path [`Self::run_saved_query`] and
    /// [`Self::run_gql`] took before the client path (`client.rs`), kept as the oracle of its
    /// differential tests (`client_tests.rs`):
    /// [`Self::execute_with_cancel`] without the display (`options`' display limits replaced)
    /// and the drawn subgraph, its answer reshaped to `{ok, results | error, mutated, changes}` (no `counters`, no
    /// `commit_seq`: `without_commit_fields` takes them out of the client path's answer)
    /// plus `profile` when `options.profile` is set. `failed` names the failure when the engine
    /// answers no error object.
    #[cfg(test)]
    fn run_for_api(
        &mut self,
        script: &str,
        options: &crate::RunOptions,
        authorizer: std::sync::Arc<dyn graphersal::auth::Authorizer>,
        cancel: &graphersal::exec::CancelToken,
        failed: impl FnOnce() -> String,
    ) -> Value {
        let options = crate::RunOptions {
            max_rows: Some(1),
            max_items: Some(1),
            no_limit: false,
            offset: None,
            subgraph_max_elements: Some(0),
            subgraph_degrees: false,
            ..options.clone()
        };
        let text = self.execute_with_cancel(script, &options, authorizer, cancel);
        let answer: Value = match serde_json::from_str(&text) {
            Ok(answer) => answer,
            Err(err) => {
                return api_failure(
                    format!("malformed engine answer: {err}"),
                    graphersal::error::ErrorCode::INTERNAL_ERROR,
                );
            }
        };
        let ok = answer["ok"].as_bool().unwrap_or(false);
        let mutated = answer["mutated"].as_bool().unwrap_or(false);
        let changes = match answer.get("changes") {
            Some(changes) if changes.is_object() => changes.clone(),
            _ => json!({"data": false, "schema": false, "definitions": false}),
        };
        let execution = answer.get("execution").cloned().unwrap_or(Value::Null);
        let mut shaped = if ok {
            let results = match execution.get("results") {
                Some(results) if results.is_array() => results.clone(),
                _ => Value::Array(Vec::new()),
            };
            json!({"ok": true, "results": results, "mutated": mutated, "changes": changes})
        } else {
            let error = match execution.get("error") {
                Some(error) if error.is_object() => error.clone(),
                _ => json!({
                    "message": failed(),
                    "code": graphersal::error::ErrorCode::OPERATION_FAILED.get(),
                }),
            };
            json!({"ok": false, "error": error, "mutated": mutated, "changes": changes})
        };
        if options.profile {
            shaped["profile"] = execution.get("profile").cloned().unwrap_or(Value::Null);
        }
        shaped
    }

    /// [`Self::define_query`] under a [`Precondition`] on the query the spec writes (its
    /// `replaces` when it names one, else its `name`), checked in the same session job as the
    /// write: `Match(rev)` needs that query to exist with revision `rev`, `NoneMatchAny` needs
    /// it not to exist. A failed precondition is a [`SessionError::RevisionMismatch`] or
    /// [`SessionError::AlreadyExists`]; a spec without a usable name is not checked (the
    /// definition answers its own errors). A successful answer carries the new `revision` at
    /// the top level.
    pub fn define_query_if(
        &mut self,
        spec: &Value,
        precondition: &Precondition,
    ) -> Result<Value, SessionError> {
        if !matches!(precondition, Precondition::None) {
            let target = spec
                .get("replaces")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| spec.get("name").and_then(Value::as_str))
                .map(|s| s.trim().to_string());
            if let Some(target) = target {
                let current = self.query_revision_of(&target)?;
                precondition.check(current.as_deref(), &target)?;
            }
        }
        let mut answer = self.define_query(spec);
        if answer.get("ok") == Some(&Value::Bool(true)) {
            let revision = answer
                .pointer("/query/revision")
                .cloned()
                .unwrap_or(Value::Null);
            answer["revision"] = revision;
        }
        Ok(answer)
    }

    /// [`Self::drop_query`] under a [`Precondition`] on that query, checked in the same session
    /// job as the write (see [`Self::define_query_if`]).
    pub fn drop_query_if(
        &mut self,
        name: &str,
        precondition: &Precondition,
    ) -> Result<bool, SessionError> {
        if !matches!(precondition, Precondition::None) {
            let current = self.query_revision_of(name)?;
            precondition.check(current.as_deref(), name)?;
        }
        self.drop_query(name)
    }

    /// The revision of the saved query `name` ([`Definition::revision`]), `None` when there is
    /// none. Fails like [`Self::list_queries`].
    pub fn query_revision_of(&self, name: &str) -> Result<Option<String>, SessionError> {
        Ok(self
            .graph
            .query(name)?
            .map(|query| query_revision(name, &query)))
    }

    /// Drops the saved query `name`: `true`, or `false` when there was none. One commit.
    pub fn drop_query(&mut self, name: &str) -> Result<bool, SessionError> {
        self.graph.drop_definition(DefinitionKind::QUERY, name)
    }

    /// Moves the saved query `name` into `folder` (`None` or `""`: the root). One commit.
    pub fn move_query(&mut self, name: &str, folder: Option<&str>) -> Result<Value, SessionError> {
        let folder = folder.map(str::trim).filter(|f| !f.is_empty());
        self.graph.move_query_into(name, folder)?;
        self.get_query(name)
    }

    /// The catalog as its JSON exchange form (`{"definitions": [..]}`, every kind: saved
    /// queries, compression rules and kinds this version does not know): the playground's
    /// catalog file (`graphersal-catalog-<stamp>.json`, Catalog ▸ Save catalog).
    ///
    /// Fails when the catalog cannot be read ([`SessionError::Graph`]).
    pub fn save_catalog_text(&self) -> Result<String, SessionError> {
        Ok(self.graph.catalog_text()?)
    }

    /// "Load catalog": stores every definition of a catalog file (`{"definitions": [..]}`,
    /// every kind) in ONE commit, replacing those of the same kind and name; with `replace` the
    /// definitions the file does not have are dropped first (the catalog becomes the file's). A
    /// compression rule in it runs its re-encode pass in that commit. Bodies of saved queries
    /// are not compiled here (a query that does not compile is listed with its error). Answers
    /// `{loaded, graph}` (`graph`: the graph info).
    pub fn load_catalog(&mut self, text: &str, replace: bool) -> Result<Value, SessionError> {
        let definitions =
            catalog_from_json(text).map_err(|err| format_diagnostic(&GraphError::from(err)))?;
        let loaded = definitions.len();
        self.graph.load_catalog(definitions, replace)?;
        Ok(json!({"loaded": loaded, "graph": self.info()?}))
    }
}

/// The answer of an API run ([`Session::run_for_api`], the oracle of the differential tests)
/// refused before it ran: the legacy test form `{ok: false, error: {message, code}, mutated:
/// false, changes, counters: null, commit_seq: null}` with nothing changed.
#[cfg(test)]
fn api_failure(message: String, code: graphersal::error::ErrorCode) -> Value {
    json!({"ok": false, "error": {"message": message, "code": code.get()},
           "mutated": false, "changes": {"data": false, "schema": false, "definitions": false},
           "counters": null, "commit_seq": null})
}

/// The query options of the playground's run options `options` (`profile`, `profile_types`,
/// `spelling`; the display keys have no place in a query request).
#[cfg(test)]
pub(crate) fn query_options_of(options: &crate::RunOptions) -> QueryOptions {
    QueryOptions::new()
        .with_profile(options.profile)
        .with_profile_types(options.profile_types.clone())
        .with_spelling(options.spelling)
}

/// An [`ApiAnswer`] in the legacy test form the tests written before the one answer envelope
/// compare: a success `{ok: true, results, mutated, changes, counters, commit_seq, profile?}`
/// (its `columns` and `run_id` left out), a failure `{ok: false, error: {message, code, help?,
/// step_id?, step_path?, position?}, mutated, changes, counters: null, commit_seq, profile?}`
/// from its problem document (`detail` as `message`, the `details` members in the error; the
/// status is checked to be the code's).
#[cfg(test)]
pub(crate) fn legacy_answer(answer: ApiAnswer) -> Value {
    let status = answer.status();
    let body = answer.to_value();
    let Value::Object(mut map) = body else {
        panic!("an answer is an object: {body}");
    };
    if status == 200 {
        assert!(
            map.contains_key("results"),
            "a success has results: {map:?}"
        );
        map.remove("columns");
        map.remove("run_id");
        let mut out = serde_json::Map::new();
        out.insert("ok".into(), Value::Bool(true));
        out.extend(map);
        return Value::Object(out);
    }
    let code = map["code"].as_u64().expect("a problem has a code");
    let entry = crate::problem::ProblemCode::of(u16::try_from(code).expect("a code"))
        .expect("a code of the table");
    assert_eq!(status, entry.status(), "the status of code {code}");
    assert_eq!(map["status"], json!(status), "{map:?}");
    let mut error = serde_json::Map::new();
    error.insert("message".into(), map["detail"].clone());
    error.insert("code".into(), json!(code));
    if let Some(help) = map.get("help") {
        error.insert("help".into(), help.clone());
    }
    if let Some(Value::Object(details)) = map.get("details") {
        error.extend(details.clone());
    }
    let mut out = json!({
        "ok": false,
        "error": Value::Object(error),
        "mutated": map.get("mutated").cloned().unwrap_or(json!(false)),
        "changes": map.get("changes").cloned()
            .unwrap_or(json!({"data": false, "schema": false, "definitions": false})),
        "counters": null,
        "commit_seq": map.get("commit_seq").cloned().unwrap_or(Value::Null),
    });
    if let Some(profile) = map.remove("profile") {
        out["profile"] = profile;
    }
    out
}

/// The saved queries of `g` in `folder` and below it (segment-wise like `g.queries(folder)`;
/// `None` or `""`: all), by name; the storage's error when it cannot read its catalog.
pub fn queries_in<S: GraphStorage>(
    g: &S,
    folder: Option<&str>,
) -> Result<Vec<(String, QueryDefinition)>, GraphError> {
    let prefix = folder.unwrap_or("").trim().trim_end_matches('/');
    Ok(g.definitions()?
        .filter(|definition| definition.kind() == DefinitionKind::QUERY)
        .filter_map(|definition| {
            let query = definition.as_query()?;
            in_folder(query.folder(), prefix)
                .then(|| (definition.name().to_string(), query.clone()))
        })
        .collect())
}

/// The saved query `name` of `g`, `None` when there is none; the storage's error when it
/// cannot read its catalog.
pub fn query_in<S: GraphStorage>(g: &S, name: &str) -> Result<Option<QueryDefinition>, GraphError> {
    Ok(g.definition(DefinitionKind::QUERY, name)?
        .and_then(Definition::as_query)
        .cloned())
}

/// How many definitions of `kind` `g` holds; the storage's error when it cannot read its
/// catalog.
pub fn count_kind<S: GraphStorage>(g: &S, kind: DefinitionKind) -> Result<usize, GraphError> {
    Ok(g.definitions()?
        .filter(|definition| definition.kind() == kind)
        .count())
}

/// Stores the checked saved query `definition` in `g` in ONE commit, with the editor's name
/// rules: a new query (not `is_edit`) or a rename (`replaces`) needs a free name; `replaces`
/// must still exist and is dropped in the same commit.
pub(crate) fn store_query<S: GraphStorage>(
    g: &mut S,
    definition: Definition,
    is_edit: bool,
    replaces: Option<&str>,
) -> Result<(), Vec<FieldError>> {
    let name = definition.name().to_string();
    let exists = |g: &S, name: &str| {
        g.definition(DefinitionKind::QUERY, name)
            .map(|found| found.is_some())
            .map_err(|err| vec![FieldError::new("general", format_diagnostic(&err))])
    };
    if (!is_edit || replaces.is_some()) && exists(g, &name)? {
        return Err(vec![FieldError::new(
            "name",
            format!("a saved query named '{name}' exists already; choose another name"),
        )]);
    }
    if let Some(old) = replaces
        && !exists(g, old)?
    {
        return Err(vec![FieldError::new(
            "general",
            format!("the saved query '{old}' no longer exists (dropped elsewhere?)"),
        )]);
    }
    g.transaction(|unit| {
        let mut source = GraphTraversalSource::new(&mut *unit);
        source.set_definition(definition)?;
        if let Some(old) = replaces {
            source.remove_definition(DefinitionKind::QUERY, old)?;
        }
        Ok::<(), BoxedTraverserError>(())
    })
    .map_err(|err| vec![FieldError::new("general", format_diagnostic(&*err))])
}

/// Removes the definition of `kind` named `name` from `g` (one commit): `true`, or `false`
/// when there was none; an error as its diagnostic text.
pub fn remove_definition_in<S: GraphStorage>(
    g: &mut S,
    kind: DefinitionKind,
    name: &str,
) -> Result<bool, SessionError> {
    GraphTraversalSource::new(g)
        .remove_definition(kind, name)
        .map_err(|err| format_diagnostic(&*err))
        .map_err(SessionError::from)
}

/// Removes the definitions of `definitions` from `g` in one commit: how many were removed (a
/// name not stored is skipped); an error as its diagnostic text.
pub fn remove_definitions_in<S: GraphStorage>(
    g: &mut S,
    definitions: &[(DefinitionKind, &str)],
) -> Result<usize, SessionError> {
    GraphTraversalSource::new(g)
        .remove_definitions(definitions)
        .map_err(|err| format_diagnostic(&*err))
        .map_err(SessionError::from)
}

/// Moves the saved query `name` of `g` into `folder` (`None`: the root), one commit; an error
/// as its diagnostic text.
pub fn move_query_in<S: GraphStorage>(
    g: &mut S,
    name: &str,
    folder: Option<&str>,
) -> Result<(), SessionError> {
    GraphTraversalSource::new(g)
        .move_query(name, folder)
        .map_err(|err| format_diagnostic(&*err))
        .map_err(SessionError::from)
}

/// The catalog of `g` as its JSON exchange form (`{"definitions": [..]}`, every kind), with a
/// final line break; the storage's error when it cannot read its catalog.
pub fn catalog_text<S: GraphStorage>(g: &S) -> Result<String, GraphError> {
    let mut text = catalog_to_json(g.definitions()?);
    text.push('\n');
    Ok(text)
}

/// Stores every one of `definitions` in `g` in ONE commit, replacing those of the same kind
/// and name; with `replace` the definitions not among them are dropped first. An error as its
/// diagnostic text.
pub fn load_catalog_in<S: GraphStorage>(
    g: &mut S,
    definitions: Vec<Definition>,
    replace: bool,
) -> Result<(), SessionError> {
    g.transaction(|unit| {
        let stale: Vec<(DefinitionKind, String)> = if replace {
            unit.definitions()?
                .filter(|old| {
                    !definitions
                        .iter()
                        .any(|new| new.kind() == old.kind() && new.name() == old.name())
                })
                .map(|old| (old.kind(), old.name().to_string()))
                .collect()
        } else {
            Vec::new()
        };
        let mut source = GraphTraversalSource::new(&mut *unit);
        for (kind, name) in stale {
            source.remove_definition(kind, &name)?;
        }
        for definition in definitions {
            source.set_definition(definition)?;
        }
        Ok::<(), BoxedTraverserError>(())
    })
    .map_err(|err| format_diagnostic(&*err))
    .map_err(SessionError::from)
}

/// Copies `catalog` into `g` (a graph nobody sees yet, loaded from a file that carries no
/// catalog), in one commit.
pub(crate) fn carry_catalog<S: GraphStorage>(
    g: &mut S,
    catalog: Vec<Definition>,
) -> Result<(), SessionError> {
    if catalog.is_empty() {
        return Ok(());
    }
    g.transaction(|unit| {
        for definition in catalog {
            unit.set_definition(definition)?;
        }
        Ok::<(), GraphError>(())
    })
    .map_err(|err| format_diagnostic(&err))
    .map_err(SessionError::from)
}

/// A client-path answer without `counters` and `commit_seq`, which the former path (the call
/// text through `run_for_api`, the oracle of the differential tests) has no counterpart for;
/// asserts first that they agree with the answer: `commit_seq` is a number exactly when the run
/// `mutated`, `counters` is an object of six counts (all zero when nothing was committed) or
/// `null`, and `null` on a failure. An error's `diagnostic` (the full rendered text of the
/// former path's error map) is taken out too: a problem document carries `detail` and `help`.
#[cfg(test)]
fn without_commit_fields(mut value: Value) -> Value {
    let Some(map) = value.as_object_mut() else {
        return value;
    };
    if let Some(error) = map.get_mut("error").and_then(Value::as_object_mut) {
        error.remove("diagnostic");
    }
    let mutated = map.get("mutated").and_then(Value::as_bool);
    let ok = map.get("ok").and_then(Value::as_bool);
    if let Some(seq) = map.remove("commit_seq") {
        assert_eq!(
            seq.is_u64(),
            mutated == Some(true),
            "commit_seq {seq} vs mutated {mutated:?}"
        );
        assert!(seq.is_u64() || seq.is_null(), "commit_seq {seq}");
    }
    if let Some(counters) = map.remove("counters") {
        if ok == Some(false) {
            assert!(counters.is_null(), "a failure counts nothing: {counters}");
        }
        if let Some(counts) = counters.as_object() {
            assert_eq!(counts.len(), 6, "{counters}");
            assert!(counts.values().all(Value::is_u64), "{counters}");
            if mutated == Some(false) {
                assert!(
                    counts.values().all(|n| n.as_u64() == Some(0)),
                    "nothing committed, nothing counted: {counters}"
                );
            }
        } else {
            assert!(counters.is_null(), "counters {counters}");
        }
    }
    value
}

/// The client path's answers carry the typed value encoding; the differential tests compare
/// them, untyped, with the call text's plain answers.
#[cfg(test)]
use crate::client::untyped_answer;

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;

#[cfg(test)]
#[path = "client_saved_tests.rs"]
mod client_saved_tests;

#[cfg(test)]
#[path = "client_gremlin_tests.rs"]
mod client_gremlin_tests;

#[cfg(test)]
#[path = "client_reader_tests.rs"]
mod client_reader_tests;

#[cfg(test)]
#[path = "client_counters_tests.rs"]
mod client_counters_tests;

#[cfg(test)]
#[path = "client_typed_tests.rs"]
mod client_typed_tests;

#[cfg(test)]
#[path = "client_envelope_tests.rs"]
mod client_envelope_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The `counters` of an answer that committed nothing.
    fn zero_counters() -> Value {
        json!({"vertices_created": 0, "vertices_deleted": 0, "edges_created": 0,
               "edges_deleted": 0, "properties_set": 0, "labels_changed": 0})
    }

    #[test]
    fn call_texts_are_rhai_literals() {
        assert_eq!(
            query_call_text("top", &Value::Null).unwrap(),
            "g.query(\"top\")"
        );
        assert_eq!(
            query_call_text("top", &json!({})).unwrap(),
            "g.query(\"top\")"
        );
        assert_eq!(
            query_call_text(
                "top",
                &json!({"country": "D\"E\\\n", "limit": 5, "ratio": 2.0, "tags": ["a", null], "on": true, "odd key": {"x": 1e300}})
            )
            .unwrap(),
            "g.query(\"top\", #{country: \"D\\\"E\\\\\\n\", limit: 5, \"odd key\": #{x: 1e300}, on: true, ratio: 2.0, tags: [\"a\", ()]})"
        );
        assert!(query_call_text("top", &json!([1])).is_err());
        let mut deep = json!(1);
        for _ in 0..200 {
            deep = json!([deep]);
        }
        assert!(query_call_text("top", &json!({"x": deep})).is_err());
    }

    #[test]
    fn gql_call_texts_keep_parameters_out_of_the_query() {
        assert_eq!(
            gql_call_text("MATCH (p) RETURN p", &Value::Null).unwrap(),
            "g.gql(\"MATCH (p) RETURN p\")"
        );
        assert_eq!(
            gql_call_text(
                "MATCH (p {name: \"x\"})\nWHERE p.age > $min RETURN p",
                &json!({"min": 30, "name": "a\"b"})
            )
            .unwrap(),
            "g.gql(\"MATCH (p {name: \\\"x\\\"})\\nWHERE p.age > $min RETURN p\", #{min: 30, name: \"a\\\"b\"})"
        );
        let err = gql_call_text("MATCH (p) RETURN p", &json!([1])).unwrap_err();
        assert!(
            err.to_string().starts_with("the parameters of a GQL query"),
            "{err}"
        );
    }

    fn modern() -> Session {
        let mut session = Session::new();
        session.load_sample("modern").unwrap();
        session
    }

    fn run(session: &mut Session, script: &str) -> Value {
        serde_json::from_str(&session.execute(script, &crate::RunOptions::default())).unwrap()
    }

    fn older_than() -> Value {
        json!({
            "name": "older_than",
            "folder": "people/age",
            "description": "People older than a given age.",
            "params": [
                {"name": "age", "schema": {"type": "integer", "minimum": 0, "description": "years"}, "default": 30},
                {"name": "label", "schema": {"type": "string", "enum": ["person"]}},
            ],
            "body": "fn older_than(label, age) {\n  g.v().has_label(label).has(\"age\", P.gt(age)).values(\"name\")\n}",
        })
    }

    #[test]
    fn run_saved_query_answers_results_or_the_error_of_the_run() {
        use graphersal::auth::{AccessPolicy, ActionKind, ResourceKind};
        use graphersal::exec::CancelToken;
        let mut s = modern();
        let answer = s.define_query(&json!({
            "name": "add_person",
            "params": [{"name": "name", "schema": {"type": "string"}}],
            "body": "fn add_person(name) { g.add_v(\"person\").property(\"name\", name).values(\"name\") }",
        }));
        assert_eq!(answer["ok"], true, "{answer}");
        let answer = s.define_query(&json!({
            "name": "names",
            "body": "fn names() { g.v().has_label(\"person\").values(\"name\").order() }",
        }));
        assert_eq!(answer["ok"], true, "{answer}");
        let cancel = CancelToken::new();

        // Every result, never cut by a display limit.
        let read = s.run_saved_query(
            "names",
            &Value::Null,
            crate::playground_authorizer(),
            &cancel,
        );
        assert_eq!(
            read,
            json!({"ok": true, "results": ["josh", "marko", "peter", "vadas"], "mutated": false,
                   "changes": {"data": false, "schema": false, "definitions": false},
                   "counters": zero_counters(), "commit_seq": null})
        );
        let added = s.run_saved_query(
            "add_person",
            &json!({"name": "ann"}),
            crate::playground_authorizer(),
            &cancel,
        );
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(added["results"], json!(["ann"]));
        assert_eq!(added["mutated"], true);
        assert_eq!(added["changes"]["data"], true);
        assert_eq!(added["counters"]["vertices_created"], 1, "{added}");
        assert!(added["commit_seq"].is_u64(), "{added}");

        // The authorizer decides: a policy without writes refuses the call before it runs.
        let reading = crate::authorizer_for(false, Some(&AccessPolicy::read_only()));
        let refused = s.run_saved_query("add_person", &json!({"name": "bob"}), reading, &cancel);
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["mutated"], false);
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("Permission denied")),
            "{refused}"
        );
        let writing = AccessPolicy::read_only()
            .allow(ActionKind::Create, ResourceKind::Data)
            .allow(ActionKind::Update, ResourceKind::Data);
        let allowed = s.run_saved_query(
            "add_person",
            &json!({"name": "bob"}),
            crate::authorizer_for(false, Some(&writing)),
            &cancel,
        );
        assert_eq!(allowed["ok"], true, "{allowed}");
        // Read-only on top of a policy denies its writes.
        let refused = s.run_saved_query(
            "add_person",
            &json!({"name": "cy"}),
            crate::authorizer_for(true, Some(&writing)),
            &cancel,
        );
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(
            run(&mut s, "g.v().count().next()")["execution"]["results"][0],
            8
        );

        // Unknown queries, bad arguments, a cancelled token: errors in the answer.
        for (name, params) in [
            ("nope", Value::Null),
            ("add_person", json!({"name": 5})),
            ("add_person", json!([1])),
        ] {
            let failed = s.run_saved_query(name, &params, crate::playground_authorizer(), &cancel);
            assert_eq!(failed["ok"], false, "{name} {params}: {failed}");
            assert!(failed["error"]["message"].is_string(), "{failed}");
            assert_eq!(failed["mutated"], false);
        }
        let cancelled = CancelToken::new();
        cancelled.cancel();
        let stopped = s.run_saved_query(
            "names",
            &Value::Null,
            crate::playground_authorizer(),
            &cancelled,
        );
        assert_eq!(stopped["ok"], false, "{stopped}");
    }

    #[test]
    fn run_gql_answers_results_commits_writes_and_rolls_failures_back() {
        use graphersal::exec::CancelToken;
        let mut s = modern();
        let cancel = CancelToken::new();
        let options = crate::RunOptions::default();
        let unchanged = json!({"data": false, "schema": false, "definitions": false});

        // A read with a parameter: every row as a JSON map, never cut by a display limit.
        let read = s.run_gql(
            "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name",
            &json!({"min": 28}),
            &crate::RunOptions {
                max_rows: Some(1),
                ..crate::RunOptions::default()
            },
            crate::playground_authorizer(),
            &cancel,
        );
        assert_eq!(
            read,
            json!({"ok": true, "results": [{"name": "josh"}, {"name": "marko"}, {"name": "peter"}],
                   "mutated": false, "changes": unchanged, "counters": zero_counters(),
                   "commit_seq": null})
        );

        // A write commits.
        let added = s.run_gql(
            "INSERT (:person {name: $name})",
            &json!({"name": "ann"}),
            &options,
            crate::playground_authorizer(),
            &cancel,
        );
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(added["mutated"], true, "{added}");
        assert_eq!(added["changes"]["data"], true, "{added}");
        assert_eq!(added["counters"]["vertices_created"], 1, "{added}");
        assert_eq!(added["counters"]["properties_set"], 0, "{added}");
        assert!(added["commit_seq"].is_u64(), "{added}");
        assert_eq!(
            run(&mut s, "g.v().count().next()")["execution"]["results"][0],
            7
        );

        // A write the reading authorizer denies, and a run that fails after its write: nothing
        // is kept.
        let denied = s.run_gql(
            "INSERT (:person {name: 'bob'})",
            &Value::Null,
            &options,
            crate::read_only_authorizer(),
            &cancel,
        );
        assert_eq!(denied["ok"], false, "{denied}");
        assert_eq!(denied["mutated"], false, "{denied}");
        let failed = s.run_gql(
            "INSERT (p:person {name: 'cy'}) WITH p RETURN 1 / 0 AS x",
            &Value::Null,
            &options,
            crate::playground_authorizer(),
            &cancel,
        );
        assert_eq!(failed["ok"], false, "{failed}");
        assert_eq!(failed["changes"], unchanged, "{failed}");
        assert_eq!(
            run(&mut s, "g.v().count().next()")["execution"]["results"][0],
            7
        );

        // A syntax error and a missing parameter carry the run's error JSON; parameters that
        // are no object are refused before anything runs.
        let syntax = s.run_gql(
            "MATCH (p RETURN p",
            &Value::Null,
            &options,
            crate::playground_authorizer(),
            &cancel,
        );
        assert!(syntax["error"]["help"].is_string(), "{syntax}");
        let missing = s.run_gql(
            "RETURN $x AS x",
            &json!({}),
            &options,
            crate::playground_authorizer(),
            &cancel,
        );
        assert_eq!(missing["ok"], false, "{missing}");
        let not_an_object = s.run_gql(
            "RETURN 1",
            &json!([1]),
            &options,
            crate::playground_authorizer(),
            &cancel,
        );
        assert_eq!(not_an_object["ok"], false, "{not_an_object}");
        assert_eq!(not_an_object["mutated"], false);

        // `profile` adds the metrics.
        let profile = crate::RunOptions {
            profile: true,
            ..crate::RunOptions::default()
        };
        let profiled = s.run_gql(
            "MATCH (p:person) RETURN p.name",
            &Value::Null,
            &profile,
            crate::playground_authorizer(),
            &cancel,
        );
        assert!(profiled["profile"]["metrics"].is_array(), "{profiled}");
        assert!(read.get("profile").is_none());
    }

    #[test]
    fn authorizer_for_keeps_the_playground_authorizers_without_a_policy() {
        use graphersal::auth::{AccessPolicy, ActionKind, ResourceKind};
        let mut s = modern();
        let cancel = graphersal::exec::CancelToken::new();
        let answer = s.define_query(&json!({
            "name": "add_x",
            "body": "fn add_x() { g.add_v(\"x\").count() }",
        }));
        assert_eq!(answer["ok"], true, "{answer}");
        let read_only = s.run_saved_query(
            "add_x",
            &Value::Null,
            crate::authorizer_for(true, None),
            &cancel,
        );
        assert_eq!(read_only["ok"], false, "{read_only}");
        let playground = s.run_saved_query(
            "add_x",
            &Value::Null,
            crate::authorizer_for(false, None),
            &cancel,
        );
        assert_eq!(playground["ok"], true, "{playground}");
        // A policy is used as given.
        let policy = AccessPolicy::allow_all().deny(ActionKind::Create, ResourceKind::Data);
        let denied = s.run_saved_query(
            "add_x",
            &Value::Null,
            crate::authorizer_for(false, Some(&policy)),
            &cancel,
        );
        assert_eq!(denied["ok"], false, "{denied}");
    }

    #[test]
    fn a_query_that_writes_is_listed_with_its_effects_and_previewed() {
        let mut s = modern();
        let answer = s.define_query(&json!({
            "name": "add_person",
            "params": [{"name": "name", "schema": {"type": "string"}}],
            "body": "fn add_person(name) { g.add_v(\"person\").property(\"name\", name).next() }",
        }));
        assert_eq!(answer["ok"], true, "{answer}");
        let entry = s.get_query("add_person").unwrap();
        assert_eq!(entry["dialect"], "graphersal-rhai/2");
        assert_eq!(entry["writes"], true);
        assert_eq!(
            entry["effects"][0],
            json!({"action": "Create", "element": "vertex", "label": "person",
                   "text": "Create Data(vertex \"person\")"})
        );
        assert_eq!(entry["denied_writes"], json!([]));
        assert_eq!(s.list_queries(None).unwrap()[0]["writes"], true);
        // The preview runs the call as a dry run: nothing stays.
        let preview = s.preview_query("add_person", &json!({"name": "ann"}));
        assert_eq!(preview["ok"], true, "{preview}");
        assert_eq!(preview["changes"]["vertices_added"], 1);
        assert_eq!(preview["changes"]["properties_set"], 0);
        assert_eq!(
            run(&mut s, "g.v().count().next()")["execution"]["results"][0],
            6
        );
        let failed = s.preview_query("add_person", &json!({"name": 5}));
        assert_eq!(failed["ok"], false);
        assert!(
            failed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid argument 'name'"),
            "{failed}"
        );
        // Saved again without writes: the read-only dialect.
        let answer = s.define_query(&json!({
            "name": "add_person", "replaces": "add_person",
            "params": [{"name": "name", "schema": {"type": "string"}}],
            "body": "fn add_person(name) { g.v().has(\"name\", name).count() }",
        }));
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(
            s.get_query("add_person").unwrap()["dialect"],
            "graphersal-rhai/1"
        );
        assert_eq!(s.get_query("add_person").unwrap()["writes"], false);
        // A body that writes the schema is refused at its field.
        let refused = s.define_query(&json!({"name": "s", "body": "fn s() { g.set_schema(#{}) }"}));
        assert_eq!(refused["errors"][0]["field"], "body");
        assert!(
            refused["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("it changes the schema"),
            "{refused}"
        );
    }

    #[test]
    fn a_query_written_in_gql_is_defined_listed_and_run() {
        let mut s = modern();
        let answer = s.define_query(&json!({
            "name": "older",
            "language": "gql",
            "params": [{"name": "min", "schema": {"type": "integer"}, "default": 30}],
            "body": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name",
        }));
        assert_eq!(answer["ok"], true, "{answer}");
        let entry = &answer["query"];
        assert_eq!(entry["language"], "gql");
        assert_eq!(entry["dialect"], "graphersal-gql/1");
        assert_eq!(entry["writes"], false);
        assert!(
            entry["body"]
                .as_str()
                .unwrap()
                .starts_with("MATCH (p:person)")
        );
        let listed = &s.list_queries(None).unwrap()[0];
        assert_eq!(listed["language"], "gql");
        assert_eq!(listed["dialect"], "graphersal-gql/1");
        assert!(listed.get("body").is_none());

        let text = query_call_text("older", &json!({"min": 29})).unwrap();
        let r = run(&mut s, &format!("{text}.to_list()"));
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(
            r["execution"]["results"],
            json!([{"name": "josh"}, {"name": "peter"}])
        );

        // A GQL query that writes: the writing dialect and its effects, previewed as a dry run.
        let answer = s.define_query(&json!({
            "name": "add_person",
            "language": "gql",
            "params": [{"name": "name", "schema": {"type": "string"}}],
            "body": "INSERT (:person {name: $name})",
        }));
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["query"]["dialect"], "graphersal-gql/2");
        assert_eq!(answer["query"]["writes"], true);
        assert_eq!(
            answer["query"]["effects"][0]["text"],
            "Create Data(vertex \"person\")"
        );
        let preview = s.preview_query("add_person", &json!({"name": "ann"}));
        assert_eq!(preview["changes"]["vertices_added"], 1, "{preview}");
        // A Rhai query keeps its language.
        assert_eq!(s.define_query(&older_than())["query"]["language"], "rhai");

        // Refused: a parameter the query does not declare, one it never reads, a GQL error,
        // an unknown language.
        let refused = s.define_query(&json!({
            "name": "q", "language": "gql", "body": "MATCH (p) WHERE p.age > $min RETURN p",
        }));
        assert_eq!(refused["errors"][0]["field"], "body", "{refused}");
        assert!(
            refused["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("$min"),
            "{refused}"
        );
        let refused = s.define_query(&json!({
            "name": "q", "language": "gql", "body": "MATCH (p) RETURN p",
            "params": [{"name": "min", "schema": {"type": "integer"}}],
        }));
        assert!(
            refused["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("'min'"),
            "{refused}"
        );
        let refused = s.define_query(&json!({
            "name": "q", "language": "gql", "body": "MATCH (p RETURN p",
        }));
        assert_eq!(refused["errors"][0]["field"], "body", "{refused}");
        let refused = s.define_query(&json!({
            "name": "q", "language": "cypher", "body": "MATCH (p) RETURN p",
        }));
        assert_eq!(refused["errors"][0]["field"], "language", "{refused}");
        assert_eq!(s.query_count().unwrap(), 3);
    }

    #[test]
    fn define_list_get_run_rename_and_drop() {
        let mut s = modern();
        let answer = s.define_query(&older_than());
        assert_eq!(answer["ok"], true, "{answer}");
        // Stored in the signature's order, not the declared one.
        let entry = &answer["query"];
        assert_eq!(entry["params"][0]["name"], "label");
        assert_eq!(entry["params"][0]["required"], true);
        assert_eq!(entry["params"][1]["default"], 30);
        assert_eq!(entry["params"][1]["description"], "years");
        assert_eq!(entry["status"], "ok");
        assert!(entry["body"].as_str().unwrap().starts_with("fn older_than"));
        assert_eq!(s.info().unwrap()["saved_queries"], 1);

        let list = s.list_queries(None).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert!(list[0].get("body").is_none());
        assert_eq!(
            s.list_queries(Some("people"))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.list_queries(Some("peop"))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // The call text runs the query.
        let text = query_call_text("older_than", &json!({"label": "person"})).unwrap();
        let r = run(&mut s, &format!("{text}.to_list()"));
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["execution"]["results"], json!(["josh", "peter"]));
        // A violated constraint is the engine's error.
        let text = query_call_text("older_than", &json!({"label": "person", "age": -1})).unwrap();
        let r = run(&mut s, &text);
        assert_eq!(r["ok"], false);

        // New with a taken name: refused at the name.
        let again = s.define_query(&older_than());
        assert_eq!(again["ok"], false);
        assert_eq!(again["errors"][0]["field"], "name");
        // An edit in place.
        let mut edit = older_than();
        edit["replaces"] = json!("older_than");
        edit["description"] = json!("changed");
        assert_eq!(s.define_query(&edit)["query"]["description"], "changed");
        // A rename: new name stored, the old one dropped, one commit.
        let before = s.graph().last_commit_seq().unwrap();
        let mut renamed = older_than();
        renamed["name"] = json!("elders");
        renamed["body"] =
            json!("fn elders(label, age) { g.v().has_label(label).has(\"age\", P.gt(age)) }");
        renamed["replaces"] = json!("older_than");
        assert_eq!(s.define_query(&renamed)["ok"], true);
        assert_eq!(s.graph().last_commit_seq().unwrap(), before + 1);
        assert!(s.get_query("older_than").unwrap().is_null());
        assert_eq!(s.get_query("elders").unwrap()["name"], "elders");

        assert_eq!(
            s.move_query("elders", Some("archive")).unwrap()["folder"],
            "archive"
        );
        assert_eq!(
            s.move_query("elders", Some("")).unwrap()["folder"],
            Value::Null
        );
        assert!(s.drop_query("elders").unwrap());
        assert!(!s.drop_query("elders").unwrap());
        assert_eq!(s.query_count().unwrap(), 0);
    }

    #[test]
    fn a_refused_definition_names_its_fields() {
        let mut s = modern();
        let bad = json!({
            "name": "fn",
            "folder": "/bad/",
            "params": [
                {"name": "g", "schema": {"type": "integer"}},
                {"name": "limit", "schema": {"type": "integer", "minimum": 1}, "default": 0},
                {"name": "x", "schema": {"type": "integr"}},
            ],
            "body": "fn x() {}",
        });
        let answer = s.define_query(&bad);
        assert_eq!(answer["ok"], false);
        let fields: Vec<&str> = answer["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["field"].as_str().unwrap())
            .collect();
        assert!(fields.contains(&"name"), "{fields:?}");
        assert!(fields.contains(&"folder"), "{fields:?}");
        assert!(fields.contains(&"params.limit"), "{fields:?}");
        assert!(fields.contains(&"params.x"), "{fields:?}");
        assert!(answer["errors"][0]["help"].is_string());

        // The body is checked once the fields are valid.
        let answer = s.define_query(&json!({
            "name": "q", "params": [{"name": "a", "schema": {"type": "integer"}}],
            "body": "fn q(b) { b }",
        }));
        assert_eq!(answer["errors"][0]["field"], "body", "{answer}");
        let answer = s.define_query(&json!({"name": "q", "body": "fn q( {"}));
        assert_eq!(answer["errors"][0]["field"], "body");
        let answer = s.define_query(&json!({"name": "q", "body": "", "oops": 1}));
        assert_eq!(answer["errors"][0]["field"], "general");
        assert_eq!(s.query_count().unwrap(), 0);
    }

    #[test]
    fn a_catalog_file_round_trips_and_survives_a_graph_file_load() {
        let mut s = modern();
        assert_eq!(s.define_query(&older_than())["ok"], true);
        let file = s.save_catalog_text().unwrap();
        assert!(file.contains("\"older_than\""));

        // A run that defines a query reports the catalog change.
        let r = run(
            &mut s,
            "g.define_query(#{name: \"n\", body: \"fn n() { g.v().count() }\"})",
        );
        assert_eq!(r["changes"]["definitions"], true, "{r}");
        assert_eq!(r["changes"]["data"], false);

        // Load into a fresh graph: merge, then replace.
        let mut other = modern();
        assert_eq!(
            other.define_query(&json!({"name": "mine", "body": "fn mine() { 1 }"}))["ok"],
            true
        );
        let loaded = other.load_catalog(&file, false).unwrap();
        assert_eq!(loaded["loaded"], 1);
        assert_eq!(other.query_count().unwrap(), 2);
        other.load_catalog(&file, true).unwrap();
        assert_eq!(other.query_count().unwrap(), 1);
        assert!(other.load_catalog("{\"definitions\": 3}", false).is_err());

        // A graph file carries no catalog: the session keeps it across the load.
        let saved = other.save_graphson().unwrap();
        other
            .load_graphson(saved["text"].as_str().unwrap().as_bytes(), "g.json", None)
            .unwrap();
        assert_eq!(other.query_count().unwrap(), 1);
        // A sample starts without one.
        other.load_sample("modern").unwrap();
        assert_eq!(other.query_count().unwrap(), 0);
    }

    #[test]
    fn a_catalog_file_round_trips_property_indexes() {
        let mut s = modern();
        let r = run(&mut s, "g.create_index(#{label: \"person\", key: \"age\"})");
        assert_eq!(r["changes"]["definitions"], true, "{r}");
        let file = s.save_catalog_text().unwrap();
        assert!(file.contains("\"kind\":\"property_index\""), "{file}");

        let mut other = modern();
        let loaded = other.load_catalog(&file, true).unwrap();
        assert_eq!(loaded["loaded"], 1);
        assert_eq!(other.save_catalog_text().unwrap(), file);
        // The loaded definition is served: the profile shows the index.
        let r = run(
            &mut other,
            "g.v().has_label(\"person\").has(\"age\", P.gt(30)).profile().to_string()",
        );
        assert!(r.to_string().contains("[index: vertex person.age]"), "{r}");
    }

    #[test]
    fn folders_match_by_segment() {
        assert!(in_folder(Some("reports/sales"), "reports"));
        assert!(in_folder(Some("reports"), "reports"));
        assert!(!in_folder(Some("reports2"), "reports"));
        assert!(!in_folder(None, "reports"));
        assert!(in_folder(None, ""));
    }

    /// The modern graph twice: as a `TraversalGraph` and wrapped in the `Forwarding` storage
    /// (not `TraversalGraph`, own handle types), for the generic-helper comparisons.
    fn modern_pair() -> (
        TraversalGraph,
        graphersal_storage_tests::forwarding::Forwarding,
    ) {
        (
            TraversalGraph::tinkerpop_modern(),
            graphersal_storage_tests::forwarding::Forwarding::new(
                TraversalGraph::tinkerpop_modern(),
            ),
        )
    }

    #[test]
    fn the_catalog_on_a_foreign_storage_equals_that_of_a_traversal_graph() {
        let (mut tg, mut fw) = modern_pair();
        let query = |source: &str| {
            Definition::query("older", QueryDefinition::new(source).with_folder("reports"))
        };
        for g in [&mut tg as &mut dyn FnMutStore, &mut fw] {
            g.store(query("fn older() { g.v().count() }"), false, None)
                .unwrap();
            // A new query of an existing name is refused, an edit replaces it.
            assert_eq!(
                g.store(query("fn older() { 1 }"), false, None).unwrap_err()[0].field,
                "name"
            );
            g.store(query("fn older() { 2 }"), true, None).unwrap();
        }
        assert_eq!(
            queries_in(&tg, Some("reports")).unwrap(),
            queries_in(&fw, Some("reports")).unwrap()
        );
        assert_eq!(queries_in(&fw, Some("other")).unwrap().len(), 0);
        assert_eq!(
            query_in(&tg, "older").unwrap(),
            query_in(&fw, "older").unwrap()
        );
        assert_eq!(count_kind(&fw, DefinitionKind::QUERY).unwrap(), 1);
        move_query_in(&mut tg, "older", None).unwrap();
        move_query_in(&mut fw, "older", None).unwrap();
        let text = catalog_text(&tg).unwrap();
        assert_eq!(text, catalog_text(&fw).unwrap());
        assert!(remove_definition_in(&mut fw, DefinitionKind::QUERY, "older").unwrap());
        assert_eq!(count_kind(&fw, DefinitionKind::QUERY).unwrap(), 0);
        let definitions = catalog_from_json(&text).unwrap();
        load_catalog_in(&mut fw, definitions.clone(), true).unwrap();
        assert_eq!(catalog_text(&fw).unwrap(), text);
        let mut empty = graphersal_storage_tests::forwarding::Forwarding::default();
        carry_catalog(&mut empty, definitions).unwrap();
        assert_eq!(catalog_text(&empty).unwrap(), text);
    }

    /// `store_query` on either storage, behind one object-safe call for the loop above.
    trait FnMutStore {
        fn store(
            &mut self,
            definition: Definition,
            is_edit: bool,
            replaces: Option<&str>,
        ) -> Result<(), Vec<FieldError>>;
    }

    impl<S: GraphStorage> FnMutStore for S {
        fn store(
            &mut self,
            definition: Definition,
            is_edit: bool,
            replaces: Option<&str>,
        ) -> Result<(), Vec<FieldError>> {
            store_query(self, definition, is_edit, replaces)
        }
    }
}

/// The revision of the saved query `name` with the definition `query`.
fn query_revision(name: &str, query: &QueryDefinition) -> String {
    Definition::query(name, query.clone()).revision()
}
