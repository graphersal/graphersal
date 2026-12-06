//! The playground HTTP API: the playground's engine boundary over HTTP. Every endpoint calls one
//! method of the shared [`graphersal_session::Session`], so the answers are the structures the
//! WebAssembly build returns; the UI detects a server through `GET /api/info` and sends every
//! engine call to it instead of to its WebAssembly worker
//! (`playground/js/engine/http-engine.js`). Static paths serve the playground UI ([`Ui`]).
//!
//! `POST /api/v1/cancel` and `GET /api/info` never wait for the session thread, so Stop works while
//! a query runs. Every run a client may cancel (a query, a layout slice, an MCP query, an AI Chat
//! tool call) has a [`CancelToken`] of its own, registered before its job is queued
//! ([`crate::runs`]): Stop cancels the page's run `run_id` or all its runs, never another
//! client's (with an identity from the host's request filter, a run belongs to the identity and
//! the page id together: another identity sending the same `X-Graphersal-Client` reaches none of
//! them); a run cancelled while it waits stops when it starts, a running one at its next
//! check, and its unit rolls back.
//!
//! Safety for a local endpoint without authentication: a request whose `Host` is not this
//! server (DNS rebinding) or whose `Origin` is another site is refused (403;
//! [`crate::HostCheck`]); a write needs `Content-Type: application/json`, which a cross-site
//! page cannot send without a CORS preflight that this server never answers; scripts cannot
//! touch files (the playground's authorizer); bodies are limited to
//! [`crate::MAX_BODY_BYTES`]; a static path cannot leave the UI directory (canonicalized and
//! checked).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::channel;

use graphersal::{GraphSource, exec::CancelToken};
use graphersal_session::store::{backup_value, damage_value, found_damage_value};
use graphersal_session::{
    ApiAnswer, Precondition, QueryRequest, RunOptions, SavedQueryRequest, authorizer_for, views,
};

use access::{RouteAccess, route_access};
use serde_json::{Value, json};

use crate::context::{CLIENT, Client, Context, position, request_hide_versions, request_read_only};
use crate::http::{HttpError, Method, Request, Response};
use crate::runs::RunKind;
use crate::ui::Ui;
use crate::{job_workers, mcp};
use graphersal_session::problem::codes;
use version::{ApiClass, ApiPath, PathForm};

mod access;
mod admin;
mod layout;
mod store;
mod version;

#[cfg(feature = "mcp")]
pub(crate) use store::current_view;

#[cfg(test)]
mod admin_tests;
#[cfg(test)]
mod allow_list_tests;
#[cfg(test)]
mod boundary_tests;
#[cfg(test)]
mod casing_tests;
#[cfg(test)]
mod client_path_tests;
#[cfg(test)]
mod envelope_tests;
#[cfg(test)]
mod gql_tests;
#[cfg(test)]
mod gremlin_tests;
#[cfg(test)]
mod revision_tests;
#[cfg(test)]
mod run_identity_tests;
#[cfg(test)]
mod saved_rhai_path_tests;
#[cfg(test)]
mod spec_tests;
#[cfg(test)]
mod version_tests;

/// The API id of the per-database HTTP API, `GET /api/info` `api` in every answer of every host
/// built on this crate (and of graphersal-server's databases): the playground takes a server as
/// its engine when its info names this id (never by the host's name, `server.name`). A host that
/// serves the API itself (without this crate) answers the same marker. The number is the MAJOR
/// VERSION of the HTTP API: `1` is the path version `/api/v1`. It changes only with a new path
/// version (`/api/v2`) for an incompatible redesign; additions within v1 come freely.
pub const API: &str = "graphersal-database/1";

/// `GET /api/info` `api_version`: the revision of the v1 surface this crate serves. Additive
/// releases may raise the minor part; the major part is [`API`]'s number.
pub const API_VERSION: &str = "1.0";

/// The version of this crate, which is the engine's version (the workspace crates are released
/// together): `GET /api/info` `engine_version`, and `server.version` of a host that sets none
/// ([`crate::ContextBuilder::server_version`]).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The host name `GET /api/info` `server` answers when the host sets none
/// ([`crate::ContextBuilder::server_name`]): the CLI's dev server. It only names the host:
/// nothing recognizes a server by it.
pub const DEFAULT_SERVER_NAME: &str = "graphersal-dev";

