//! The versioned paths of the HTTP API (user decision 2026-12-01): the public endpoints under
//! `/api/v1/` (described by `openapi.json`, data access, and `openapi-admin.json`, database
//! management), the endpoints only Graphersal's own UI uses under `/api/ui/` (unversioned,
//! `openapi-ui.json`, no compatibility promise). The former `/api/<endpoint>` paths stay served
//! as deprecated aliases: the same answer plus the headers `Deprecation` (RFC 9745) and
//! `Link: <successor>; rel="successor-version"`. `GET /api/info` is the exception: the
//! version-neutral discovery endpoint, served unversioned without deprecation (and at
//! `/api/v1/info`).
//!
//! ONE table ([`class_of`]) says which file an endpoint belongs to; the tests check it against
//! the three OpenAPI files and the router's arms.

use crate::http::Response;

/// The release in which the unversioned `/api/...` paths were deprecated (OpenAPI
/// `x-deprecated-since`; the tests check every alias of the files carries it).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const DEPRECATED_SINCE: &str = "0.11.0";

/// The `Deprecation` header of a deprecated alias: the RELEASE DATE of [`DEPRECATED_SINCE`]
/// (RFC 9745 allows only a date there: a structured-field date, `@` and Unix seconds; the
/// version stays in the OpenAPI files' `x-deprecated-since`). A release step
/// (`book/src/for_developers/release_plan.md`) sets it to the release date of the release that
/// first ships the deprecation; until 0.11.0 is released it holds 2026-12-01T00:00:00Z, the day
/// the versioned paths were decided.
pub(crate) const DEPRECATION_HEADER: &str = "@1796083200";

/// Which OpenAPI file (and so which path prefix) an endpoint belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApiClass {
    /// Public data access and query profiling (`openapi.json`, `/api/v1/`).
    Data,
    /// Public database management (`openapi-admin.json`, `/api/v1/`).
    Admin,
    /// Only Graphersal's own UI (`openapi-ui.json`, `/api/ui/`): not a public API.
    Ui,
}

impl ApiClass {
    /// The path prefix the endpoints of this class are served under (without the mount).
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            ApiClass::Data | ApiClass::Admin => "/api/v1/",
            ApiClass::Ui => "/api/ui/",
        }
    }
}

/// The class of the API endpoint `endpoint` (the path after the prefix, e.g. `gql`,
/// `store/backup`, `ai/conversations/7/events`), or `None` for an endpoint the core does not
/// classify (a host's own extra route other than the AI Chat). Independent of the method.
pub(crate) fn class_of(endpoint: &str) -> Option<ApiClass> {
    use ApiClass::{Admin, Data, Ui};
    let class = match endpoint {
        "info" | "changes" | "cancel" | "graph" | "execute" | "query" | "gql" | "statistics"
        | "schema" | "schema/stored" | "element" | "queries" | "queries/get" => Data,
        "graph-view" | "graph-filter-query" | "neighbourhood" | "sample" | "meta-graph"
        | "layout" | "layout/step" | "layout/cancel" | "completions" | "token-values"
        | "element/edit" | "element/update" | "element/labels" | "element/create"
        | "element/delete" | "queries/preview" | "queries/call-text" | "ai" => Ui,
        "mcp/stats"
        | "memory"
        | "memory/report"
        | "workload"
        | "journal"
        | "export"
        | "save"
        | "layer/diff"
        | "layer/reset"
        | "schema/infer"
        | "schema/view"
        | "schema/set"
        | "schema/patch"
        | "schema/validate"
        | "schema/validate-patch"
        | "schema/diff"
        | "queries/define"
        | "queries/drop"
        | "queries/move"
        | "catalog/export"
        | "catalog/load"
        | "compression"
        | "indexes"
        | "jobs"
        | "advise"
        | "store" => Admin,
        _ if endpoint.starts_with("ai/") => Ui,
        _ if [
            "compression/",
            "indexes/",
            "jobs/",
            "advise/",
            "store/",
            "admin/",
        ]
        .iter()
        .any(|prefix| endpoint.starts_with(prefix)) =>
        {
            Admin
        }
        _ => return None,
    };
    Some(class)
}

