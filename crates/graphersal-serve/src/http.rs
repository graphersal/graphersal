//! The HTTP boundary without an HTTP library: a host converts each request of its own server
//! (`tiny_http` in the CLI's dev server) into a [`Request`], hands it to
//! [`crate::handle`], and writes the [`Response`] back. Like `graphersal-mcp`'s
//! `McpRequest`/`McpResponse`, these types carry only what the API reads and answers.

use std::fmt;
use std::io::{ErrorKind, Read, Write};

use graphersal_session::problem::{PROBLEM_CONTENT_TYPE, Problem, ProblemCode, codes};
use serde_json::Value;

/// Largest request body the server reads (scripts, schemas, patches).
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// The method of a request.
///
/// `#[non_exhaustive]`: methods may be named by their own variant later; every other method is
/// [`Method::Other`] with its name as the client sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Method {
    /// `GET`.
    Get,
    /// `HEAD`.
    Head,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `DELETE`.
    Delete,
    /// `OPTIONS`.
    Options,
    /// `PATCH`.
    Patch,
    /// Any other method, by its name.
    Other(String),
}

impl Method {
    /// The method of the name a request line carries (`GET`, `POST`, ...). Method names are
    /// case-sensitive (RFC 9110): `get` is [`Method::Other`].
    pub fn parse(name: &str) -> Self {
        match name {
            "GET" => Self::Get,
            "HEAD" => Self::Head,
            "POST" => Self::Post,
            "PUT" => Self::Put,
            "DELETE" => Self::Delete,
            "OPTIONS" => Self::Options,
            "PATCH" => Self::Patch,
            _ => Self::Other(name.to_string()),
        }
    }

    /// The method's name (`GET`, `POST`, ...).
    pub fn as_str(&self) -> &str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Options => "OPTIONS",
            Self::Patch => "PATCH",
            Self::Other(name) => name,
        }
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One HTTP request: method, request target (path and query), headers, the declared body
/// length and the body.
pub struct Request<'a> {
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    body_length: Option<usize>,
    body: Box<dyn Read + 'a>,
    identity: Option<String>,
    read_only: bool,
    hide_versions: bool,
    disconnect: Option<crate::Disconnect>,
}

impl<'a> Request<'a> {
    /// A request of `method` for the request target `url` (`/api/info?x=1`) with `body`, no
    /// headers and no declared body length yet.
    pub fn new(method: Method, url: &str, body: impl Read + 'a) -> Self {
        Self {
            method,
            url: url.to_string(),
            headers: Vec::new(),
            body_length: None,
            body: Box::new(body),
            identity: None,
            read_only: false,
            hide_versions: false,
            disconnect: None,
        }
    }

    /// The request with the host's disconnect signal ([`crate::Disconnect`]): the host fires it
    /// when the client of this request is gone, and every run the request started is cancelled.
    pub fn with_disconnect(mut self, disconnect: crate::Disconnect) -> Self {
        self.disconnect = Some(disconnect);
        self
    }

    /// The disconnect signal the host set ([`Self::with_disconnect`]), if any.
    pub fn disconnect(&self) -> Option<&crate::Disconnect> {
        self.disconnect.as_ref()
    }

    /// The request with one more header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The request with the body length its `Content-Length` declares (`None`: not declared).
    pub fn with_body_length(mut self, length: Option<usize>) -> Self {
        self.body_length = length;
        self
    }

    /// The method.
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// The request target as sent (path and query).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The value of the first header `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The headers in the order they were added.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The declared body length, if any.
    pub fn body_length(&self) -> Option<usize> {
        self.body_length
    }

    /// Attaches `identity` to the request: who sent it, as a request filter decided
    /// ([`crate::RequestFilter`]; an opaque text of the host, e.g. a user or token name). The
    /// extra routes read it here, a run observer from [`crate::RunInfo::identity`]. The core
    /// itself never reads it.
    pub fn set_identity(&mut self, identity: impl Into<String>) {
        self.identity = Some(identity.into());
    }

