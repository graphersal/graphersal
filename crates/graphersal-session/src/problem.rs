//! THE error code table of the HTTP API and its answer form, the problem document of RFC 9457
//! (`application/problem+json`).
//!
//! Every error answer of a host built on this crate (graphersal-serve's playground/HTTP API, a
//! server on top of it) is one [`Problem`]: a [`ProblemCode`] (number, name, stable title, HTTP
//! status, whether a retry can help, the `type` URI of its documentation) plus what this
//! occurrence says (`detail`), where it happened (`instance`), how to fix it (`help`, free text
//! that improves over time) and structured data (`details`). The JSON form:
//!
//! ```json
//! {"type": "https://graphersal.dev/http/errors.html#1001", "title": "Syntax error",
//!  "status": 400, "detail": "...", "instance": "...", "code": 1001, "retryable": false,
//!  "help": "...", "details": {...}}
//! ```
//!
//! **One table** ([`ProblemCode::all`], constants in [`codes`]): the numbers of the engine's own
//! errors are those of [`graphersal::error::ErrorCode`] (a test checks every engine code is
//! here with the same name), the protocol, security and state codes only the HTTP layer raises
//! are added here. The book page `book/src/http/errors.md` is generated from it
//! (`GRAPHERSAL_UPDATE_BOOK=1 cargo test -p graphersal-session --lib problem`; the test fails
//! when the page is stale). Ranges: `0001`-`0999` general/protocol, `1000` validation, `2000`
//! security, `3000` execution, `4000` persistence, `5000` data/schema, `6000` resources/limits,
//! `7000` database state, `8000` transactions and `9000` administration (both reserved). The
//! `x000` code of a group is its generic code (`0001` for the general group). **Hosts** own the
//! sub-ranges `x500`-`x999` of every group and `9500`-`9999`: they define their codes with
//! [`ProblemCode::new`] (and [`ProblemCode::with_docs`] for their own documentation URL); the
//! engine never takes a number there. Codes and titles are a promise: a code keeps its meaning
//! and status, a title changes only in a minor release with a note; new codes may be added at
//! any time.

use graphersal::error::{DiagnosticError, ErrorCode};
use serde_json::Value;

use crate::error::SessionError;

/// The documentation page of the engine's codes; a code's `type` URI is this plus `#<code>`
/// (four digits).
pub const ENGINE_ERRORS_PAGE: &str = "https://graphersal.dev/http/errors.html";

/// The media type of a problem document.
pub const PROBLEM_CONTENT_TYPE: &str = "application/problem+json";

/// One entry of the code table (module docs): number, snake_case name, stable title, HTTP
/// status, whether a retry can help, documentation page. A value type: the engine's entries are
/// the constants of [`codes`]; a host defines its own with [`ProblemCode::new`] in its
/// sub-ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProblemCode {
    code: u16,
    name: &'static str,
    title: &'static str,
    status: u16,
    retryable: bool,
    docs: &'static str,
}

impl ProblemCode {
    /// A code with its `name` (snake_case), its stable `title`, the HTTP `status` it is
    /// answered with and whether a retry can help; documented on [`ENGINE_ERRORS_PAGE`] until
    /// [`Self::with_docs`] names another page. A host's codes take numbers of its own
    /// sub-ranges (`x500`-`x999`, `9500`-`9999`).
    pub const fn new(
        code: u16,
        name: &'static str,
        title: &'static str,
        status: u16,
        retryable: bool,
    ) -> Self {
        ProblemCode {
            code,
            name,
            title,
            status,
            retryable,
            docs: ENGINE_ERRORS_PAGE,
        }
    }

    /// The code documented on `page` (its `type` URI is `page#<code>`).
    pub const fn with_docs(mut self, page: &'static str) -> Self {
        self.docs = page;
        self
    }

    /// The number (`1001`; JSON `code`).
    pub const fn code(&self) -> u16 {
        self.code
    }

    /// The snake_case name (`syntax_error`).
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The stable title (JSON `title`).
    pub const fn title(&self) -> &'static str {
        self.title
    }

    /// The HTTP status every answer of this code has.
    pub const fn status(&self) -> u16 {
        self.status
    }

    /// Whether the same request can succeed later (JSON `retryable`; a `503` also carries
    /// `Retry-After`).
    pub const fn retryable(&self) -> bool {
        self.retryable
    }

    /// The documentation page.
    pub const fn docs(&self) -> &'static str {
        self.docs
    }

    /// The `type` URI: the documentation page and the code's anchor (`...#1001`).
    pub fn type_uri(&self) -> String {
        format!("{}#{:04}", self.docs, self.code)
    }

    /// The engine's code table, in ascending order.
    pub fn all() -> &'static [ProblemCode] {
        codes::ALL
    }

    /// The table's entry of `code`, `None` for a number it does not hold.
    pub fn of(code: u16) -> Option<ProblemCode> {
        codes::ALL
            .binary_search_by_key(&code, |entry| entry.code)
            .ok()
            .map(|at| codes::ALL[at])
    }

    /// The table's entry of an engine error code; a number the table does not hold falls back
    /// to its group's generic code.
    pub fn of_engine(code: ErrorCode) -> ProblemCode {
        Self::of(code.get())
            .or_else(|| Self::of(code.generic().get()))
            .unwrap_or(codes::INTERNAL_ERROR)
    }

    /// The generic code of an HTTP `status`: what [`Problem::with_status`] (and a host's
    /// `HttpError::new(status, ..)`) answers when it names a status instead of a code. A status
    /// the table has no generic code for keeps its status under the general name and title
    /// (`internal_error`): a host defines a code of its own for it.
    pub fn for_status(status: u16) -> ProblemCode {
        let generic = match status {
            400 => codes::INVALID_REQUEST,
            403 => codes::FORBIDDEN,
            404 => codes::NOT_FOUND,
            405 => codes::METHOD_NOT_ALLOWED,
            409 => codes::STATE_CONFLICT,
            412 => codes::REVISION_MISMATCH,
            413 => codes::BODY_TOO_LARGE,
            415 => codes::UNSUPPORTED_MEDIA_TYPE,
            422 => codes::OPERATION_FAILED,
            500 => codes::INTERNAL_ERROR,
            503 => codes::BUSY,
            507 => codes::DISK_FULL,
            _ => {
                let mut code = codes::INTERNAL_ERROR;
                code.status = status;
                return code;
            }
        };
        generic
    }

    /// The four-digit form of the number (`0001`).
    pub fn number_text(&self) -> String {
        format!("{:04}", self.code)
    }
}