/// How a request named its endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathForm {
    /// `/api/v1/<endpoint>`.
    V1,
    /// `/api/ui/<endpoint>`.
    Ui,
    /// `/api/<endpoint>`: the unversioned form of 0.10 and before (a deprecated alias).
    Legacy,
}

/// An `/api/` path split into its form and endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApiPath<'a> {
    /// How the path named the endpoint.
    pub(crate) form: PathForm,
    /// The endpoint (the path after `/api/`, `/api/v1/` or `/api/ui/`).
    pub(crate) endpoint: &'a str,
}

impl<'a> ApiPath<'a> {
    /// The parts of `path` when it starts with `/api/`, else `None`.
    pub(crate) fn parse(path: &'a str) -> Option<Self> {
        let rest = path.strip_prefix("/api/")?;
        let (form, endpoint) = if let Some(endpoint) = rest.strip_prefix("v1/") {
            (PathForm::V1, endpoint)
        } else if let Some(endpoint) = rest.strip_prefix("ui/") {
            (PathForm::Ui, endpoint)
        } else {
            (PathForm::Legacy, rest)
        };
        Some(ApiPath { form, endpoint })
    }

    /// The path the endpoint lives at when this form is the wrong one for it (a UI endpoint
    /// under `/api/v1/`, a public one under `/api/ui/`), for the `404`; `None` when the form
    /// serves it (an unclassified endpoint is served under every form: the host's routes).
    pub(crate) fn misplaced(&self) -> Option<String> {
        let class = class_of(self.endpoint)?;
        let wrong = match self.form {
            PathForm::V1 => class == ApiClass::Ui,
            PathForm::Ui => class != ApiClass::Ui,
            PathForm::Legacy => false,
        };
        wrong.then(|| format!("{}{}", class.prefix(), self.endpoint))
    }

    /// The successor path of a deprecated alias (without the mount): the classified endpoint
    /// in its versioned form when the request used the unversioned one; `None` otherwise and
    /// for `info` (the version-neutral discovery endpoint).
    pub(crate) fn successor(&self) -> Option<String> {
        if self.form != PathForm::Legacy || self.endpoint == "info" {
            return None;
        }
        let class = class_of(self.endpoint)?;
        Some(format!("{}{}", class.prefix(), self.endpoint))
    }
}

/// The OpenAPI files a context serves, by the path that names one: the root form
/// (`/openapi.json`, `/openapi-admin.json`, `/openapi-ui.json`), the versioned form
/// (`/api/v1/openapi.json`, `/api/v1/openapi-admin.json`, `/api/ui/openapi.json`) and the
/// deprecated `/api/openapi.json` (= `openapi.json`).
pub(crate) fn openapi_file_of(path: &str) -> Option<ApiClass> {
    match path {
        "/openapi.json" | "/api/v1/openapi.json" | "/api/openapi.json" => Some(ApiClass::Data),
        "/openapi-admin.json" | "/api/v1/openapi-admin.json" => Some(ApiClass::Admin),
        "/openapi-ui.json" | "/api/ui/openapi.json" => Some(ApiClass::Ui),
        _ => None,
    }
}

/// The root path of the OpenAPI file that describes the endpoints of `class` (and their
/// deprecated aliases).
pub(crate) fn openapi_file_path(class: ApiClass) -> &'static str {
    match class {
        ApiClass::Data => "/openapi.json",
        ApiClass::Admin => "/openapi-admin.json",
        ApiClass::Ui => "/openapi-ui.json",
    }
}

/// A deprecated alias: the path to call instead and the OpenAPI file that documents the
/// deprecation (both without the mount).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Deprecated {
    /// The successor path (`/api/v1/<endpoint>` or `/api/ui/<endpoint>`).
    pub(crate) successor: String,
    /// The root path of the OpenAPI file that lists the alias as deprecated.
    pub(crate) documented_in: &'static str,
}