    /// The identity a request filter attached ([`Self::set_identity`]), if any.
    pub fn identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }

    /// Marks the request read-only: it may read the graph but change nothing (not covered by the compatibility policy,
    /// the per-request access level; plan `ai/graphersal-server-access/PLAN.md` A3). A host's
    /// router or [`crate::RequestFilter`] sets it, e.g. for a user with read access only; the
    /// core never authenticates anyone. The mark is one-way: nothing clears it.
    ///
    /// On a marked request the core runs `POST /api/ui/execute`, `POST /api/v1/query`, `/gql`
    /// and `/gremlin` under the reading authorizer (a write fails with `PermissionDenied`, `403`
    /// code `2004`, and changes nothing), refuses every other route that writes (the OpenAPI
    /// files mark them `x-graphersal-writes: true`) with `403` code `2010` `read_only_request`,
    /// [`crate::READ_ONLY_HEADLINE`] and
    /// [`crate::READ_ONLY_REQUEST_HELP`] (the store's fork, backup and view included; exports
    /// and downloads stay open), serves `/mcp` under the context's MCP profile made read-only,
    /// and answers `read_only: true` in `GET /api/info` and `GET /api/v1/changes` (and in their
    /// `mcp` status). The host's extra routes ([`crate::Hooks::route`]) read the mark here and
    /// decide themselves.
    pub fn mark_read_only(&mut self) {
        self.read_only = true;
    }

    /// Whether the request is marked read-only ([`Self::mark_read_only`]).
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Marks the request to leave the versions out of `GET /api/info` (`server.version`,
    /// `engine_version`): a host that shows them to signed-in callers only marks the anonymous
    /// ones (not covered by the compatibility policy; the static switch is [`crate::ContextBuilder::hide_versions`]).
    pub fn mark_hide_versions(&mut self) {
        self.hide_versions = true;
    }

    /// Whether the request is marked to hide the versions ([`Self::mark_hide_versions`]).
    pub fn is_hide_versions(&self) -> bool {
        self.hide_versions
    }

    /// The body.
    pub fn body(&mut self) -> &mut (dyn Read + 'a) {
        &mut *self.body
    }

    /// Reads the body (at most [`MAX_BODY_BYTES`]) of a JSON request: `Content-Type:
    /// application/json` or a structured-syntax `application/*+json` type such as
    /// `application/merge-patch+json`.
    pub fn text_body(&mut self) -> Result<String, HttpError> {
        let json_type = self
            .header("Content-Type")
            .map(is_json_media_type)
            .unwrap_or(false);
        if !json_type {
            return Err(HttpError::coded(
                codes::UNSUPPORTED_MEDIA_TYPE,
                "send the body as Content-Type: application/json (or application/*+json)",
            ));
        }
        if self.body_length.is_some_and(|len| len > MAX_BODY_BYTES) {
            return Err(HttpError::coded(
                codes::BODY_TOO_LARGE,
                format!("the body is larger than {MAX_BODY_BYTES} bytes"),
            ));
        }
        let mut bytes = Vec::new();
        self.body
            .as_mut()
            .take(MAX_BODY_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| HttpError::bad_request(format!("cannot read the body: {err}")))?;
        if bytes.len() > MAX_BODY_BYTES {
            return Err(HttpError::coded(
                codes::BODY_TOO_LARGE,
                format!("the body is larger than {MAX_BODY_BYTES} bytes"),
            ));
        }
        String::from_utf8(bytes)
            .map_err(|_| HttpError::coded(codes::MALFORMED_JSON, "the body is not UTF-8"))
    }

    /// Streams the body into `out` (an upload: a snapshot, a GraphSON file) and answers how
    /// many bytes it copied, never holding more than one small buffer of it in memory; `max`
    /// is the host's limit, independent of [`MAX_BODY_BYTES`] (which bounds only
    /// [`Self::text_body`]/[`Self::json_body`]). Not covered by the compatibility policy.
    ///
    /// Answers `413 the body is larger than <max> bytes` when the declared `Content-Length`
    /// exceeds `max` (before reading anything) or when the body read passes `max` (an
    /// undeclared or wrongly declared length: nothing beyond `max` is written to `out`); `400`
    /// when the body cannot be read, `500` when `out` refuses a write. After an error `out` may
    /// hold a part of the body: the host discards it (a temporary file it removes).
    ///
    /// A refused request leaves the rest of its body unread. The host's listener must then
    /// drain it or close the connection before it reuses the connection; with an HTTP library
    /// that reads (or allocates) the remaining declared length when a request is dropped, a
    /// host refuses a huge declared body before it builds the [`Request`]. The CLI's
    /// `tiny_http` adapter, for example, never answers a request that declares more than four
    /// times [`MAX_BODY_BYTES`] (`MAX_DECLARED_BODY_BYTES`, 64 MiB) and leaks its connection,
    /// so its dev server accepts no upload beyond that.
    pub fn copy_body_to(&mut self, out: &mut dyn Write, max: u64) -> Result<u64, HttpError> {
        let too_large = || {
            HttpError::coded(
                codes::BODY_TOO_LARGE,
                format!("the body is larger than {max} bytes"),
            )
        };
        if self
            .body_length
            .is_some_and(|len| u64::try_from(len).map_or(true, |len| len > max))
        {
            return Err(too_large());
        }
        let mut buffer = vec![0u8; 64 * 1024];
        let mut copied: u64 = 0;
        loop {
            let read = match self.body.read(&mut buffer) {
                Ok(0) => return Ok(copied),
                Ok(read) => read,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(HttpError::bad_request(format!(
                        "cannot read the body: {err}"
                    )));
                }
            };
            let total = copied.saturating_add(read as u64);
            if total > max {
                return Err(too_large());
            }
            out.write_all(&buffer[..read]).map_err(|err| {
                HttpError::coded(
                    codes::INTERNAL_ERROR,
                    format!("cannot store the body: {err}"),
                )
            })?;
            copied = total;
        }
    }

    /// [`Self::text_body`] parsed as a JSON object.
    pub fn json_body(&mut self) -> Result<Value, HttpError> {
        let text = self.text_body()?;
        let body: Value = serde_json::from_str(&text).map_err(|err| {
            HttpError::coded(codes::MALFORMED_JSON, format!("malformed JSON body: {err}"))
        })?;
        if !body.is_object() {
            return Err(HttpError::bad_request("the body must be a JSON object"));
        }
        Ok(body)
    }
}