macro_rules! code_table {
    ($($(#[$doc:meta])* $name:ident = $code:literal, $snake:literal, $title:literal, $status:literal, $retry:literal;)+) => {
        $($(#[$doc])* pub const $name: ProblemCode = ProblemCode::new($code, $snake, $title, $status, $retry);)+

        /// Every code of the table, in ascending order.
        pub const ALL: &[ProblemCode] = &[$($name),+];
    };
}

/// The engine's code table (module docs), one constant per code.
pub mod codes {
    use super::ProblemCode;

    code_table! {
        /// An unexpected failure; also a status the table has no code for.
        INTERNAL_ERROR = 1, "internal_error", "Internal error", 500, false;
        /// The body is not valid JSON.
        MALFORMED_JSON = 2, "malformed_json", "Malformed JSON body", 400, false;
        /// The body's media type is not accepted (`Content-Type`).
        UNSUPPORTED_MEDIA_TYPE = 3, "unsupported_media_type", "Unsupported media type", 415, false;
        /// The body or its options hold a key the endpoint does not know.
        UNKNOWN_FIELD = 4, "unknown_field", "Unknown field", 400, false;
        /// The body lacks a field, has one of the wrong type, or is not an object; a malformed
        /// request header.
        INVALID_REQUEST_BODY = 5, "invalid_request_body", "Invalid request body", 400, false;
        /// The body is larger than the endpoint accepts.
        BODY_TOO_LARGE = 6, "body_too_large", "Request body too large", 413, false;
        /// No endpoint at this path.
        UNKNOWN_ENDPOINT = 7, "unknown_endpoint", "Unknown endpoint", 404, false;
        /// The endpoint does not answer this method.
        METHOD_NOT_ALLOWED = 8, "method_not_allowed", "Method not allowed", 405, false;
        /// The endpoint is served under another prefix (`/api/v1/` or `/api/ui/`).
        ENDPOINT_MOVED = 9, "endpoint_moved", "Endpoint served at another path", 404, false;
        /// The feature behind the endpoint is switched off (MCP, the run administration).
        FEATURE_OFF = 10, "feature_off", "Feature switched off", 404, false;
        /// A URL query parameter is missing or invalid (`?kind=`, `?format=`, `?commit=`).
        INVALID_QUERY_PARAMETER = 11, "invalid_query_parameter", "Invalid query parameter", 400, false;
        /// Nothing at this path (a static file, a database of the session's registry).
        NOT_FOUND = 12, "not_found", "Not found", 404, false;
        /// A request that cannot be served as asked (the generic validation code).
        INVALID_REQUEST = 1000, "invalid_request", "Invalid request", 400, false;
        /// The query text does not parse (Rhai, GQL; GQL adds `details.gqlstatus`).
        SYNTAX_ERROR = 1001, "syntax_error", "Syntax error", 400, false;
        /// The query calls a function or step the DSL does not have.
        UNKNOWN_FUNCTION = 1002, "unknown_function", "Unknown function", 400, false;
        /// The GQL query parses but means nothing.
        GQL_SEMANTIC_ERROR = 1003, "gql_semantic_error", "Semantic error in the GQL query", 400, false;
        /// A query parameter is invalid (name, reserved name, depth, value).
        INVALID_PARAMETER = 1004, "invalid_parameter", "Invalid parameter", 400, false;
        /// The saved query needs a parameter the call does not give.
        MISSING_PARAMETER = 1005, "missing_parameter", "Missing parameter", 400, false;
        /// The saved query does not declare a parameter the call gives.
        UNKNOWN_PARAMETER = 1006, "unknown_parameter", "Unknown parameter", 400, false;
        /// A parameter value does not fit its declaration.
        INVALID_ARGUMENT = 1007, "invalid_argument", "Invalid argument", 400, false;
        /// No saved query of this name.
        UNKNOWN_SAVED_QUERY = 1010, "unknown_saved_query", "Unknown saved query", 404, false;
        /// The saved query's definition is invalid (`details.errors`: the fields).
        INVALID_SAVED_QUERY = 1011, "invalid_saved_query", "Invalid saved query", 400, false;
        /// No catalog definition (index, job, rule) of this name.
        UNKNOWN_DEFINITION = 1012, "unknown_definition", "Unknown definition", 404, false;
        /// The schema document is not valid.
        INVALID_SCHEMA_DOCUMENT = 1020, "invalid_schema_document", "Invalid schema document", 400, false;
        /// An option is invalid, locked or above its ceiling.
        INVALID_OPTION = 1030, "invalid_option", "Invalid option", 400, false;
        /// A definition has invalid fields (`details.errors`: `[{field, message}]`).
        INVALID_DEFINITION = 1040, "invalid_definition", "Invalid definition", 400, false;
        /// A run id is malformed, or a cancel lacks what identifies its runs.
        INVALID_RUN_ID = 1041, "invalid_run_id", "Invalid run id", 400, false;
        /// The traversal is built wrongly (a misplaced step or modulator, an undeclared label).
        INVALID_TRAVERSAL = 1050, "invalid_traversal", "Invalid traversal", 400, false;
        /// A request refused for a security reason (the generic security code).
        FORBIDDEN = 2000, "forbidden", "Forbidden", 403, false;
        /// The access policy denies the operation.
        PERMISSION_DENIED = 2004, "permission_denied", "Permission denied", 403, false;
        /// The `Host` header names no host this server answers for (DNS rebinding).
        HOST_REJECTED = 2005, "host_rejected", "Host not allowed", 403, false;
        /// The `Origin` header names another site.
        ORIGIN_REJECTED = 2006, "origin_rejected", "Cross-origin request refused", 403, false;
        /// The server does not offer this endpoint or saved query (allow-list mode).
        NOT_OFFERED = 2007, "not_offered", "Not offered by this server", 403, false;
        /// The run administration's token is missing or wrong.
        ADMIN_TOKEN_INVALID = 2008, "admin_token_invalid", "Admin token missing or invalid", 403, false;
        /// A path lies outside the server's file root.
        OUTSIDE_FILE_ROOT = 2009, "outside_file_root", "Path outside the file root", 403, false;
        /// The host marked the request read-only (a read grant) and it would write.
        READ_ONLY_REQUEST = 2010, "read_only_request", "Request may only read", 403, false;
        /// An operation that failed while it ran (the generic execution code).
        OPERATION_FAILED = 3000, "operation_failed", "Operation failed", 422, false;
        /// A value of the wrong type for the operation.
        TYPE_ERROR = 3001, "type_error", "Type error", 422, false;
        /// A property the element does not have.
        PROPERTY_NOT_FOUND = 3002, "property_not_found", "Property not found", 422, false;
        /// A step, construct or operation that is not supported.
        UNSUPPORTED = 3003, "unsupported", "Not supported", 422, false;
        /// A `merge_v` whose vertex cannot be resolved.
        MERGE_VERTEX_UNRESOLVED = 3004, "merge_vertex_unresolved", "Merge vertex unresolved", 422, false;
        /// An invalid merge map or override.
        INVALID_MERGE = 3005, "invalid_merge", "Invalid merge", 422, false;
        /// A vertex or edge that does not exist.
        ELEMENT_NOT_FOUND = 3006, "element_not_found", "Element not found", 422, false;
        /// Overflow, division by zero, a failing `math()` expression.
        ARITHMETIC_ERROR = 3007, "arithmetic_error", "Arithmetic error", 422, false;
        /// An invalid value for the operation (JSON path, pattern, temporal value).
        INVALID_VALUE = 3008, "invalid_value", "Invalid value", 422, false;
        /// The query reached a `fail()` step.
        FAIL_STEP = 3009, "fail_step", "fail() step reached", 422, false;
        /// Any other failure of a script.
        SCRIPT_ERROR = 3010, "script_error", "Script error", 422, false;
        /// An embedding model or embedder failed or is missing.
        EMBEDDER_ERROR = 3011, "embedder_error", "Embedder error", 422, false;
        /// A file a script reads or writes failed.
        FILE_ERROR = 3012, "file_error", "File error", 422, false;
        /// A persistence failure (the generic persistence code).
        PERSISTENCE_FAILED = 4000, "persistence_failed", "Persistence failed", 500, false;
        /// The storage or the file system failed.
        STORAGE_FAILED = 4001, "storage_failed", "Storage failed", 500, false;
        /// The disk is full.
        DISK_FULL = 4002, "disk_full", "Disk full", 507, true;
        /// The store is damaged or in maintenance mode.
        STORE_DAMAGED = 4003, "store_damaged", "Store damaged", 500, false;
        /// A commit could not be made durable (journal, sync).
        COMMIT_FAILED = 4004, "commit_failed", "Commit failed", 500, false;
        /// A rollback failed; the graph is poisoned.
        ROLLBACK_FAILED = 4005, "rollback_failed", "Rollback failed", 500, false;
        /// Another process holds the store's lock.
        STORE_LOCKED = 4006, "store_locked", "Store locked", 409, true;
        /// A format or version this release cannot read or write.
        UNSUPPORTED_FORMAT = 4007, "unsupported_format", "Unsupported format", 500, false;
        /// A backup stopped on damage (of the store or of the copy).
        BACKUP_FAILED = 4008, "backup_failed", "Backup failed", 500, false;
        /// A data integrity conflict (the generic data code).
        DATA_CONFLICT = 5000, "data_conflict", "Data conflict", 409, false;
        /// A write the schema refuses.
        SCHEMA_VIOLATION = 5001, "schema_violation", "Schema violation", 422, false;
        /// The graph's existing data violates the schema (`details.groups`).
        EXISTING_DATA_VIOLATES_SCHEMA = 5002, "existing_data_violates_schema", "Existing data violates the schema", 422, false;
        /// The element was removed in the meantime.
        ELEMENT_REMOVED = 5003, "element_removed", "Element removed", 422, false;
        /// The id is already taken.
        DUPLICATE_ID = 5004, "duplicate_id", "Duplicate id", 409, false;
        /// A unique index already holds the value.
        UNIQUE_VIOLATION = 5005, "unique_violation", "Unique constraint violated", 409, false;
        /// A write of a property a vector rule computes.
        DERIVED_PROPERTY = 5006, "derived_property", "Derived property", 422, false;
        /// An invalid property value, property path or label.
        INVALID_PROPERTY_VALUE = 5007, "invalid_property_value", "Invalid property value", 422, false;
        /// A commit hook vetoed the commit.
        COMMIT_REJECTED = 5008, "commit_rejected", "Commit rejected", 409, false;
        /// `If-Match` names another revision than the current one (`details.revision`, absent when the document does not exist).
        REVISION_MISMATCH = 5009, "revision_mismatch", "Revision mismatch", 412, false;
        /// `If-None-Match: *` and the document exists already.
        ALREADY_EXISTS = 5010, "already_exists", "Already exists", 412, false;
        /// A definition conflicts with another one (or with the data, for a unique index).
        DEFINITION_CONFLICT = 5011, "definition_conflict", "Definition conflict", 409, false;
        /// A vector rule could not fill its property.
        VECTOR_RULE_FAILED = 5012, "vector_rule_failed", "Vector rule failed", 422, false;
        /// A limit was reached (the generic limits code).
        LIMIT_EXCEEDED = 6000, "limit_exceeded", "Limit exceeded", 422, false;
        /// The run was cancelled (Stop, a cancel request, a client that went away).
        CANCELLED = 6001, "cancelled", "Cancelled", 409, false;
        /// The run took longer than its time budget.
        TIMEOUT = 6002, "timeout", "Timeout", 422, false;
        /// The memory budget was exceeded.
        MEMORY_BUDGET = 6003, "memory_budget", "Memory budget exceeded", 422, false;
        /// A script or traversal limit was reached (operations, sizes, depth, repeats).
        SCRIPT_LIMIT = 6004, "script_limit", "Script limit reached", 422, false;
        /// The result is larger than the request's or the host's limit.
        RESULT_TOO_LARGE = 6005, "result_too_large", "Result too large", 422, false;
        /// The host's job queue cannot take the request now (`Retry-After`).
        BUSY = 6006, "busy", "Busy", 503, true;
        /// Too many definitions of one kind.
        TOO_MANY_DEFINITIONS = 6007, "too_many_definitions", "Too many definitions", 422, false;
        /// The server's connection limit is reached (`Retry-After`).
        TOO_MANY_CONNECTIONS = 6008, "too_many_connections", "Too many connections", 503, true;
        /// An operation the database's state does not allow (the generic state code).
        STATE_CONFLICT = 7000, "state_conflict", "State conflict", 409, false;
        /// The database is still loading (`Retry-After`).
        LOADING = 7002, "loading", "Loading", 503, true;
        /// The database is read-only (its mode, a read-only store, a backup).
        READ_ONLY = 7003, "read_only", "Database is read-only", 409, false;
        /// The server is stopping (`Retry-After`).
        STOPPING = 7004, "stopping", "Stopping", 503, true;
        /// The graph has no source file to save to.
        NOT_SAVEABLE = 7006, "not_saveable", "Nothing to save to", 409, false;
        /// An operation running now conflicts (a backup, a job, a prune).
        OPERATION_RUNNING = 7007, "operation_running", "Operation running", 409, true;
        /// The endpoint needs a store and the graph is not served from one.
        NO_STORE = 7008, "no_store", "No store", 409, false;
        /// A run with this run id is in flight already.
        RUN_ID_IN_USE = 7009, "run_id_in_use", "Run id in use", 409, false;
    }
}

/// One error answer (module docs): a code and what this occurrence says. Build it with
/// [`Problem::new`] and the `with_*` methods; write it with [`Problem::to_json_text`] (the JSON
/// text, keys in the RFC's order) or [`Problem::to_value`]. Hosts answer it with
/// `application/problem+json` and the code's status ([`PROBLEM_CONTENT_TYPE`]), a `503` with
/// `Retry-After`.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    code: ProblemCode,
    detail: String,
    instance: Option<String>,
    help: Option<String>,
    details: Option<Value>,
    /// Extension members beyond `help` and `details` (RFC 9457 section 3.2), in the order added.
    extensions: Vec<(String, Value)>,
}

/// The members a problem writes itself: an extension of one of these names is not written.
const PROBLEM_MEMBERS: [&str; 9] = [
    "type",
    "title",
    "status",
    "detail",
    "instance",
    "code",
    "retryable",
    "help",
    "details",
];

impl Problem {
    /// A problem of `code` with `detail`, what this occurrence says.
    pub fn new(code: ProblemCode, detail: impl Into<String>) -> Self {
        Problem {
            code,
            detail: detail.into(),
            instance: None,
            help: None,
            details: None,
            extensions: Vec::new(),
        }
    }

    /// A problem of the generic code of `status` ([`ProblemCode::for_status`]): for hosts that
    /// name a status, not yet a code.
    pub fn with_status(status: u16, detail: impl Into<String>) -> Self {
        Self::new(ProblemCode::for_status(status), detail)
    }

    /// A problem of an engine error code ([`ProblemCode::of_engine`]).
    pub fn engine(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self::new(ProblemCode::of_engine(code), detail)
    }

    /// The problem of a rendered engine diagnostic (`Error: ...`, then `Help: ...` with its
    /// continuation lines): `detail` the message line(s), `help` the help.
    pub fn of_diagnostic(code: ProblemCode, diagnostic: &str) -> Self {
        let (detail, help) = split_diagnostic(diagnostic);
        let mut problem = Self::new(code, detail);
        problem.help = help;
        problem
    }

    /// The problem of an engine error: its code, its message and its help.
    pub fn of_error<E: DiagnosticError + ?Sized>(code: ErrorCode, err: &E) -> Self {
        let mut problem = Self::engine(code, err.to_string());
        problem.help = err.help();
        problem
    }

    /// The problem with its `instance` (a URI naming this occurrence, such as a run).
    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = Some(instance.into());
        self
    }

    /// The problem with its `help` (how to fix it).
    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        let help = help.into();
        self.help = (!help.is_empty()).then_some(help);
        self
    }

    /// The problem with its structured `details` (an object, the code's documented keys).
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// The problem with one more key of `details` (an object is started when there is none).
    pub fn with_detail_field(mut self, key: &str, value: Value) -> Self {
        match &mut self.details {
            Some(Value::Object(map)) => {
                map.insert(key.to_string(), value);
            }
            _ => {
                let mut map = serde_json::Map::new();
                map.insert(key.to_string(), value);
                self.details = Some(Value::Object(map));
            }
        }
        self
    }

    /// The problem with one more extension member `name` (RFC 9457 section 3.2) written after
    /// `details`: the partial `profile` of a failed query run, what a run that failed still
    /// committed. A member of the same name replaces the earlier one; the names the problem
    /// writes itself (`type`, `title`, `status`, `detail`, `instance`, `code`, `retryable`,
    /// `help`, `details`) are never written as extensions.
    pub fn with_extension(mut self, name: &str, value: Value) -> Self {
        if PROBLEM_MEMBERS.contains(&name) {
            return self;
        }
        match self.extensions.iter_mut().find(|(key, _)| key == name) {
            Some(entry) => entry.1 = value,
            None => self.extensions.push((name.to_string(), value)),
        }
        self
    }

    /// The extension member `name` ([`Self::with_extension`]), if any.
    pub fn extension(&self, name: &str) -> Option<&Value> {
        self.extensions
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    /// The field errors of a refused definition (`details.errors`: `[{field, message}]`, the
    /// form of `queries/define`, `jobs/define`, `indexes/create`, `compression/define`): a
    /// problem of `code` whose `detail` joins the messages.
    pub fn field_errors(code: ProblemCode, errors: Value) -> Self {
        let detail = errors
            .as_array()
            .map(|errors| {
                errors
                    .iter()
                    .map(
                        |error| match (error["field"].as_str(), error["message"].as_str()) {
                            (Some(field), Some(message)) if !field.is_empty() => {
                                format!("{field}: {message}")
                            }
                            (_, Some(message)) => message.to_string(),
                            _ => error.to_string(),
                        },
                    )
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .filter(|detail| !detail.is_empty())
            .unwrap_or_else(|| code.title().to_string());
        Self::new(code, detail).with_detail_field("errors", errors)
    }

    /// The code.
    pub fn code(&self) -> ProblemCode {
        self.code
    }

    /// The HTTP status (the code's).
    pub fn status(&self) -> u16 {
        self.code.status
    }

    /// What this occurrence says.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// The instance, if any.
    pub fn instance(&self) -> Option<&str> {
        self.instance.as_deref()
    }

    /// The help, if any.
    pub fn help(&self) -> Option<&str> {
        self.help.as_deref()
    }

    /// The structured details, if any.
    pub fn details(&self) -> Option<&Value> {
        self.details.as_ref()
    }

    /// The JSON text: `{type, title, status, detail, instance?, code, retryable, help?,
    /// details?}` in this order, then the extension members ([`Self::with_extension`]).
    pub fn to_json_text(&self) -> String {
        let string = |text: &str| Value::String(text.to_string()).to_string();
        let mut out = String::with_capacity(160 + self.detail.len());
        out.push_str("{\"type\":");
        out.push_str(&string(&self.code.type_uri()));
        out.push_str(",\"title\":");
        out.push_str(&string(self.code.title));
        out.push_str(&format!(",\"status\":{}", self.code.status));
        out.push_str(",\"detail\":");
        out.push_str(&string(&self.detail));
        if let Some(instance) = &self.instance {
            out.push_str(",\"instance\":");
            out.push_str(&string(instance));
        }
        out.push_str(&format!(
            ",\"code\":{},\"retryable\":{}",
            self.code.code, self.code.retryable
        ));
        if let Some(help) = &self.help {
            out.push_str(",\"help\":");
            out.push_str(&string(help));
        }
        if let Some(details) = &self.details {
            out.push_str(",\"details\":");
            out.push_str(&details.to_string());
        }
        for (name, value) in &self.extensions {
            out.push(',');
            out.push_str(&string(name));
            out.push(':');
            out.push_str(&value.to_string());
        }
        out.push('}');
        out
    }

    /// The JSON value (key order of a `serde_json` map).
    pub fn to_value(&self) -> Value {
        serde_json::from_str(&self.to_json_text()).unwrap_or(Value::Null)
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Problem {}

/// A session error with its class: a graph or Store error its own code, a request the session
/// cannot serve [`codes::INVALID_REQUEST`], an engine diagnostic with a known code that code,
/// else [`codes::OPERATION_FAILED`]; `detail` and `help` split from the text.
impl From<&SessionError> for Problem {
    fn from(err: &SessionError) -> Self {
        match err {
            SessionError::Graph(err) => Problem::of_error(err.code(), &**err),
            SessionError::Persist(err) => Problem::of_error(err.code(), &**err),
            SessionError::RevisionMismatch { current, text } => {
                let problem = Problem::new(codes::REVISION_MISMATCH, text.clone());
                match current {
                    Some(revision) => {
                        problem.with_details(serde_json::json!({ "revision": revision }))
                    }
                    None => problem,
                }
            }
            other => {
                Problem::of_diagnostic(ProblemCode::of_engine(other.code()), &other.to_string())
            }
        }
    }
}

/// A graph error: its code, message and help.
impl From<graphersal::error::GraphError> for Problem {
    fn from(err: graphersal::error::GraphError) -> Self {
        Problem::of_error(err.code(), &err)
    }
}

/// A Store error: its code, message and help.
impl From<graphersal::persist::PersistError> for Problem {
    fn from(err: graphersal::persist::PersistError) -> Self {
        Problem::of_error(err.code(), &err)
    }
}

/// An engine error: its code, message and help.
impl From<graphersal::TraverserError> for Problem {
    fn from(err: graphersal::TraverserError) -> Self {
        Problem::of_error(err.code(), &err)
    }
}

impl From<SessionError> for Problem {
    fn from(err: SessionError) -> Self {
        Problem::from(&err)
    }
}

/// An engine diagnostic without a class: [`codes::OPERATION_FAILED`].
impl From<String> for Problem {
    fn from(text: String) -> Self {
        Problem::of_diagnostic(codes::OPERATION_FAILED, &text)
    }
}

/// An engine diagnostic without a class: [`codes::OPERATION_FAILED`].
impl From<&str> for Problem {
    fn from(text: &str) -> Self {
        Problem::of_diagnostic(codes::OPERATION_FAILED, text)
    }
}

/// A refused Store menu operation: its code, its message (help split off), its structured data
/// as `details`.
impl From<crate::store::StoreError> for Problem {
    fn from(err: crate::store::StoreError) -> Self {
        let mut problem = Problem::of_diagnostic(ProblemCode::of_engine(err.code), &err.message);
        if let Some(data) = err.data {
            problem.details = Some(data);
        }
        problem
    }
}

/// The problem of an in-band failure answer of a JSON wire method (`{ok: false, error |
/// errors, code?}`): `errors` (field errors) a [`Problem::field_errors`] of `code` (default
/// [`codes::INVALID_DEFINITION`]), `error` (a text, or an error map `{message, help?, code?}`)
/// a problem of its `code` (default [`codes::OPERATION_FAILED`]). `None` for an answer that is
/// no failure (`ok` is not `false`).
pub fn of_failure_answer(answer: &Value) -> Option<Problem> {
    if answer.get("ok") != Some(&Value::Bool(false)) {
        return None;
    }
    let code_of = |value: &Value| {
        value
            .get("code")
            .and_then(Value::as_u64)
            .and_then(|code| u16::try_from(code).ok())
            .map(|code| ProblemCode::of_engine(ErrorCode::new(code)))
    };
    if let Some(errors) = answer.get("errors").filter(|errors| errors.is_array()) {
        let code = code_of(answer).unwrap_or(codes::INVALID_DEFINITION);
        return Some(Problem::field_errors(code, errors.clone()));
    }
    let error = answer.get("error").unwrap_or(&Value::Null);
    let problem = match error {
        Value::Object(_) => {
            let code = code_of(error)
                .or_else(|| code_of(answer))
                .unwrap_or(codes::OPERATION_FAILED);
            let detail = error["message"].as_str().unwrap_or(code.title());
            let mut problem = Problem::new(code, detail);
            if let Some(help) = error["help"].as_str() {
                problem = problem.with_help(help);
            }
            problem
        }
        Value::String(text) => {
            Problem::of_diagnostic(code_of(answer).unwrap_or(codes::OPERATION_FAILED), text)
        }
        _ => Problem::new(
            code_of(answer).unwrap_or(codes::OPERATION_FAILED),
            codes::OPERATION_FAILED.title(),
        ),
    };
    Some(problem)
}

/// The in-band failure answer of a JSON wire method with its code: `{ok: false, error: text,
/// code}` ([`of_failure_answer`] turns it into the problem a host answers).
pub fn failure(code: impl Into<ErrorCode>, text: impl Into<String>) -> Value {
    serde_json::json!({"ok": false, "error": text.into(), "code": code.into().get()})
}

/// The number of a table entry as an engine [`ErrorCode`] (the code a [`SessionError::Coded`]
/// or an in-band [`failure`] carries).
impl From<ProblemCode> for ErrorCode {
    fn from(code: ProblemCode) -> Self {
        ErrorCode::new(code.code)
    }
}

/// [`failure`] of a session error: its text and its code.
pub fn failure_of(err: &SessionError) -> Value {
    failure(err.code(), err.to_string())
}

/// Splits a rendered diagnostic into its message (the `Error: ` prefix of the first line
/// dropped) and its help (`Help: ` and the continuation lines indented by six spaces).
pub fn split_diagnostic(diagnostic: &str) -> (String, Option<String>) {
    let (head, help) = match diagnostic.find("\nHelp: ") {
        Some(idx) => {
            let help = diagnostic[idx + 1..]
                .lines()
                .enumerate()
                .map(|(i, line)| {
                    if i == 0 {
                        line.trim_start_matches("Help: ")
                    } else {
                        line.strip_prefix("      ").unwrap_or(line)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            (&diagnostic[..idx], Some(help))
        }
        None => (diagnostic, None),
    };
    let head = head.trim_start();
    let detail = head.strip_prefix("Error: ").unwrap_or(head).to_string();
    (detail, help)
}

/// The Markdown of the book page `book/src/http/errors.md`, generated from the table.
pub fn book_page() -> String {
    let mut out = String::from(
        "# HTTP API Errors\n\n\
         <!-- Generated from crates/graphersal-session/src/problem.rs: do not edit by hand. \
         Regenerate with GRAPHERSAL_UPDATE_BOOK=1 cargo test -p graphersal-session --lib problem -->\n\n\
         Every error answer of the HTTP API (the dev server, `graphersal --server`, and every host \
         built on its engine) is a problem document of [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) \
         with the media type `application/problem+json`:\n\n\
         ```json\n\
         {\"type\": \"https://graphersal.dev/http/errors.html#1001\", \"title\": \"Syntax error\", \
         \"status\": 400,\n \"detail\": \"GQL syntax error at line 1, column 1: unexpected `RETRUN`\", \
         \"code\": 1001,\n \"retryable\": false, \"help\": \"...\"}\n\
         ```\n\n\
         | Key | Meaning |\n|---|---|\n\
         | `type` | this page and the code's anchor |\n\
         | `title` | the code's title: stable, a promise like the code (changed only in a minor release, with a note) |\n\
         | `status` | the HTTP status; every answer of a code has the same status |\n\
         | `detail` | what went wrong in this occurrence (free text) |\n\
         | `instance` | the occurrence, where known (a run) |\n\
         | `code` | the number below: test it instead of reading texts |\n\
         | `retryable` | whether the same request can succeed later; a `503` also sends `Retry-After` |\n\
         | `help` | how to fix it: free text that improves from release to release |\n\
         | `details` | structured data of the code, named in its row |\n\n\
         Codes are grouped by their thousands: `0001`-`0999` general and protocol, `1000` validation \
         before execution, `2000` security, `3000` execution, `4000` persistence and durability, \
         `5000` data integrity and schema, `6000` resources and limits, `7000` database state, \
         `8000` transactions and `9000` administration (both reserved). The `x000` code of a group \
         is its generic code: an error of the group without a more specific code. New codes may be \
         added at any time; a code never changes its meaning. The sub-ranges `x500`-`x999` of each \
         group and `9500`-`9999` belong to servers built on the engine (graphersal-server documents \
         its own codes).\n\n\
         | Code | Name | Title | Status | Retryable | Meaning |\n|---|---|---|---|---|---|\n",
    );
    for code in ProblemCode::all() {
        out.push_str(&format!(
            "| <a id=\"{num}\"></a>`{num}` | `{name}` | {title} | {status} | {retry} | {meaning} |\n",
            num = code.number_text(),
            name = code.name,
            title = code.title,
            status = code.status,
            retry = if code.retryable { "yes" } else { "no" },
            meaning = meaning(code.code),
        ));
    }
    out
}

/// The meaning column of the book page: the doc comment of the code's constant.
fn meaning(code: u16) -> &'static str {
    MEANINGS
        .iter()
        .find(|(number, _)| *number == code)
        .map_or("", |(_, text)| text)
}

/// The meaning of each code as the book page shows it (kept beside the table; a test checks
/// every code has one).
const MEANINGS: &[(u16, &str)] = &[
    (1, "An unexpected failure."),
    (2, "The body is not valid JSON."),
    (
        3,
        "The body's media type is not accepted (`Content-Type: application/json`).",
    ),
    (
        4,
        "The body or its options hold a key the endpoint does not know.",
    ),
    (
        5,
        "The body lacks a field, has one of the wrong type or is not an object; a malformed request header.",
    ),
    (6, "The body is larger than the endpoint accepts."),
    (7, "No endpoint at this path."),
    (8, "The endpoint does not answer this method."),
    (
        9,
        "The endpoint is served under the other prefix (`/api/v1/` or `/api/ui/`).",
    ),
    (
        10,
        "The feature behind the endpoint is switched off (MCP, the run administration).",
    ),
    (11, "A URL query parameter is missing or invalid."),
    (12, "Nothing at this path."),
    (1000, "A request that cannot be served as asked."),
    (
        1001,
        "The query text does not parse (Rhai, GQL). GQL: `details.gqlstatus`, `details.line`, `details.column`.",
    ),
    (
        1002,
        "The query calls a function or step the DSL does not have.",
    ),
    (
        1003,
        "The GQL query parses but means nothing (an unknown variable, a misplaced aggregate).",
    ),
    (
        1004,
        "A query parameter is invalid (name, reserved name, depth, value).",
    ),
    (
        1005,
        "The saved query needs a parameter the call does not give.",
    ),
    (
        1006,
        "The saved query does not declare a parameter the call gives.",
    ),
    (1007, "A parameter value does not fit its declaration."),
    (1010, "No saved query of this name."),
    (
        1011,
        "The saved query's definition is invalid. `details.errors`: `[{field, message}]`.",
    ),
    (
        1012,
        "No catalog definition (index, job, rule) of this name.",
    ),
    (1020, "The schema document is not valid."),
    (1030, "An option is invalid, locked or above its ceiling."),
    (
        1040,
        "A definition has invalid fields. `details.errors`: `[{field, message}]`.",
    ),
    (
        1041,
        "A run id is malformed, or a cancel lacks what identifies its runs.",
    ),
    (
        1050,
        "The traversal is built wrongly: a misplaced step or modulator, an undeclared step label.",
    ),
    (2000, "A request refused for a security reason."),
    (2004, "The access policy denies the operation."),
    (
        2005,
        "The `Host` header names no host the server answers for (DNS rebinding protection).",
    ),
    (2006, "The `Origin` header names another site."),
    (
        2007,
        "The server does not offer this endpoint or saved query (allow-list mode).",
    ),
    (2008, "The run administration's token is missing or wrong."),
    (2009, "A path lies outside the server's file root."),
    (
        2010,
        "The request may only read (the host gave it read access) and it would write.",
    ),
    (3000, "An operation failed while it ran."),
    (3001, "A value of the wrong type for the operation."),
    (3002, "A property the element does not have."),
    (
        3003,
        "A step, construct or operation that is not supported.",
    ),
    (3004, "A `merge_v` whose vertex cannot be resolved."),
    (3005, "An invalid merge map or override."),
    (3006, "A vertex or edge that does not exist."),
    (
        3007,
        "Overflow, division by zero, a failing `math()` expression.",
    ),
    (
        3008,
        "An invalid value for the operation (a JSON path, a pattern, a temporal value).",
    ),
    (3009, "The query reached a `fail()` step."),
    (3010, "Any other failure of a script."),
    (3011, "An embedding model or embedder failed or is missing."),
    (3012, "A file a script reads or writes failed."),
    (4000, "A persistence failure."),
    (4001, "The storage or the file system failed."),
    (4002, "The disk is full."),
    (4003, "The store is damaged or in maintenance mode."),
    (4004, "A commit could not be made durable (journal, sync)."),
    (
        4005,
        "A rollback failed; the graph is poisoned until it is reopened.",
    ),
    (4006, "Another process holds the store's lock."),
    (
        4007,
        "A format or version this release cannot read or write.",
    ),
    (
        4008,
        "A backup stopped on damage (of the store or of the copy).",
    ),
    (5000, "A data integrity conflict."),
    (5001, "A write the schema refuses."),
    (
        5002,
        "The graph's existing data violates the schema. `details.groups`.",
    ),
    (5003, "The element was removed in the meantime."),
    (5004, "The id is already taken."),
    (5005, "A unique index already holds the value."),
    (5006, "A write of a property a vector rule computes."),
    (5007, "An invalid property value, property path or label."),
    (5008, "A commit hook vetoed the commit."),
    (
        5009,
        "`If-Match` names another revision than the current one. `details.revision`.",
    ),
    (5010, "`If-None-Match: *` and the document exists already."),
    (
        5011,
        "A definition conflicts with another one (or with the data, for a unique index).",
    ),
    (5012, "A vector rule could not fill its property."),
    (6000, "A limit was reached."),
    (
        6001,
        "The run was cancelled (Stop, a cancel request, a client that went away); a write rolled back.",
    ),
    (6002, "The run took longer than its time budget."),
    (6003, "The memory budget was exceeded."),
    (
        6004,
        "A script or traversal limit was reached (operations, sizes, depth, repeats).",
    ),
    (
        6005,
        "The result is larger than the request's or the host's limit.",
    ),
    (6006, "The host's job queue cannot take the request now."),
    (6007, "Too many definitions of one kind."),
    (6008, "The server's connection limit is reached."),
    (7000, "An operation the database's state does not allow."),
    (7002, "The database is still loading."),
    (
        7003,
        "The database is read-only (its mode, a read-only store, a backup).",
    ),
    (7004, "The server is stopping."),
    (7006, "The graph has no source file to save to."),
    (
        7007,
        "An operation running now conflicts (a backup, a job, a prune).",
    ),
    (
        7008,
        "The endpoint needs a store and the graph is not served from one.",
    ),
    (7009, "A run with this run id is in flight already."),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_ordered_unique_and_in_its_ranges() {
        let all = ProblemCode::all();
        for pair in all.windows(2) {
            assert!(
                pair[0].code < pair[1].code,
                "{} {}",
                pair[0].code,
                pair[1].code
            );
        }
        let mut names = std::collections::HashSet::new();
        let mut titles = std::collections::HashSet::new();
        for code in all {
            assert!(names.insert(code.name), "name {} twice", code.name);
            assert!(titles.insert(code.title), "title {} twice", code.title);
            assert!(code.code >= 1 && code.code < 8000, "{}", code.code);
            // Hosts own x500-x999 (and 9500-9999).
            assert!(code.code % 1000 < 500, "{} is in a host range", code.code);
            assert!(
                !meaning(code.code).is_empty(),
                "{} has no meaning",
                code.code
            );
            assert!(
                matches!(code.status, 400..=599),
                "{}: status {}",
                code.code,
                code.status
            );
            // A 503 always says when to retry.
            if code.status == 503 {
                assert!(code.retryable, "{}", code.code);
            }
        }
        for group in [1, 1000, 2000, 3000, 4000, 5000, 6000, 7000] {
            assert!(ProblemCode::of(group).is_some(), "generic code {group}");
        }
        assert_eq!(MEANINGS.len(), all.len());
    }

    #[test]
    fn every_engine_code_is_in_the_table_with_its_name() {
        for code in ErrorCode::ALL {
            let entry = ProblemCode::of(code.get())
                .unwrap_or_else(|| panic!("engine code {code} is missing from the table"));
            assert_eq!(Some(entry.name), code.name(), "{code}");
        }
        assert_eq!(
            ProblemCode::of_engine(ErrorCode::new(1999)),
            codes::INVALID_REQUEST
        );
    }

    #[test]
    fn a_problem_is_written_in_the_rfc_order() {
        let problem = Problem::new(codes::SYNTAX_ERROR, "unexpected `RETRUN`")
            .with_help("write RETURN")
            .with_instance("/api/v1/runs/a/1")
            .with_detail_field("gqlstatus", Value::String("42001".into()));
        assert_eq!(
            problem.to_json_text(),
            "{\"type\":\"https://graphersal.dev/http/errors.html#1001\",\"title\":\"Syntax error\",\
             \"status\":400,\"detail\":\"unexpected `RETRUN`\",\"instance\":\"/api/v1/runs/a/1\",\
             \"code\":1001,\"retryable\":false,\"help\":\"write RETURN\",\
             \"details\":{\"gqlstatus\":\"42001\"}}"
        );
        let host = ProblemCode::new(7501, "unknown_database", "Unknown database", 404, false)
            .with_docs("https://example.org/errors.html");
        assert_eq!(host.type_uri(), "https://example.org/errors.html#7501");
        assert_eq!(Problem::with_status(401, "who?").status(), 401);
        assert_eq!(Problem::with_status(409, "x").code(), codes::STATE_CONFLICT);
    }

    #[test]
    fn a_diagnostic_splits_into_detail_and_help() {
        let problem = Problem::of_diagnostic(
            codes::SCRIPT_ERROR,
            "Error: it broke\n  value: 1\nHelp: fix it\n      and run again",
        );
        assert_eq!(problem.detail(), "it broke\n  value: 1");
        assert_eq!(problem.help(), Some("fix it\nand run again"));
    }

    #[test]
    fn in_band_failures_become_problems() {
        let fields =
            serde_json::json!({"ok": false, "errors": [{"field": "name", "message": "empty"}]});
        let problem = of_failure_answer(&fields).unwrap();
        assert_eq!(problem.code(), codes::INVALID_DEFINITION);
        assert_eq!(problem.detail(), "name: empty");
        assert_eq!(problem.details().unwrap()["errors"][0]["field"], "name");
        let coded = failure(ErrorCode::READ_ONLY, "the graph is read-only");
        assert_eq!(of_failure_answer(&coded).unwrap().status(), 409);
        let plain = serde_json::json!({"ok": false, "error": "nope"});
        assert_eq!(
            of_failure_answer(&plain).unwrap().code(),
            codes::OPERATION_FAILED
        );
        assert!(of_failure_answer(&serde_json::json!({"ok": true})).is_none());
    }

    /// The book page `book/src/http/errors.md` is generated from the table
    /// (`GRAPHERSAL_UPDATE_BOOK=1` rewrites it).
    #[test]
    fn the_book_error_page_is_current() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/src/http/errors.md");
        let page = book_page();
        if std::env::var_os("GRAPHERSAL_UPDATE_BOOK").is_some() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(&path, &page).unwrap();
            return;
        }
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            current == page,
            "book/src/http/errors.md is stale: regenerate it with GRAPHERSAL_UPDATE_BOOK=1 \
             cargo test -p graphersal-session --lib problem"
        );
    }
}