/// The `X-Graphersal-Client` id of a request: 1 to 64 letters, digits, `-` and `_`. `None`
/// without the header (the request is anonymous); a header of any other shape is a `400`
/// (`0005`).
fn client_id(request: &Request) -> Result<Option<String>, HttpError> {
    let Some(id) = request.header("X-Graphersal-Client") else {
        return Ok(None);
    };
    let valid = (1..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if valid {
        Ok(Some(id.to_string()))
    } else {
        Err(HttpError::coded(
            codes::INVALID_REQUEST_BODY,
            "X-Graphersal-Client must be 1 to 64 characters of letters, digits, '-' and '_'",
        ))
    }
}

/// The numbers of the anonymous requests (without `X-Graphersal-Client`): each run of one is
/// registered under its own key.
static ANONYMOUS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Answers one request of the API with the context that serves it: the `Host`/`Origin` checks
/// (always), the host's request filter ([`crate::RequestFilter`], if any), then the endpoint (`/mcp`,
/// the OpenAPI files, `/api/v1/...`, `/api/ui/...`, `/api/info`, the host's extra routes, else a
/// static file of the UI; the removed unversioned `/api/<endpoint>` aliases answer
/// `endpoint_moved`). A failure is answered as a problem document; a `503` (the host's job queue
/// is busy) carries `Retry-After: 1`. A host with a lifecycle (probes, loading, stopping) or several graphs calls
/// [`crate::Server::handle`], which ends here.
///
/// The client of the request (`X-Graphersal-Client`, `mcp` for `/mcp`) is this thread's client
/// from here on: the change feed and the run registry name it.
pub fn handle(context: &Arc<Context>, mut request: Request) -> Response {
    let (client, client_error) = if request.url().split('?').next() == Some("/mcp") {
        (Some("mcp".to_string()), None)
    } else {
        match client_id(&request) {
            Ok(id) => (id, None),
            Err(err) => (None, Some(err)),
        }
    };
    let mut me = Client::with_detail(client.as_deref().unwrap_or_default(), None);
    if client.is_none() {
        me.anonymous = Some(ANONYMOUS.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    }
    me.disconnect = request.disconnect().cloned();
    CLIENT.with(|c| *c.borrow_mut() = me);
    let answer = context
        .check
        .check(&request)
        .and_then(|()| client_error.map_or(Ok(()), Err))
        .and_then(|()| match &context.filter {
            Some(filter) => filter.filter(&mut request),
            None => Ok(()),
        })
        .and_then(|()| {
            let identity = request.identity().map(str::to_string);
            let read_only = request.is_read_only();
            let hide_versions = request.is_hide_versions();
            CLIENT.with(|c| {
                let mut client = c.borrow_mut();
                client.identity = identity;
                client.read_only = read_only;
                client.hide_versions = hide_versions;
            });
            route(context, &mut request)
        });
    answer.unwrap_or_else(error_response)
}

/// The answer of a failed request: its problem document ([`Response::problem`]:
/// `application/problem+json`, the code's status; a `503` also with `Retry-After: 1`, so the
/// client retries).
pub(crate) fn error_response(error: HttpError) -> Response {
    Response::problem(error.problem())
}

/// Routes a request the checks ([`crate::HostCheck::check`]: DNS rebinding, cross-site
/// requests) and the host's filter accepted.
fn route(context: &Arc<Context>, request: &mut Request) -> Result<Response, HttpError> {
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let method = request.method().clone();
    if context.allow_list.is_some() && !allow_listed(&method, path) {
        return Err(HttpError::coded(
            codes::NOT_OFFERED,
            allow_list_refusal(&method, path),
        ));
    }
    if path == "/mcp" {
        return mcp::route(context, request);
    }
    if let Some(file) = version::openapi_file_of(path) {
        return match method {
            Method::Get | Method::Head => Ok(Response::json(200, &openapi(file))),
            _ => Err(HttpError::coded(
                codes::METHOD_NOT_ALLOWED,
                format!("method {method} is not allowed on {path}"),
            )),
        };
    }
    let Some(api_path) = ApiPath::parse(path) else {
        return match method {
            Method::Get | Method::Head => serve_static(&context.ui, path),
            _ => Err(HttpError::coded(
                codes::METHOD_NOT_ALLOWED,
                "static files are read with GET",
            )),
        };
    };
    // A public endpoint under `/api/ui/` or a UI endpoint under `/api/v1/`: not served there.
    if let Some(home) = api_path.misplaced() {
        return Err(HttpError::coded(
            codes::ENDPOINT_MOVED,
            format!("unknown endpoint {path}: it is served at {home}"),
        ));
    }
    let endpoint = api_path.endpoint;
    PUBLIC_ANSWER.set(matches!(
        version::class_of(endpoint),
        Some(version::ApiClass::Data | version::ApiClass::Admin)
    ));
    // A request the host marked read-only (`Request::mark_read_only`): every route that writes
    // is refused here, before anything runs; scripts and saved queries run under the reading
    // authorizer below.
    if request.is_read_only() && route_access(&method, endpoint) == Some(RouteAccess::Write) {
        return Err(Context::request_read_only_refusal());
    }
    match (&method, endpoint) {
        (Method::Get, "info") => Ok(Response::json(200, &info(context))),
        (Method::Get, "changes") => Ok(Response::json(200, &changes(context))),
        (Method::Get, "mcp/stats") => mcp::stats(context),
        // Stop of a page: its run `run_id`, or all its runs; never another client's, nor another
        // identity's with the same page id (the key includes the identity: Client::pool_key).
        (Method::Post, "cancel") => {
            let run_id = cancel_run_id(request)?;
            let (key, anonymous) = CLIENT.with(|c| {
                let client = c.borrow();
                (client.pool_key(), client.anonymous.is_some())
            });
            if anonymous {
                return Err(HttpError::coded(
                    codes::INVALID_RUN_ID,
                    "a cancel names its runs by the X-Graphersal-Client header (and optionally a run id)",
                ));
            }
            let cancelled = match run_id {
                Some(id) => context.runs.cancel_alias(&key, &id.to_string()),
                None => context.runs.cancel_client(&key),
            }
            .map_err(|err| HttpError::coded(codes::INTERNAL_ERROR, err.to_string()))?;
            Ok(Response::json(200, &json!({ "cancelled": cancelled })))
        }
        // The run administration (`ContextBuilder::admin_runs`, off: 404): every client's runs.
        (Method::Get, "admin/runs") => {
            admin::check(context, request)?;
            Ok(Response::json(200, &admin::list(context)?))
        }
        (Method::Post, "admin/runs/cancel") => {
            admin::check(context, request)?;
            Ok(Response::json(200, &admin::cancel(context, request)?))
        }
        (_, "admin/runs" | "admin/runs/cancel") => {
            admin::check(context, request)?;
            Err(HttpError::coded(
                codes::METHOD_NOT_ALLOWED,
                format!("method {method} is not allowed on {path}"),
            ))
        }
        // Scheduled jobs belong to a Store, which the read-only serving mode does not open.
        (
            Method::Post,
            "jobs/define" | "jobs/drop" | "jobs/enable" | "jobs/schedule" | "jobs/run",
        ) if context.queue().is_some() => Err(HttpError::coded(
            codes::STATE_CONFLICT,
            context
                .queue()
                .map(|queue| queue.scheduled_jobs_refusal())
                .unwrap_or_default(),
        )),
        // Read-only at run time: the scheduled jobs' changes are no commit the gate sees.
        (
            Method::Post,
            "jobs/define" | "jobs/drop" | "jobs/enable" | "jobs/schedule" | "jobs/run",
        ) if context.runtime_read_only_on() => Err(context.read_only_refusal()),
        (Method::Get, "graph") => value(context.call_fallible(|s| s.info())?),
        (Method::Post, "query") => run_saved_query(context, request),
        (Method::Post, "gql") => run_gql(context, request),
        (Method::Post, "gremlin") => run_gremlin(context, request),
        (Method::Post, "execute") => {
            let body = request.json_body()?;
            let script = body
                .get("script")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HttpError::bad_request("expected {\"script\": \"...\", \"options\": {...}}")
                })?
                .to_string();
            let options: RunOptions = match body.get("options") {
                None | Some(Value::Null) => RunOptions::default(),
                Some(options) => serde_json::from_value(options.clone()).map_err(|err| {
                    HttpError::coded(codes::INVALID_OPTION, format!("invalid options: {err}"))
                })?,
            };
            let run_id = run_id_of(&body)?;
            let cancel = CancelToken::new();
            let _run = context.register_run(
                run_id.map(|id| id.to_string()).as_deref(),
                cancel.clone(),
                RunKind::Query,
                Some(&script),
            )?;
            // A request marked read-only reads only (`Request::mark_read_only`).
            let authorizer = authorizer_for(request.is_read_only(), None);
            let answer = context
                .call(move |s| s.execute_with_cancel(&script, &options, authorizer, &cancel));
            Ok(Response::text(200, with_run_id(answer?, run_id)))
        }
        (Method::Get, "schema") => value(context.call_fallible(|s| s.graph().schema_view())?),
        (Method::Post, "schema/view") => {
            let body = request.text_body()?;
            value(context.call_fallible(move |s| s.schema_view_of(&body))?)
        }
        (Method::Get, "schema/stored") => {
            let (text, revision) = context.call_fallible(|s| {
                Ok::<_, graphersal_session::SessionError>((
                    s.get_schema_text()?,
                    s.schema_revision()?,
                ))
            })?;
            Ok(with_etag(Response::text(200, text), &revision))
        }
        (Method::Get, "schema/infer") => Ok(Response::text(
            200,
            context.call_fallible(|s| s.infer_schema_text())?,
        )),
        (Method::Post, "schema/set") => {
            let precondition = precondition_of(request)?;
            let body = request.text_body()?;
            let mode = query_value(query, "mode");
            let (mut info, revision) = context
                .call_fallible(move |s| s.set_schema_if(&body, mode.as_deref(), &precondition))?;
            if let Some(object) = info.as_object_mut() {
                object.insert("revision".to_string(), json!(revision));
            }
            value(info).map(|response| with_etag(response, &revision))
        }
        (Method::Post, "schema/patch") => {
            let precondition = precondition_of(request)?;
            let body = request.text_body()?;
            let (text, revision) =
                context.call_fallible(move |s| s.patch_schema_if(&body, &precondition))?;
            Ok(with_etag(Response::text(200, text), &revision))
        }
        (Method::Post, "schema/validate") => {
            let body = request.text_body()?;
            value(context.call_fallible(move |s| s.validate_schema(&body))?)
        }
        (Method::Post, "schema/validate-patch") => {
            let body = request.text_body()?;
            value(context.call_fallible(move |s| s.validate_schema_patch(&body))?)
        }
        (Method::Post, "schema/diff") => {
            let body = request.text_body()?;
            value(context.call_fallible(move |s| s.diff_schema(&body))?)
        }
        (Method::Get, "graph-view") => {
            let max_nodes = query_number(query, "maxNodes").unwrap_or(500);
            let max_edges = query_number(query, "maxEdges").unwrap_or(1000);
            let view = context.call_fallible(move |s| {
                s.graph()
                    .graph_view(max_nodes, max_edges)
                    .map_err(|err| err.to_string())
            })?;
            value(
                serde_json::to_value(view)
                    .map_err(|err| HttpError::coded(codes::INTERNAL_ERROR, err.to_string()))?,
            )
        }
        // The Graph panel with a filter and/or degree columns
        // (`graphersal_session::views::GraphViewRequest`); an invalid filter is a 400 naming
        // the label, key and operator.
        (Method::Post, "graph-view") => {
            let body = request.text_body()?;
            value(context.call_fallible(move |s| s.graph_view(&body))?)
        }
        // The Rhai query selecting what a filter shows: `{"query": "..."}`.
        (Method::Post, "graph-filter-query") => {
            let body = request.text_body()?;
            let query = context.call_fallible(move |s| s.graph_filter_query(&body))?;
            value(serde_json::json!({ "query": query }))
        }
        (Method::Post, "neighbourhood") => {
            let body = request.text_body()?;
            value(context.call_fallible(move |s| s.neighbourhood(&body))?)
        }
        (Method::Post, "sample") => {
            let body = request.text_body()?;
            value(context.call_fallible(move |s| s.label_sample(&body))?)
        }
        (Method::Get, "meta-graph") => value(context.call_fallible(|s| s.meta_graph())?),
        (Method::Get, "element") => {
            let kind = query_text(query, "kind").unwrap_or_default();
            let id = query_text(query, "id").ok_or_else(|| {
                HttpError::coded(
                    codes::INVALID_QUERY_PARAMETER,
                    "expected ?kind=vertex|edge&id=<id>",
                )
            })?;
            Ok(Response::text(
                200,
                context.call_fallible(move |s| s.element(&kind, &id))?,
            ))
        }
        // The Graph panel's property editor (`graphersal_session::edit`): the element in the
        // typed form, and a write of its changed and removed keys as one unit (a commit like
        // any other, recorded in the change feed).
        (Method::Get, "element/edit") => {
            let kind = query_text(query, "kind").unwrap_or_default();
            let id = query_text(query, "id").ok_or_else(|| {
                HttpError::coded(
                    codes::INVALID_QUERY_PARAMETER,
                    "expected ?kind=vertex|edge&id=<id>",
                )
            })?;
            value(context.call_fallible(move |s| s.element_for_edit(&kind, &id))?)
        }
        (Method::Post, "element/update") => {
            let body = request.json_body()?;
            value(context.call(move |s| s.update_element(&body))?)
        }
        // The Graph panel's edit mode (`graphersal_session::create`): label choices, creating a
        // vertex or an edge, deleting one; each write one unit, recorded in the change feed.
        (Method::Post, "element/labels") => {
            let body = request.json_body()?;
            value(context.call_fallible(move |s| s.label_choices(&body))?)
        }
        (Method::Post, "element/create") => {
            let body = request.json_body()?;
            value(context.call(move |s| s.create_element(&body))?)
        }
        (Method::Post, "element/delete") => {
            let body = request.json_body()?;
            value(context.call(move |s| s.delete_element(&body))?)
        }
        (Method::Get, "completions") => value(context.call(|s| views::completions(s.engine()))?),
        (Method::Get, "token-values") => value(context.call(|s| s.token_values())?),
        (Method::Get, "memory") => value(context.call_fallible(|s| s.graph().memory_view())?),
        // The scheduled jobs of the active store (`graphersal_session::jobs`).
        (Method::Get, "jobs") => value(context.call_fallible(|s| s.jobs_view())?),
        // Without a file root the dev server's user owns the machine's files (the Store menu
        // writes backups anywhere), so a backup job may name any directory; with one
        // (`ContextBuilder::file_root`) the engine resolves the path under it and refuses one
        // outside it.
        (Method::Post, "jobs/define") => {
            let body = request.json_body()?;
            let mut policy = graphersal::auth::AccessPolicy::allow_all();
            if let Some(root) = context.file_root() {
                policy = policy.with_file_root(root);
            }
            answer(context.call(move |s| s.define_job_with_authorizer(&body, Arc::new(policy)))?)
        }
        (Method::Post, "jobs/drop") => {
            let name = body_name(&request.json_body()?)?;
            let dropped = context.call_fallible(move |s| s.drop_job(&name))?;
            value(json!({ "dropped": dropped }))
        }
        (Method::Post, "jobs/enable") => {
            let body = request.json_body()?;
            let name = body_name(&body)?;
            let enabled = body["enabled"].as_bool().ok_or_else(|| {
                HttpError::coded(
                    codes::INVALID_REQUEST_BODY,
                    "the body needs \"enabled\": true or false".to_string(),
                )
            })?;
            value(context.call_fallible(move |s| s.set_job_enabled(&name, enabled))?)
        }
        (Method::Post, "jobs/schedule") => {
            let body = request.json_body()?;
            let name = body_name(&body)?;
            let schedule = body["schedule"].as_str().map(str::to_string);
            value(context.call_fallible(move |s| s.set_job_schedule(&name, schedule.as_deref()))?)
        }
        (Method::Post, "jobs/run") => {
            let name = body_name(&request.json_body()?)?;
            // The caller waits for the run, the session does not.
            let job = name.clone();
            let (before, run) = context.call_fallible(move |s| {
                let before = position(s).ok();
                s.start_job_now(&job).map(|run| (before, run))
            })?;
            let (done, finished) = channel();
            job_workers::start(context, before, run, Some(done));
            finished.recv().map_err(|_| {
                HttpError::coded(
                    codes::INTERNAL_ERROR,
                    "the session is not running".to_string(),
                )
            })?;
            value(context.call_fallible(move |s| s.job_entry(&name))?)
        }
        // `?name=<job>&tier=minutes|hours|days` (default minutes): the job's run buckets.
        (Method::Get, "jobs/history") => {
            let name = query_text(query, "name").unwrap_or_default();
            let tier = query_text(query, "tier").unwrap_or_else(|| "minutes".to_string());
            value(context.call_fallible(move |s| s.job_history(&name, &tier))?)
        }
        // The workload statistics (`Session::workload_report`).
        // `?history=minutes|hours|days` adds every row's buckets of that tier (chart data).
        (Method::Get, "workload") => match query_value(query, "history") {
            None => value(context.call_fallible(|s| s.workload_report())?),
            Some(tier) => {
                value(context.call_fallible(move |s| s.workload_report_with_history(&tier))?)
            }
        },
        // The system journal (`Session::journal`): one page from the cursor `after` (or, with
        // `newest_first=true`, the newest records below `before`, newest first), filtered by
        // `level`, `since`, `until`, `source`, `kind`, `op`, `origin`, at most `limit`.
        (Method::Get, "journal") => {
            let mut spec = serde_json::Map::new();
            for key in [
                "after",
                "before",
                "newest_first",
                "level",
                "since",
                "until",
                "source",
                "kind",
                "op",
                "origin",
                "limit",
            ] {
                if let Some(text) = query_text(query, key) {
                    spec.insert(key.to_string(), Value::String(text));
                }
            }
            let spec = Value::Object(spec);
            value(context.call_fallible(move |s| s.journal(&spec))?)
        }
        // The storage advisor (`graphersal_session::advisor`): POST a spec of thresholds (`{}`:
        // the defaults); apply one recommendation by its id (`{id, spec}`), or several at once
        // in one commit (`{ids: [..], spec}`), with the same spec.
        (Method::Post, "advise") => {
            let body = request.json_body()?;
            answer(context.call(move |s| s.advise(&body))?)
        }
        (Method::Post, "advise/apply") => {
            let body = request.json_body()?;
            let spec = body.get("spec").cloned().unwrap_or(Value::Null);
            if let Some(ids) = body.get("ids") {
                let ids: Vec<String> = ids
                    .as_array()
                    .and_then(|ids| {
                        ids.iter()
                            .map(|id| id.as_str().map(str::to_string))
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| {
                        HttpError::coded(
                            codes::INVALID_REQUEST_BODY,
                            "\"ids\" is a list of recommendation ids".to_string(),
                        )
                    })?;
                return answer(context.call(move |s| s.apply_recommendations(&ids, &spec))?);
            }
            let id = body["id"].as_str().map(str::to_string).ok_or_else(|| {
                HttpError::coded(
                    codes::INVALID_REQUEST_BODY,
                    "the body needs \"id\" or \"ids\"".to_string(),
                )
            })?;
            answer(context.call(move |s| s.apply_recommendation(&id, &spec))?)
        }
        // `{id, days?}`: not recommended for `days` (without: for good); `{id}`: listed again.
        (Method::Post, "advise/dismiss") => {
            let body = request.json_body()?;
            let id = body["id"].as_str().map(str::to_string).ok_or_else(|| {
                HttpError::coded(
                    codes::INVALID_REQUEST_BODY,
                    "the body needs \"id\"".to_string(),
                )
            })?;
            let days = body["days"].as_u64();
            answer(context.call(move |s| s.dismiss_recommendation(&id, days))?)
        }
        (Method::Post, "advise/restore") => {
            let body = request.json_body()?;
            let id = body["id"].as_str().map(str::to_string).ok_or_else(|| {
                HttpError::coded(
                    codes::INVALID_REQUEST_BODY,
                    "the body needs \"id\"".to_string(),
                )
            })?;
            answer(context.call(move |s| s.restore_recommendation(&id))?)
        }
        // The memory report (`Session::memory_report`): POST a spec, `{}` for a full report.
        (Method::Post, "memory/report") => {
            let body = request.json_body()?;
            answer(context.call(move |s| s.memory_report(&body))?)
        }
        // What a layered graph changed against its base (`Session::layer_diff`): POST a spec
        // `{kinds?, labels?, limit?}`, `{}` for the whole diff; an empty diff on another graph.
        (Method::Post, "layer/diff") => {
            let body = request.json_body()?;
            answer(context.call(move |s| s.layer_diff(&body))?)
        }
        // Discards every change of the served layer (`Session::reset_layer`), one commit; no body.
        (Method::Post, "layer/reset") => answer(context.call(|s| s.reset_layer())?),
        (Method::Get, "statistics") => value(
            context.with_process_memory(context.call_fallible(|s| s.statistics_with_process())?),
        ),
        (Method::Get, "export") if query_value(query, "format").as_deref() == Some("gsnap") => {
            let models = store::model_copy_of(query)?;
            let bytes = context.call_fallible(move |s| s.save_snapshot_with(models))?;
            Ok(download(bytes, "graph.gsnap"))
        }
        (Method::Get, "queries") => {
            let folder = query_text(query, "folder");
            value(context.call_fallible(move |s| s.list_queries(folder.as_deref()))?)
        }
        (Method::Get, "queries/get") => {
            let name = query_text(query, "name").unwrap_or_default();
            let entry = context.call_fallible(move |s| s.get_query(&name))?;
            let revision = entry
                .get("revision")
                .and_then(Value::as_str)
                .map(str::to_string);
            value(entry).map(|response| match revision {
                Some(revision) => with_etag(response, &revision),
                None => response,
            })
        }
        (Method::Post, "queries/define") => {
            let precondition = precondition_of(request)?;
            let body = request.json_body()?;
            let answer_body =
                context.call_fallible(move |s| s.define_query_if(&body, &precondition))?;
            let revision = answer_body
                .get("revision")
                .and_then(Value::as_str)
                .map(str::to_string);
            answer(answer_body).map(|response| match revision {
                Some(revision) => with_etag(response, &revision),
                None => response,
            })
        }
        (Method::Post, "queries/drop") => {
            let precondition = precondition_of(request)?;
            let name = body_name(&request.json_body()?)?;
            let dropped = context.call_fallible(move |s| s.drop_query_if(&name, &precondition))?;
            value(json!({ "dropped": dropped }))
        }
        (Method::Post, "queries/move") => {
            let body = request.json_body()?;
            let name = body_name(&body)?;
            let folder = body
                .get("folder")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            value(context.call_fallible(move |s| s.move_query(&name, Some(&folder)))?)
        }
        (Method::Post, "queries/preview") => {
            let body = request.json_body()?;
            let name = body_name(&body)?;
            let args = body.get("args").cloned().unwrap_or(Value::Null);
            value(context.call(move |s| s.preview_query(&name, &args))?)
        }
        (Method::Post, "queries/call-text") => {
            let body = request.json_body()?;
            let name = body_name(&body)?;
            let args = body.get("args").cloned().unwrap_or(Value::Null);
            let text = graphersal_session::queries::query_call_text(&name, &args)
                .map_err(HttpError::bad_request)?;
            value(json!({ "text": text }))
        }
        // The whole catalog (saved queries, compression rules, every other kind) as one file.
        (Method::Get, "catalog/export") => Ok(Response::text(
            200,
            context.call_fallible(|s| s.save_catalog_text())?,
        )),
        (Method::Post, "catalog/load") => {
            let body = request.text_body()?;
            if let Some(root) = context.file_root() {
                crate::file_root::check_catalog(root, &body)?;
            }
            let replace = query_value(query, "replace").as_deref() == Some("true");
            value(context.call_fallible(move |s| s.load_catalog(&body, replace))?)
        }
        // Compression rules (`graphersal_session::compression`).
        (Method::Get, "compression") => value(context.call_fallible(|s| s.list_compressions())?),
        (Method::Post, "compression/define") => {
            let body = request.json_body()?;
            answer(context.call(move |s| s.define_compression(&body))?)
        }
        (Method::Post, "compression/estimate") => {
            let body = request.json_body()?;
            answer(context.call(move |s| s.estimate_compression(&body))?)
        }
        (Method::Post, "compression/drop") => {
            let name = body_name(&request.json_body()?)?;
            let dropped = context.call_fallible(move |s| s.drop_compression(&name))?;
            value(json!({ "dropped": dropped }))
        }
        (Method::Post, "compression/drop-many") => {
            let body = request.json_body()?;
            let names: Vec<String> = body["names"]
                .as_array()
                .and_then(|names| {
                    names
                        .iter()
                        .map(|name| name.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or_else(|| {
                    HttpError::coded(
                        codes::INVALID_REQUEST_BODY,
                        "\"names\" is a list of rule names".to_string(),
                    )
                })?;
            let dropped = context.call_fallible(move |s| s.drop_compressions(&names))?;
            value(json!({ "dropped": dropped }))
        }
        (Method::Post, "compression/recompress") => {
            let name = body_name(&request.json_body()?)?;
            value(context.call_fallible(move |s| s.recompress(&name))?)
        }
        // Property indexes (`graphersal_session::indexes`).
        (Method::Get, "indexes") => value(context.call_fallible(|s| s.list_indexes())?),
        (Method::Post, "indexes/create") => {
            let body = request.json_body()?;
            answer(context.call(move |s| s.create_index(&body))?)
        }
        (Method::Post, "indexes/drop") => {
            let name = body_name(&request.json_body()?)?;
            let dropped = context.call_fallible(move |s| s.drop_index(&name))?;
            value(json!({ "dropped": dropped }))
        }
        (_, "layout" | "layout/step" | "layout/cancel") => {
            layout::route(context, request, &method, endpoint)
        }
        (_, "store") => store::route(context, request, &method, endpoint, query),
        (_, e) if e.starts_with("store/") => {
            store::route(context, request, &method, endpoint, query)
        }
        (Method::Get, "export") => {
            let graphml = match query_value(query, "format").as_deref() {
                None | Some("graphson") => false,
                Some("graphml") => true,
                Some(other) => {
                    return Err(HttpError::coded(
                        codes::INVALID_QUERY_PARAMETER,
                        format!("unknown format {other:?}: graphson or graphml"),
                    ));
                }
            };
            let mut saved = context.call_fallible(move |s| {
                if graphml {
                    s.save_graphml()
                } else {
                    s.save_graphson()
                }
            })?;
            saved["format"] = json!(if graphml { "graphml" } else { "graphson" });
            value(saved)
        }
        (Method::Post, "save") => {
            if context.is_read_only() {
                return Err(HttpError::coded(
                    codes::READ_ONLY,
                    "the graph is served read-only: nothing is saved",
                ));
            }
            let Some(path) = context.source.clone() else {
                return Err(HttpError::coded(codes::NOT_SAVEABLE,
                    context.save_refusal.clone().unwrap_or_else(|| {
                        "the graph did not come from a file (--graph <file>): download it with Save graph"
                            .into()
                    }),
                ));
            };
            value(save_to_source(context, path)?)
        }
        (
            _,
            "info"
            | "changes"
            | "cancel"
            | "graph"
            | "query"
            | "gql"
            | "gremlin"
            | "execute"
            | "schema"
            | "schema/stored"
            | "schema/view"
            | "schema/infer"
            | "schema/set"
            | "schema/patch"
            | "schema/validate"
            | "schema/validate-patch"
            | "schema/diff"
            | "graph-view"
            | "element/edit"
            | "element/update"
            | "element/labels"
            | "element/create"
            | "element/delete"
            | "completions"
            | "token-values"
            | "memory"
            | "memory/report"
            | "layer/diff"
            | "layer/reset"
            | "advise"
            | "advise/apply"
            | "advise/dismiss"
            | "advise/restore"
            | "jobs"
            | "jobs/define"
            | "jobs/drop"
            | "jobs/enable"
            | "jobs/schedule"
            | "jobs/run"
            | "jobs/history"
            | "statistics"
            | "export"
            | "save"
            | "queries"
            | "queries/get"
            | "queries/define"
            | "queries/drop"
            | "queries/move"
            | "queries/call-text"
            | "catalog/export"
            | "catalog/load"
            | "compression"
            | "compression/define"
            | "compression/estimate"
            | "compression/drop"
            | "compression/drop-many"
            | "compression/recompress"
            | "indexes"
            | "indexes/create"
            | "indexes/drop",
        ) => Err(HttpError::coded(
            codes::METHOD_NOT_ALLOWED,
            format!("method {method} is not allowed on {path}"),
        )),
        // The host's own endpoints (the CLI's AI Chat `/api/ui/ai/conversations*`), else 404.
        _ => {
            let client = CLIENT.with(|c| c.borrow().name.clone());
            match context
                .hooks
                .route(context, request, endpoint, query, &client)
            {
                Some(answer) => answer,
                None => Err(HttpError::coded(
                    codes::UNKNOWN_ENDPOINT,
                    format!("unknown endpoint {path}"),
                )),
            }
        }
    }
}

/// What a context in allow-list mode answers besides the static files and the root OpenAPI files
/// ([`crate::ContextBuilder::api_allow_list`]), under `/api/v1/` and the version-neutral
/// `GET /api/info`.
const ALLOW_LISTED: [(Method, &str); 3] = [
    (Method::Get, "info"),
    (Method::Get, "changes"),
    (Method::Post, "query"),
];

/// Whether a context in allow-list mode answers `method` on `path`: the three endpoints of
/// [`ALLOW_LISTED`] (under `/api/v1/`, and `info` also unversioned), the static files and the
/// root OpenAPI files; never another `/api/` endpoint (nothing under `/api/ui/`) or `/mcp`.
fn allow_listed(method: &Method, path: &str) -> bool {
    match ApiPath::parse(path) {
        Some(api_path) => {
            (api_path.form == PathForm::V1
                || (api_path.form == PathForm::Legacy && api_path.endpoint == "info"))
                && ALLOW_LISTED
                    .iter()
                    .any(|(m, e)| m == method && *e == api_path.endpoint)
        }
        None => path != "/mcp",
    }
}

/// The `403` text of a request a context in allow-list mode does not answer.
fn allow_list_refusal(method: &Method, path: &str) -> String {
    format!(
        "{method} {path} is not offered by this server: it answers only GET /api/info, \
         GET /api/v1/changes and POST /api/v1/query (allow-list mode)"
    )
}

/// The URI naming a run in a problem document (`instance`): `<mount>/api/v1/runs/<client>/<run_id>`
/// for a request that names its client (`X-Graphersal-Client`) and its run (`run_id`); `None`
/// otherwise (an anonymous request's run id names no run another request can reach).
fn run_instance(context: &Context, run_id: Option<u64>) -> Option<String> {
    let id = run_id?;
    let client = CLIENT.with(|c| {
        let client = c.borrow();
        (client.anonymous.is_none() && !client.name.is_empty()).then(|| client.name.clone())
    })?;
    let mount = context.mount_path.as_deref().unwrap_or("");
    Some(format!("{mount}/api/v1/runs/{client}/{id}"))
}

/// The HTTP answer of a query run (`graphersal_session::ApiAnswer`): `200` with the envelope
/// (the request's `run_id` echoed), or the failure's problem document with its status and its
/// `instance` naming the run ([`run_instance`]).
fn query_response(context: &Context, answer: ApiAnswer, run_id: Option<u64>) -> Response {
    let mut answer = answer.with_run_id(run_id);
    if let Some(instance) = run_instance(context, run_id) {
        answer = answer.with_instance(instance);
    }
    match answer.problem() {
        Some(problem) => Response::problem(problem),
        // The session wrote the answer's JSON text once (rows included): sent as it is.
        None => Response::text(200, answer.into_body()),
    }
}

/// `POST /api/v1/query` `{name, params?, options?, run_id?}` (`SavedQueryRequest`; an unknown
/// key is `400` `0004`): one run of the saved query `name` with the named arguments `params`
/// (an object; absent or `null`: none), answered `200` `{results, columns?, mutated, changes,
/// counters, commit_seq, run_id?, profile?}` or the failure's problem document with its status
/// (`Session::run_saved_query_text`). In allow-list mode only a selected saved query runs
/// (anything else is `403`), under the context's policy; otherwise any saved query, under the
/// playground's authorizer. No parameter is bound by the server.
fn run_saved_query(context: &Arc<Context>, request: &mut Request) -> Result<Response, HttpError> {
    let SavedQueryRequest {
        name,
        params,
        options,
        run_id,
        ..
    } = SavedQueryRequest::from_json_text(&request.text_body()?)?;
    // The call text names the run for the run observer (and refuses a value no Rhai literal
    // holds before anything is queued).
    let script = graphersal_session::queries::query_call_text(&name, &params)?;
    let allow_list = context.allow_list.clone();
    // A request marked read-only (`Request::mark_read_only`) runs it under the reading
    // authorizer (with the allow-list policy, that policy without its writes).
    let read_only = request.is_read_only();
    let authorizer = match &allow_list {
        Some(allow) => authorizer_for(context.fixed_read_only() || read_only, Some(&allow.policy)),
        None => authorizer_for(read_only, None),
    };
    let cancel = CancelToken::new();
    let _run = context.register_run(
        run_id.map(|id| id.to_string()).as_deref(),
        cancel.clone(),
        RunKind::Query,
        Some(&script),
    )?;
    // An unknown query is refused like an unselected one: the answer does not tell which saved
    // queries exist.
    fn offered(
        s: &graphersal_session::Session,
        allow_list: &Option<Arc<crate::context::AllowList>>,
        name: &str,
    ) -> Result<(), HttpError> {
        if let Some(allow) = allow_list {
            let offered = s
                .offers_saved_query(name, &allow.selection)
                .map_err(HttpError::from)?;
            if !offered {
                return Err(HttpError::coded(
                    codes::NOT_OFFERED,
                    format!("the saved query \"{name}\" is not offered by this server"),
                ));
            }
        }
        Ok(())
    }
    let answer = if context.has_readers() {
        // A reader runs a GQL query that reads (`Context::call_reading`), under the reading
        // authorizer: the request's own authorizer for every read.
        let reading = match &allow_list {
            Some(allow) => authorizer_for(true, Some(&allow.policy)),
            None => authorizer_for(true, None),
        };
        let input = Arc::new((name, params, options, allow_list));
        let read_input = input.clone();
        let read_cancel = cancel.clone();
        context.call_reading(
            move |s| {
                let (name, params, options, allow_list) = &*read_input;
                if let Err(err) = offered(s, allow_list, name) {
                    return Some(Err(err));
                }
                s.run_saved_query_text_reading(name, params, options, reading, &read_cancel)
                    .map(Ok)
            },
            move |s| {
                let (name, params, options, allow_list) = &*input;
                offered(s, allow_list, name)?;
                Ok(s.run_saved_query_text(name, params, options, authorizer, &cancel))
            },
        )??
    } else {
        context.call(move |s| -> Result<ApiAnswer, HttpError> {
            offered(s, &allow_list, &name)?;
            Ok(s.run_saved_query_text(&name, &params, &options, authorizer, &cancel))
        })??
    };
    Ok(query_response(context, answer, run_id))
}

/// `POST /api/v1/gql` `{query, params?, options?, run_id?}` (`QueryRequest`; an unknown key, also
/// in `options`, is `400` `0004`): one run of the GQL query `query` with the parameters `params`
/// (an object, `$name` reads the entry `name`; absent or `null`: none), answered like `POST
/// /api/v1/query`, with `columns` (the `RETURN` names). `options` are the `QueryOptions`
/// (`profile`, `profile_types`, `spelling`, `limit`, `timeout_ms`). ONE unit like `POST
/// /api/ui/execute`, under the playground's authorizer (a request the host marked read-only: the
/// reading one); a run of its own kind (`gql`) in the run registry, named by its call text
/// `g.gql("..", #{..})` (`gql_call_text`). It runs on the session's client path
/// (`Session::run_gql_text`): the query runs as that call text would (as the playground's GQL
/// tabs and the MCP `gql` tool run it: same units, presets, typing of the parameters), without
/// parsing any Rhai text, and the answer is written once, rows included.
fn run_gql(context: &Arc<Context>, request: &mut Request) -> Result<Response, HttpError> {
    let QueryRequest {
        query,
        params,
        options,
        run_id,
        ..
    } = QueryRequest::from_json_text(&request.text_body()?)?;
    // The call text names the run for the run observer (and refuses a parameter no Rhai
    // literal holds before anything is queued).
    let script = graphersal_session::queries::gql_call_text(&query, &params)?;
    let cancel = CancelToken::new();
    let _run = context.register_run(
        run_id.map(|id| id.to_string()).as_deref(),
        cancel.clone(),
        RunKind::Gql,
        Some(&script),
    )?;
    // A request marked read-only reads only (`Request::mark_read_only`).
    let authorizer = authorizer_for(request.is_read_only(), None);
    let answer = if context.has_readers() && !crate::readers::gql_may_write(&query) {
        // A reader runs it when its plan reads (`Context::call_reading`), under the reading
        // authorizer: the request's own authorizer for every read.
        let reading = authorizer_for(true, None);
        let input = Arc::new((query, params, options));
        let read_input = input.clone();
        let read_cancel = cancel.clone();
        context.call_reading(
            move |s| {
                let (query, params, options) = &*read_input;
                s.run_gql_text_reading(query, params, options, reading, &read_cancel)
            },
            move |s| {
                let (query, params, options) = &*input;
                s.run_gql_text(query, params, options, authorizer, &cancel)
            },
        )?
    } else {
        context.call(move |s| s.run_gql_text(&query, &params, &options, authorizer, &cancel))?
    };
    Ok(query_response(context, answer, run_id))
}

/// `POST /api/v1/gremlin` `{query, params?, options?, run_id?}` (`QueryRequest`, as `POST
/// /api/v1/gql`): one run of the Gremlin text `query` (a script of the Rhai DSL) with the
/// parameters `params` (an object: each entry is a script variable of its name, all of them the
/// map `params`; absent or `null`: none), answered like `POST /api/v1/query`. A value is never
/// spliced into the text, and the text is parsed once per session thread
/// (`Session::run_gremlin_text`: the client path, the answer written once, rows included). Same
/// access as `POST /api/v1/gql`: ONE unit under the playground's authorizer (a request the host
/// marked read-only: the reading one), not offered in allow-list mode (`ALLOW_LISTED`); a run of
/// kind `query` in the run registry, named by the text itself (the parameters are not part of
/// it).
fn run_gremlin(context: &Arc<Context>, request: &mut Request) -> Result<Response, HttpError> {
    let QueryRequest {
        query,
        params,
        options,
        run_id,
        ..
    } = QueryRequest::from_json_text(&request.text_body()?)?;
    let cancel = CancelToken::new();
    let _run = context.register_run(
        run_id.map(|id| id.to_string()).as_deref(),
        cancel.clone(),
        RunKind::Query,
        Some(&query),
    )?;
    // A request marked read-only reads only (`Request::mark_read_only`).
    let authorizer = authorizer_for(request.is_read_only(), None);
    let answer = context
        .call(move |s| s.run_gremlin_text(&query, &params, &options, authorizer, &cancel))?;
    Ok(query_response(context, answer, run_id))
}

/// One of the three OpenAPI descriptions of this HTTP API (beside the crate's manifest):
/// `openapi.json` (public data access, `/openapi.json`, `/api/v1/openapi.json` and the deprecated
/// `/api/openapi.json`), `openapi-admin.json` (public database management, `/openapi-admin.json`,
/// `/api/v1/openapi-admin.json`), `openapi-ui.json` (UI-internal, not public; `/openapi-ui.json`,
/// `/api/ui/openapi.json`), with this crate's version in `info.version` (the files carry the
/// same; the CLI's `server_tests.rs` checks it and that every route is described).
fn openapi(file: ApiClass) -> Value {
    let text = match file {
        ApiClass::Data => include_str!("../../openapi.json"),
        ApiClass::Admin => include_str!("../../openapi-admin.json"),
        ApiClass::Ui => include_str!("../../openapi-ui.json"),
    };
    let mut spec: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    if let Some(info) = spec.get_mut("info").and_then(Value::as_object_mut) {
        info.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    }
    spec
}

/// `GET /api/info` `openapi_files`: the paths of the three OpenAPI descriptions under `mount`.
fn openapi_files(mount: Option<&str>) -> Value {
    let mount = mount.unwrap_or("");
    json!({
        "data": format!("{mount}/openapi.json"),
        "admin": format!("{mount}/openapi-admin.json"),
        "ui": format!("{mount}/openapi-ui.json"),
    })
}

/// `GET /api/info` `api_paths`: where the public (`v1`) and the UI-internal (`ui`) endpoints
/// live under `mount`. `api`'s number (`graphersal-database/1`) is the major version of `v1`.
fn api_paths(mount: Option<&str>) -> Value {
    let mount = mount.unwrap_or("");
    json!({ "v1": format!("{mount}/api/v1"), "ui": format!("{mount}/api/ui") })
}

/// `GET /api/info`: what the UI needs to switch to this server; answered without the session.
fn info(context: &Context) -> Value {
    let mut info = info_fields(context);
    // The read-only serving mode: the queue's settings and load (only then, so the read-write
    // server's answer is unchanged).
    if let Some(queue) = context.queue() {
        info["serving"] = queue.status();
    }
    info
}

/// What this context offers beyond the always-present data API, `GET /api/info`
/// `capabilities`: only what the context really serves (a host adds its own through
/// [`crate::Hooks::add_info`]). An allow-list context offers saved queries only.
fn capabilities(context: &Context) -> Value {
    let mut list = vec!["saved_queries", "typed_values"];
    if context.allow_list.is_none() {
        list.extend(["gql", "gremlin", "schema", "vectors", "cancel", "if_match"]);
        if context.store.is_some() {
            list.push("store");
        }
        if !mcp::status(context).is_null() {
            list.push("mcp");
        }
        if context.admin_runs.is_some() {
            list.push("admin_runs");
        }
    }
    json!(list)
}

/// The fields of `GET /api/info` every server answers, plus the host's ([`crate::Hooks`]).
fn info_fields(context: &Context) -> Value {
    let hide_versions = context.hide_versions || request_hide_versions();
    let mut server = json!({
        // The host's name (`ContextBuilder::server_name`); nothing recognizes a host by it.
        "name": context.server_name.as_deref().unwrap_or(DEFAULT_SERVER_NAME),
    });
    let database_read_only = context.is_read_only();
    let mut info = json!({
        // The API marker the playground recognizes a Graphersal host by.
        "api": API,
        "api_version": API_VERSION,
        "server": server,
        "capabilities": capabilities(context),
        // A development server (`ContextBuilder::dev`): the UI shows its DEV badge.
        "dev": context.dev,
        // The OpenAPI description of the public data-access API; all three
        // files and the API's path prefixes are in `openapi_files` and `api_paths`.
        "openapi": "/openapi.json",
        "openapi_files": openapi_files(context.mount_path.as_deref()),
        "api_paths": api_paths(context.mount_path.as_deref()),
        // The host installs the counting allocator (`ContextBuilder::memory_tracked`).
        "memory_tracked": context.memory_tracked,
        "source": context.source.as_ref().map(|p| p.display().to_string()),
        "saveable": context.source.is_some(),
        // The --schema file the graph was loaded with.
        "schema_source": context.schema_source.as_ref().map(|p| p.display().to_string()),
        // A Store directory: the UI shows its panel (GET /api/v1/store).
        "store": context.store.as_ref().map(|s| s.location()),
        // A damaged store opened read-only: the UI shows a banner and the damage report.
        "maintenance": context.store.as_ref().and_then(|s| s.maintenance()).map(damage_value),
        // Damage found on disk while the store is open (a backup, a checkpoint, verify): a
        // banner; read-only when the store's damage policy is `maintenance`.
        "damage_found": match context.store.as_ref() {
            None => Value::Null,
            Some(store) => found_damage_value(&**store)
                .unwrap_or_else(|err| json!({ "error": err.to_string() })),
        },
        // A backup directory opened read-only: the UI shows a banner and offers nothing that
        // writes (restore is a CLI operation).
        "backup": context.store.as_ref().and_then(|s| {
            s.backup_marker().map(|m| backup_value(&m, &s.location()))
        }),
        // Where the store lives: on disk here (the browser keeps its stores in memory).
        "store_memory": false,
        // A read-only view of a past state of the store (POST /api/v1/store/view): the UI shows a
        // banner with "Back to the live graph".
        "view": store::current_view(context),
        // The limits every query runs under (from the command line, or as the host changed
        // them at run time: Context::set_presets).
        "presets": context.presets.value(),
        // Read-only for THIS request: the database mode (below) or a request the host marked
        // read-only (Request::mark_read_only): every write of the request is refused.
        "read_only": database_read_only || request_read_only(),
        // The database's own mode: --read-only (or a Store this process may not write), or the
        // runtime read-only toggle on (ContextBuilder::runtime_read_only).
        "database_read_only": database_read_only,
        // The MCP endpoint (`--mcp`): `{read_only, endpoint, client}`, or null.
        "mcp": mcp::status(context),
    });
    if !hide_versions {
        info["engine_version"] = json!(VERSION);
        server["version"] = json!(context.server_version.as_deref().unwrap_or(VERSION));
        info["server"] = server;
    }
    // The allow-list mode (`ContextBuilder::api_allow_list`): the page uses only `info`,
    // `changes` and `query`; absent otherwise, so a full server's answer is unchanged.
    if context.allow_list.is_some() {
        info["api_mode"] = json!("allow-list");
    }
    // The playground UI profile (`ContextBuilder::ui_profile`); absent without one, so the
    // answer of a host that sets none is unchanged.
    if let Some(profile) = &context.ui_profile {
        info["ui_profile"] = profile.clone();
    }
    // The URL prefix the host serves this context under (`ContextBuilder::mount_path`); absent
    // at the root, so the answer of a host that mounts nothing is unchanged.
    if let Some(mount) = &context.mount_path {
        info["mount_path"] = json!(mount);
        info["openapi"] = json!(format!("{mount}/openapi.json"));
    }
    // The run administration (`ContextBuilder::admin_runs`): the playground shows its panel;
    // absent while it is off, so the answer of a host that does not turn it on is unchanged.
    if let Some(admin) = &context.admin_runs {
        info["admin_runs"] = json!({ "token_required": admin.token.is_some() });
    }
    context.hooks.add_info(context, &mut info);
    info
}

/// `GET /api/v1/changes`: the change feed (`{version, commit_seq, recent: [{version, by,
/// commit_seq}]}`, a change of another identity than the request's without its client:
/// `Feed::to_value`) plus what the top bar shows live (`view`, `mcp`); answered without the
/// session, so a page polls it cheaply while a query runs.
fn changes(context: &Context) -> Value {
    let mut answer = context
        .feed
        .lock()
        .map(|feed| feed.to_value(CLIENT.with(|c| c.borrow().identity.clone()).as_deref()))
        .unwrap_or_else(|_| json!({}));
    answer["view"] = store::current_view(context);
    answer["mcp"] = mcp::status(context);
    // Read-only now (it changes at run time: ContextBuilder::runtime_read_only), or for this
    // request (Request::mark_read_only).
    answer["read_only"] = json!(context.is_read_only() || request_read_only());
    // Damage found while the store is open: the banner appears without a reload.
    answer["damage_found"] = match context.store.as_ref() {
        None => Value::Null,
        Some(store) => {
            found_damage_value(&**store).unwrap_or_else(|err| json!({ "error": err.to_string() }))
        }
    };
    answer
}

/// A binary download.
fn download(bytes: Vec<u8>, file_name: &str) -> Response {
    Response::new(200, bytes)
        .with_header("Content-Type", "application/octet-stream")
        .with_header(
            "Content-Disposition",
            &format!("attachment; filename=\"{file_name}\""),
        )
        .with_header("Cache-Control", "no-store")
        .with_header("X-Content-Type-Options", "nosniff")
}

/// The `warning` of a "Save to file" that could not keep the stored schema: GraphML and GraphSON
/// do not carry it, and the server was started without `--schema FILE`.
const SCHEMA_NOT_SAVED_WARNING: &str = "the schema is not part of a GraphML/GraphSON file: \
     download it with Save schema, or start the server with --schema FILE";

/// "Save to file": writes the graph back to its `--graph` file in the file's format, and the
/// stored schema back to the `--schema` file when the server was started with one, each
/// atomically (a temporary file next to it, then a rename; both temporary files are written
/// before either is renamed). Without `--schema`, a GraphML/GraphSON save of a graph with a
/// schema answers a `warning` ([`SCHEMA_NOT_SAVED_WARNING`]); no file is written beside the
/// graph implicitly. A `.gsnap` carries its schema itself.
fn save_to_source(context: &Context, path: PathBuf) -> Result<Value, HttpError> {
    let format = if GraphSource::is_snapshot_path(&path) {
        "gsnap"
    } else if GraphSource::is_graphson_path(&path) {
        "graphson"
    } else {
        "graphml"
    };
    let (bytes, mut saved) = context.call_fallible(move |s| match format {
        // The snapshot is lossless: the schema and the saved queries travel with the data.
        // The embedding models it serves too: this file is where they are kept.
        "gsnap" => s
            .save_snapshot_noting(graphersal::persist::ModelCopy::Include)
            .map(|(bytes, not_carried)| {
                let warnings: Vec<String> = not_carried
                    .iter()
                    .map(|blob| format!("the embedding model blob {blob} is not in the file"))
                    .collect();
                (bytes, json!({ "warnings": warnings }))
            }),
        "graphson" => s.save_graphson().map(text_save),
        _ => s.save_graphml().map(text_save),
    })?;
    let schema = saved["schema"].as_str().map(str::to_string);
    let schema_file = match (&context.schema_source, format) {
        // A cleared schema is written as the empty schema (`{}` = no schema), so the file keeps
        // matching the saved graph.
        (Some(schema_path), "graphson" | "graphml") => Some((
            schema_path.clone(),
            schema.clone().unwrap_or_else(|| "{}".to_string()),
        )),
        _ => None,
    };
    let graph_bytes = bytes.len();
    let mut files = vec![(path.clone(), bytes)];
    if let Some((schema_path, text)) = &schema_file {
        let mut text = text.clone();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        files.push((schema_path.clone(), text.into_bytes()));
    }
    write_files_atomically(&files)?;
    if let Some(map) = saved.as_object_mut() {
        map.remove("schema");
    }
    if format != "gsnap" && schema_file.is_none() && schema.is_some() {
        saved["warning"] = json!(SCHEMA_NOT_SAVED_WARNING);
    }
    if !saved["warnings"].is_array() {
        saved["warnings"] = json!([]);
    }
    saved["path"] = json!(path.display().to_string());
    saved["format"] = json!(format);
    saved["bytes"] = json!(graph_bytes);
    if let Some((schema_path, _)) = &schema_file {
        saved["schema_path"] = json!(schema_path.display().to_string());
    }
    Ok(saved)
}

/// Writes every `(path, bytes)` atomically: each to a temporary file next to it (synced), and
/// only when all are written, each renamed over its target. A failure removes the temporary
/// files that were not renamed yet.
fn write_files_atomically(files: &[(PathBuf, Vec<u8>)]) -> Result<(), HttpError> {
    let temp_of = |path: &Path| {
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        path.with_file_name(format!(
            ".{file_name}.graphersal-{}.tmp",
            std::process::id()
        ))
    };
    let temps: Vec<PathBuf> = files.iter().map(|(path, _)| temp_of(path)).collect();
    let cleanup = |from: usize| {
        for temp in &temps[from..] {
            let _ = std::fs::remove_file(temp);
        }
    };
    for ((path, bytes), temp) in files.iter().zip(&temps) {
        let written = std::fs::File::create(temp).and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        });
        if let Err(err) = written {
            cleanup(0);
            return Err(HttpError::coded(
                codes::INTERNAL_ERROR,
                format!("cannot write '{}': {err}", path.display()),
            ));
        }
    }
    for (index, ((path, _), temp)) in files.iter().zip(&temps).enumerate() {
        if let Err(err) = std::fs::rename(temp, path) {
            cleanup(index);
            return Err(HttpError::coded(
                codes::INTERNAL_ERROR,
                format!("cannot write '{}': {err}", path.display()),
            ));
        }
    }
    Ok(())
}

/// Splits a session's text save (`{text, schema, warnings, ..}`) into the file bytes and the
/// rest of the answer.
fn text_save(mut saved: Value) -> (Vec<u8>, Value) {
    let text = saved["text"]
        .as_str()
        .unwrap_or_default()
        .as_bytes()
        .to_vec();
    if let Some(map) = saved.as_object_mut() {
        map.remove("text");
    }
    (text, saved)
}

// The largest run id: 2^53 - 1, the largest integer every JSON reader keeps exactly.
use graphersal_session::envelope::MAX_RUN_ID;

/// The client's own id of a run (`run_id` of `POST /api/ui/execute` and
/// `/api/v1/cancel` and of the query endpoints, `graphersal_session::QueryRequest`):
/// an integer from 0 to 2^53 - 1 (a client's increasing sequence), or absent. A string or any
/// other number is `1041`.
fn run_id_of(body: &Value) -> Result<Option<u64>, HttpError> {
    let found = body.get("run_id");
    match found {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.as_u64().is_some_and(|id| id <= MAX_RUN_ID) => Ok(n.as_u64()),
        Some(_) => Err(HttpError::coded(
            codes::INVALID_RUN_ID,
            format!("run_id must be an integer from 0 to {MAX_RUN_ID}"),
        )),
    }
}

/// `answer` (a JSON object as text) with the client's `run_id` echoed as its first member; an
/// answer without a run id, or one that is not an object, is returned as it is.
fn with_run_id(answer: String, run_id: Option<u64>) -> String {
    let Some(id) = run_id else {
        return answer;
    };
    let Some(start) = answer.find('{') else {
        return answer;
    };
    if !answer[..start].trim().is_empty() {
        return answer;
    }
    let rest = answer[start + 1..].trim_start();
    let sep = if rest.starts_with('}') { "" } else { "," };
    format!("{{\"run_id\":{id}{sep}{}", &answer[start + 1..])
}

/// The `run_id` of a `POST /api/v1/cancel`: its body is optional (a Stop without one cancels all
/// the client's runs), and read only when sent as JSON.
fn cancel_run_id(request: &mut Request) -> Result<Option<u64>, HttpError> {
    let json_type = request.header("Content-Type").is_some_and(|t| {
        t.trim_start()
            .to_ascii_lowercase()
            .starts_with("application/json")
    });
    if !json_type {
        return Ok(None);
    }
    let text = request.text_body()?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let body: Value = serde_json::from_str(&text).map_err(|err| {
        HttpError::coded(codes::MALFORMED_JSON, format!("malformed JSON body: {err}"))
    })?;
    if !body.is_object() {
        return Err(HttpError::bad_request("the body must be a JSON object"));
    }
    // Unknown keys are refused: an old client's `runId` must not turn into "cancel every run".
    if let Some(unknown) = body
        .as_object()
        .and_then(|map| map.keys().find(|key| key.as_str() != "run_id"))
    {
        return Err(crate::Problem::new(
            codes::UNKNOWN_FIELD,
            format!("unknown field \"{unknown}\": the body takes only run_id"),
        )
        .with_help("Every key of the HTTP API is snake_case: send {\"run_id\": 7}.")
        .with_detail_field("field", Value::String(unknown.clone()))
        .into());
    }
    run_id_of(&body)
}

fn query_value(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

/// A text query parameter, percent-decoded (`+` is a space); `None` when absent or empty.
fn query_text(query: &str, key: &str) -> Option<String> {
    query_value(query, key)
        .and_then(|v| percent_decode(&v.replace('+', " ")))
        .filter(|v| !v.is_empty())
}

/// The `name` of a JSON body (a saved query's name).
fn body_name(body: &Value) -> Result<String, HttpError> {
    body.get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .ok_or_else(|| HttpError::bad_request("expected {\"name\": \"<saved query>\", ...}"))
}

fn query_number(query: &str, key: &str) -> Option<usize> {
    query_value(query, key).and_then(|v| v.parse().ok())
}

/// The `200` answer of a JSON wire method of the session (`{ok, ...}`), or the problem of
/// its in-band failure (`{ok: false, error | errors, code?}`,
/// `graphersal_session::problem::of_failure_answer`): the public endpoints answer every
/// failure with its status and problem document, field errors as `details.errors`.
fn answer(body: Value) -> Result<Response, HttpError> {
    match graphersal_session::problem::of_failure_answer(&body) {
        Some(problem) => Err(HttpError::from(problem)),
        None => value(body),
    }
}

/// `response` with `ETag: "<revision>"`.
fn with_etag(response: Response, revision: &str) -> Response {
    response.with_header("ETag", &format!("\"{revision}\""))
}

/// The precondition of a write from its `If-Match` (one entity tag, weak or strong, or `*`) or
/// `If-None-Match: *` header; without one the last write wins ([`Precondition::None`]).
fn precondition_of(request: &Request) -> Result<Precondition, HttpError> {
    let tag = |header: &str| -> Result<Option<String>, HttpError> {
        let Some(raw) = request.header(header) else {
            return Ok(None);
        };
        let raw = raw.trim();
        if raw.contains(',') {
            return Err(HttpError::bad_request(format!(
                "{header} names one revision: send the ETag of the document as read"
            )));
        }
        let raw = raw.strip_prefix("W/").unwrap_or(raw);
        Ok(Some(raw.trim_matches('"').to_string()))
    };
    if let Some(tag) = tag("If-Match")? {
        return Ok(if tag == "*" {
            Precondition::Exists
        } else {
            Precondition::Match(tag)
        });
    }
    match tag("If-None-Match")? {
        None => Ok(Precondition::None),
        Some(tag) if tag == "*" => Ok(Precondition::NoneMatchAny),
        Some(_) => Err(HttpError::bad_request(
            "If-None-Match accepts only * (create only when absent)",
        )),
    }
}

fn value(mut body: Value) -> Result<Response, HttpError> {
    if PUBLIC_ANSWER.get() {
        strip_ok(&mut body);
    }
    Ok(Response::json(200, &body))
}

thread_local! {
    /// Whether the endpoint being served is public (`/api/v1/...`): its success answers carry no
    /// `ok` member (a failure is a problem with its status). The session's answers keep their
    /// in-band `ok` for the playground (`/api/ui/...`, the WebAssembly engine).
    static PUBLIC_ANSWER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Removes the in-band `ok: true` of a session answer from a public success answer: at the
/// top and in the objects of its lists (a failure never gets here: [`answer`] turned it into a
/// problem). Data inside the answer is never touched.
fn strip_ok(body: &mut Value) {
    let Value::Object(map) = body else { return };
    if map.get("ok") == Some(&Value::Bool(true)) {
        map.remove("ok");
    }
    for member in map.values_mut() {
        if let Value::Array(items) = member {
            for item in items {
                if let Value::Object(entry) = item {
                    if entry.get("ok") == Some(&Value::Bool(true)) {
                        entry.remove("ok");
                    }
                }
            }
        }
    }
}

/// A static file of the UI directory. The path is percent-decoded, must not contain `..`, and
/// must canonicalize to a file inside `root`; a directory serves its `index.html`.
fn serve_static(ui: &Ui, path: &str) -> Result<Response, HttpError> {
    let not_found = || HttpError::coded(codes::NOT_FOUND, format!("not found: {path}"));
    let decoded = percent_decode(path).ok_or_else(not_found)?;
    let (bytes, name) = ui
        .read(decoded.trim_start_matches('/'))
        .ok_or_else(not_found)?;
    Ok(Response::new(200, bytes)
        .with_header("Content-Type", content_type(Path::new(&name)))
        .with_header("Cache-Control", "no-store")
        .with_header("X-Content-Type-Options", "nosniff"))
}

fn percent_decode(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = path.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("wasm") => "application/wasm",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("md") | Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding_and_content_types() {
        assert_eq!(percent_decode("/a%20b.js").as_deref(), Some("/a b.js"));
        assert_eq!(percent_decode("/%2e%2e/x").as_deref(), Some("/../x"));
        assert_eq!(percent_decode("/bad%2"), None);
        assert_eq!(
            content_type(Path::new("x.mjs")),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type(Path::new("x.unknown")),
            "application/octet-stream"
        );
    }

    #[test]
    fn query_parameters() {
        assert_eq!(
            query_number("maxNodes=30&maxEdges=40", "maxEdges"),
            Some(40)
        );
        assert_eq!(
            query_value("format=graphml", "format").as_deref(),
            Some("graphml")
        );
        assert_eq!(query_value("", "format"), None);
    }
}