/// Whether a `Content-Type` value names JSON: `application/json` (parameters such as the
/// charset allowed) or `application/<name>+json`.
pub(crate) fn is_json_media_type(content_type: &str) -> bool {
    let lower = content_type.trim_start().to_ascii_lowercase();
    let essence = lower.split(';').next().unwrap_or("").trim_end();
    essence == "application/json"
        || essence
            .strip_prefix("application/")
            .is_some_and(|rest| rest.len() > 5 && rest.ends_with("+json"))
}

/// The answer to a [`Request`]: status, headers in order, body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    /// An answer of `status` with `body` and no headers.
    pub fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
        }
    }

    /// A JSON text answer (`Content-Type: application/json; charset=utf-8`, `Cache-Control:
    /// no-store`, `X-Content-Type-Options: nosniff`).
    pub fn text(status: u16, text: String) -> Self {
        Self::new(status, text.into_bytes())
            .with_header("Content-Type", "application/json; charset=utf-8")
            .with_header("Cache-Control", "no-store")
            .with_header("X-Content-Type-Options", "nosniff")
    }

    /// [`Self::text`] of a JSON value.
    pub fn json(status: u16, body: &Value) -> Self {
        Self::text(status, body.to_string())
    }

    /// The answer of a failure: the RFC 9457 problem document of `problem` with its code's
    /// status, `Content-Type: application/problem+json`, `Cache-Control: no-store`,
    /// `X-Content-Type-Options: nosniff`; a `503` also with `Retry-After: 1`.
    pub fn problem(problem: &Problem) -> Self {
        let status = problem.status();
        let response = Self::new(status, problem.to_json_text().into_bytes())
            .with_header("Content-Type", PROBLEM_CONTENT_TYPE)
            .with_header("Cache-Control", "no-store")
            .with_header("X-Content-Type-Options", "nosniff");
        if status == 503 {
            response.with_header("Retry-After", "1")
        } else {
            response
        }
    }

    /// The answer with one more header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// The headers in order.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The body.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Status, headers and body, to write the answer.
    pub fn into_parts(self) -> (u16, Vec<(String, String)>, Vec<u8>) {
        (self.status, self.headers, self.body)
    }
}

/// A failed request: a [`Problem`] (code, detail, help, details), answered as an RFC 9457
/// problem document (`application/problem+json`, the code's status; a `503` also with
/// `Retry-After: 1`) by [`Response::problem`]. Build one from a code ([`HttpError::coded`]), a
/// whole problem (`From<Problem>`), or, for a host that names a status, not yet a code, with
/// [`HttpError::new`] (the generic code of the status).
#[derive(Debug, Clone, PartialEq)]
pub struct HttpError(pub(crate) Box<Problem>);

impl HttpError {
    /// A failure of `status` with `message`: the generic code of the status
    /// ([`ProblemCode::for_status`]: `400` `invalid_request`, `404` `not_found`, `409`
    /// `state_conflict`, `500` `internal_error`, ...). Prefer [`HttpError::coded`] or a
    /// [`Problem`] of the code that says what failed.
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self(Box::new(Problem::with_status(status, message)))
    }

    /// A `400` with `message` (code `0005` `invalid_request_body`: the body lacks a field or
    /// has one of the wrong type).
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::coded(codes::INVALID_REQUEST_BODY, message)
    }

    /// A failure of `code` with `detail` (the status is the code's).
    pub fn coded(code: ProblemCode, detail: impl Into<String>) -> Self {
        Self(Box::new(Problem::new(code, detail)))
    }

    /// The problem the answer carries.
    pub fn problem(&self) -> &Problem {
        &self.0
    }

    /// The status code (the problem code's).
    pub fn status(&self) -> u16 {
        self.0.status()
    }

    /// The message (the problem's `detail`).
    pub fn message(&self) -> &str {
        self.0.detail()
    }

    /// The failure with its `help`.
    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        *self.0 = std::mem::replace(&mut *self.0, Problem::new(codes::INTERNAL_ERROR, ""))
            .with_help(help);
        self
    }
}

impl From<Problem> for HttpError {
    fn from(problem: Problem) -> Self {
        Self(Box::new(problem))
    }
}

impl From<HttpError> for Problem {
    fn from(err: HttpError) -> Self {
        *err.0
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.status(), self.message())
    }
}

impl std::error::Error for HttpError {}
