//! The versioned paths of the HTTP API (user decision 2026-12-01): the public endpoints under
//! `/api/v1/` (described by `openapi.json`, data access, and `openapi-admin.json`, database
//! management), the endpoints only Graphersal's own UI uses under `/api/ui/` (unversioned,
//! `openapi-ui.json`, no compatibility promise). The former unversioned `/api/<endpoint>`
//! aliases were removed in 0.12.0 (the one-time in-place fix of the API): such a path answers
//! the problem `endpoint_moved` (0009) naming the versioned path. `GET /api/info` is the
//! exception: the version-neutral discovery endpoint, served unversioned (and at
//! `/api/v1/info`).
//!
//! ONE table ([`class_of`]) says which file an endpoint belongs to; the tests check it against
//! the three OpenAPI files and the router's arms.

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
        "info" | "changes" | "cancel" | "graph" | "query" | "gql" | "gremlin" | "statistics"
        | "schema/stored" | "schema/infer" | "indexes" | "queries" | "queries/get" => Data,
        "execute" | "element" | "schema" | "schema/view" | "graph-view" | "graph-filter-query"
        | "neighbourhood" | "sample" | "meta-graph" | "layout" | "layout/step"
        | "layout/cancel" | "completions" | "token-values" | "element/edit" | "element/update"
        | "element/labels" | "element/create" | "element/delete" | "queries/preview"
        | "queries/call-text" | "ai" => Ui,
        "mcp/stats"
        | "memory"
        | "memory/report"
        | "workload"
        | "journal"
        | "export"
        | "save"
        | "layer/diff"
        | "layer/reset"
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
    /// `/api/<endpoint>`: the unversioned form of 0.10 and before (removed in 0.12.0; only
    /// `info` is served, the rest answers `endpoint_moved`).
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
    /// under `/api/v1/`, a public one under `/api/ui/`, a classified one unversioned), for the `404`; `None` when the form
    /// serves it (an unclassified endpoint is served under every form: the host's routes).
    pub(crate) fn misplaced(&self) -> Option<String> {
        let class = class_of(self.endpoint)?;
        let wrong = match self.form {
            PathForm::V1 => class == ApiClass::Ui,
            PathForm::Ui => class != ApiClass::Ui,
            // Only the version-neutral `info` is served unversioned.
            PathForm::Legacy => self.endpoint != "info",
        };
        wrong.then(|| format!("{}{}", class.prefix(), self.endpoint))
    }
}

/// The OpenAPI files a context serves, by the path that names one: the root form
/// (`/openapi.json`, `/openapi-admin.json`, `/openapi-ui.json`), the versioned form
/// (`/api/v1/openapi.json`, `/api/v1/openapi-admin.json`, `/api/ui/openapi.json`).
pub(crate) fn openapi_file_of(path: &str) -> Option<ApiClass> {
    match path {
        "/openapi.json" | "/api/v1/openapi.json" => Some(ApiClass::Data),
        "/openapi-admin.json" | "/api/v1/openapi-admin.json" => Some(ApiClass::Admin),
        "/openapi-ui.json" | "/api/ui/openapi.json" => Some(ApiClass::Ui),
        _ => None,
    }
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
    fn every_class_has_its_prefix_and_old_paths_their_new_home() {
        assert_eq!(class_of("gql"), Some(ApiClass::Data));
        assert_eq!(class_of("store/attic/fork"), Some(ApiClass::Admin));
        assert_eq!(class_of("admin/runs/cancel"), Some(ApiClass::Admin));
        assert_eq!(class_of("ai/conversations/1/events"), Some(ApiClass::Ui));
        for ui in [
            "execute",
            "element",
            "schema",
            "schema/view",
            "element/edit",
        ] {
            assert_eq!(class_of(ui), Some(ApiClass::Ui), "{ui}");
        }
        for data in ["schema/stored", "schema/infer", "indexes"] {
            assert_eq!(class_of(data), Some(ApiClass::Data), "{data}");
        }
        assert_eq!(class_of("indexes/create"), Some(ApiClass::Admin));
        assert_eq!(class_of("no-such"), None);
        let moved = |p| ApiPath::parse(p).and_then(|a| a.misplaced());
        assert_eq!(moved("/api/gql").as_deref(), Some("/api/v1/gql"));
        assert_eq!(
            moved("/api/graph-view").as_deref(),
            Some("/api/ui/graph-view")
        );
        assert_eq!(moved("/api/info"), None, "the discovery endpoint");
        assert_eq!(moved("/api/no-such"), None);
        assert_eq!(
            moved("/api/v1/graph-view").as_deref(),
            Some("/api/ui/graph-view")
        );
        assert_eq!(moved("/api/ui/gql").as_deref(), Some("/api/v1/gql"));
        assert_eq!(moved("/api/v1/gql"), None);
        assert_eq!(
            openapi_file_of("/api/openapi.json"),
            None,
            "the alias is gone"
        );
    }
}