/// The deprecation of a request path that is a deprecated alias (without the mount), or `None`:
/// `/api/<endpoint>` of a classified endpoint but `info`, and `/api/openapi.json`.
pub(crate) fn deprecated_successor(path: &str) -> Option<Deprecated> {
    if path == "/api/openapi.json" {
        return Some(Deprecated {
            successor: "/api/v1/openapi.json".to_string(),
            documented_in: openapi_file_path(ApiClass::Data),
        });
    }
    let api_path = ApiPath::parse(path)?;
    let successor = api_path.successor()?;
    let class = class_of(api_path.endpoint)?;
    Some(Deprecated {
        successor,
        documented_in: openapi_file_path(class),
    })
}

/// `response` with the deprecation headers of an alias, every path under `mount`: `Deprecation`
/// and ONE `Link` header with two links, the successor (`rel="successor-version"`) and the
/// OpenAPI file of this server that documents the deprecation (`rel="deprecation"`, RFC 9745:
/// a server-relative path, no external URL).
pub(crate) fn with_deprecation(
    response: Response,
    deprecated: &Deprecated,
    mount: &str,
) -> Response {
    let link = format!(
        "<{mount}{}>; rel=\"successor-version\", <{mount}{}>; rel=\"deprecation\"; \
         type=\"application/json\"",
        deprecated.successor, deprecated.documented_in
    );
    response
        .with_header("Deprecation", DEPRECATION_HEADER)
        .with_header("Link", &link)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_split_into_form_and_endpoint() {
        let parse = |p| ApiPath::parse(p).map(|a| (a.form, a.endpoint));
        assert_eq!(parse("/api/v1/gql"), Some((PathForm::V1, "gql")));
        assert_eq!(
            parse("/api/ui/graph-view"),
            Some((PathForm::Ui, "graph-view"))
        );
        assert_eq!(
            parse("/api/store/backup"),
            Some((PathForm::Legacy, "store/backup"))
        );
        assert_eq!(parse("/openapi.json"), None);
        assert_eq!(parse("/mcp"), None);
    }

    #[test]
    fn every_class_has_its_prefix_and_aliases_their_successor() {
        assert_eq!(class_of("gql"), Some(ApiClass::Data));
        assert_eq!(class_of("store/attic/fork"), Some(ApiClass::Admin));
        assert_eq!(class_of("admin/runs/cancel"), Some(ApiClass::Admin));
        assert_eq!(class_of("ai/conversations/1/events"), Some(ApiClass::Ui));
        assert_eq!(class_of("element"), Some(ApiClass::Data));
        assert_eq!(class_of("element/edit"), Some(ApiClass::Ui));
        assert_eq!(class_of("no-such"), None);
        let successor = |p| deprecated_successor(p).map(|d| d.successor);
        assert_eq!(successor("/api/gql").as_deref(), Some("/api/v1/gql"));
        assert_eq!(
            successor("/api/graph-view").as_deref(),
            Some("/api/ui/graph-view")
        );
        assert_eq!(
            successor("/api/openapi.json").as_deref(),
            Some("/api/v1/openapi.json")
        );
        assert_eq!(successor("/api/info"), None, "the discovery endpoint");
        assert_eq!(
            deprecated_successor("/api/store/backup").map(|d| d.documented_in),
            Some("/openapi-admin.json")
        );
        assert_eq!(
            deprecated_successor("/api/sample").map(|d| d.documented_in),
            Some("/openapi-ui.json")
        );
        assert_eq!(successor("/api/v1/gql"), None);
        assert_eq!(successor("/api/no-such"), None);
        assert_eq!(
            ApiPath::parse("/api/v1/graph-view").and_then(|a| a.misplaced()),
            Some("/api/ui/graph-view".to_string())
        );
        assert_eq!(
            ApiPath::parse("/api/ui/gql").and_then(|a| a.misplaced()),
            Some("/api/v1/gql".to_string())
        );
        assert_eq!(
            ApiPath::parse("/api/v1/gql").and_then(|a| a.misplaced()),
            None
        );
    }
}
