//! The admin access table (spec 2026-11-29-v2-central-admin-authz): every admin route is registered through
//! [`AdminRoutes`] together with its [`Access`], and one middleware ([`enforce`]) applied with `.route_layer`
//! authenticates and authorizes from that table before any handler runs. A route cannot exist without an entry.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{FromRequestParts, MatchedPath, Request, State};
use axum::handler::Handler;
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use kubeclaw_policy::Verb;
use kubeclaw_store::PrincipalId;

use super::{
    authenticated_principal_with_kind, require_admin_grant, AdminError, AdminState, Credential,
};

/// What a route requires of the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// No credential (`POST /v1/session` only).
    Public,
    /// Any valid credential. The string names the rule the handler enforces itself, if any.
    Authenticated {
        handler_enforced: Option<&'static str>,
    },
    /// A valid credential whose principal holds `verb` on `resource`.
    Grant { resource: &'static str, verb: Verb },
}

impl Access {
    /// `Grant` of `Verb::Read` on `resource`.
    pub const fn read(resource: &'static str) -> Self {
        Access::Grant {
            resource,
            verb: Verb::Read,
        }
    }

    /// `Grant` of `Verb::Admin` on `resource`.
    pub const fn admin(resource: &'static str) -> Self {
        Access::Grant {
            resource,
            verb: Verb::Admin,
        }
    }
}

/// One registered route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSpec {
    pub method: Method,
    pub path: &'static str,
    pub access: Access,
}

/// Builder: registers handlers on an axum router and records a [`RouteSpec`] for each (method, path).
pub(crate) struct AdminRoutes {
    router: Router<Arc<AdminState>>,
    specs: Vec<RouteSpec>,
}

macro_rules! method_fn {
    ($name:ident, $axum:ident, $method:expr) => {
        #[allow(dead_code)] // not every verb has a route yet
        pub(crate) fn $name<H, T>(mut self, path: &'static str, handler: H, access: Access) -> Self
        where
            H: Handler<T, Arc<AdminState>>,
            T: 'static,
        {
            self.router = self.router.route(path, $axum(handler));
            self.specs.push(RouteSpec {
                method: $method,
                path,
                access,
            });
            self
        }
    };
}

impl Default for AdminRoutes {
    fn default() -> Self {
        Self::new()
    }
}

impl AdminRoutes {
    pub(crate) fn new() -> Self {
        Self {
            router: Router::new(),
            specs: Vec::new(),
        }
    }

    method_fn!(get, get, Method::GET);
    method_fn!(post, post, Method::POST);
    method_fn!(put, put, Method::PUT);
    method_fn!(patch, patch, Method::PATCH);
    method_fn!(delete, delete, Method::DELETE);

    /// Combines two builders (routes and specs).
    pub(crate) fn merge(mut self, other: AdminRoutes) -> Self {
        self.router = self.router.merge(other.router);
        self.specs.extend(other.specs);
        self
    }

    #[cfg(test)]
    pub(crate) fn specs(&self) -> &[RouteSpec] {
        &self.specs
    }

    pub(crate) fn finish(self) -> (Router<Arc<AdminState>>, Vec<RouteSpec>) {
        (self.router, self.specs)
    }
}

/// What the middleware does with a request, decided from the table alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Public,
    /// Authenticate, no grant check.
    Authenticate,
    /// Authenticate, then require `verb` on `resource`.
    Grant { resource: &'static str, verb: Verb },
    /// The matched path has no table entry for this method: answered 405 with `Allow`. (Reachable: axum 0.7's `route_layer` also wraps
    /// the method-not-allowed fallback of a `MethodRouter`, so an unlisted method on a listed path reaches the middleware.)
    Miss,
}

/// The lookup the middleware consults: path template -> (method, access) entries. Lookups borrow; nothing is allocated per request.
#[derive(Clone)]
pub(crate) struct AccessTable {
    by_path: Arc<HashMap<&'static str, Vec<(Method, Access)>>>,
}

impl AccessTable {
    pub(crate) fn new(specs: &[RouteSpec]) -> Self {
        let mut by_path: HashMap<&'static str, Vec<(Method, Access)>> = HashMap::new();
        for s in specs {
            by_path
                .entry(s.path)
                .or_default()
                .push((s.method.clone(), s.access));
        }
        Self {
            by_path: Arc::new(by_path),
        }
    }

    /// The access for `method` on `path`; HEAD is looked up as GET.
    pub(crate) fn lookup(&self, method: &Method, path: &str) -> Option<Access> {
        let method = if method == Method::HEAD {
            &Method::GET
        } else {
            method
        };
        self.by_path
            .get(path)?
            .iter()
            .find(|(m, _)| m == method)
            .map(|(_, a)| *a)
    }
}

impl AccessTable {
    /// The `Allow` header value for `path` (a listed GET also allows HEAD).
    pub(crate) fn allow(&self, path: &str) -> String {
        let mut names: Vec<String> = self
            .by_path
            .get(path)
            .map(|v| v.iter().map(|(m, _)| m.as_str().to_string()).collect())
            .unwrap_or_default();
        if names.iter().any(|n| n == "GET") {
            names.push("HEAD".into());
        }
        names.sort();
        names.dedup();
        names.join(", ")
    }
}

/// The decision for `method` on the matched route `template`. Pure, so a table miss can be unit-tested without a router.
pub(crate) fn decide(table: &AccessTable, method: &Method, template: &str) -> Decision {
    match table.lookup(method, template) {
        None => Decision::Miss,
        Some(Access::Public) => Decision::Public,
        Some(Access::Authenticated { .. }) => Decision::Authenticate,
        Some(Access::Grant { resource, verb }) => Decision::Grant { resource, verb },
    }
}

/// State of the [`enforce`] layer.
#[derive(Clone)]
pub(crate) struct EnforceState {
    pub(crate) state: Arc<AdminState>,
    pub(crate) table: AccessTable,
}

/// Who the middleware authenticated; inserted into request extensions.
#[derive(Debug, Clone)]
pub(crate) struct Authed {
    pub principal: PrincipalId,
    pub credential: Credential,
}

#[async_trait::async_trait]
impl<S: Send + Sync> FromRequestParts<S> for Authed {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Authed>()
            .cloned()
            .ok_or_else(AdminError::internal)
    }
}

/// The routes a tool-call key may reach: `/v1/tool-calls*`, `GET /v1/session` (so a client can learn what it holds), `GET /v1/tools`
/// (the tools it may call, narrowed to its scope) and `GET /v1/openapi.json` (the static description of the API: the same for everyone,
/// nothing of the deployment in it). Nothing else:
/// the test `a_tool_key_reaches_only_its_routes` walks the whole route table.
pub(crate) fn tool_key_may_reach(method: &Method, template: &str) -> bool {
    template.starts_with(super::tool_call_api::PATH_PREFIX) || (method == Method::GET && matches!(template, "/v1/session" | "/v1/tools" | "/v1/openapi.json"))
}

/// Fail-closed access middleware; apply with `.route_layer` so unmatched paths stay 404. An unlisted method on a listed path is
/// answered 405 with `Allow` here, before authentication.
pub(crate) async fn enforce(State(st): State<EnforceState>, mut req: Request, next: Next) -> Response {
    let Some(template) = req.extensions().get::<MatchedPath>().map(|m| m.as_str()) else {
        return AdminError::internal().into_response();
    };
    let decision = decide(&st.table, req.method(), template);
    if decision == Decision::Miss {
        let mut resp = AdminError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "this route does not take that method",
        )
        .into_response();
        if let Ok(v) = HeaderValue::from_str(&st.table.allow(template)) {
            resp.headers_mut().insert(header::ALLOW, v);
        }
        return resp;
    }
    // A forwarded activity call that names another instance is refused before anything else (R11 decision 3 / ruling 2 (M7), active
    // mode only).
    if let Some(e) = super::activity_forward::wrong_instance(&st.state, req.headers(), template) {
        return e.into_response();
    }
    // A disabled activity hub answers 404 to everyone before authentication; the activity handlers re-check it (defence in depth).
    if let Some(e) = super::activity_api::pre_auth_gate(&st.state, template) {
        return e.into_response();
    }
    let grant = match decision {
        Decision::Public => return next.run(req).await,
        Decision::Authenticate | Decision::Miss => None,
        Decision::Grant { resource, verb } => Some((resource, verb)),
    };
    let (principal, credential) =
        match authenticated_principal_with_kind(&st.state, req.headers()).await {
            Ok(v) => v,
            Err(e) => return e.into_response(),
        };
    // A tool-call key (a key with a tool scope) authenticates the tool-call routes and nothing else: not the user's other reads, not
    // the runs API (a run would use tools the scope does not name), not key management.
    if matches!(credential, Credential::ApiKey { scope_of: Some(_), .. })
        && !tool_key_may_reach(req.method(), template)
    {
        return super::tool_call_api::key_scope_refusal().into_response();
    }
    if let Some((resource, verb)) = grant {
        if let Err(e) =
            require_admin_grant(st.state.policy.as_ref(), principal, resource, verb).await
        {
            return e.into_response();
        }
    }
    req.extensions_mut().insert(Authed {
        principal,
        credential,
    });
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_scan::non_test_code;

    fn auth() -> Access {
        Access::Authenticated {
            handler_enforced: None,
        }
    }

    async fn h() -> &'static str {
        "ok"
    }

    #[test]
    fn builder_records_specs_per_method() {
        let r = AdminRoutes::new()
            .get("/a", h, auth())
            .post("/a", h, Access::Public)
            .delete("/b/:id", h, auth());
        let got: Vec<_> = r
            .specs()
            .iter()
            .map(|s| (s.method.as_str().to_string(), s.path))
            .collect();
        assert_eq!(
            got,
            vec![
                ("GET".into(), "/a"),
                ("POST".into(), "/a"),
                ("DELETE".into(), "/b/:id")
            ]
        );
        let (_router, specs) = r.finish();
        assert_eq!(specs.len(), 3);
    }

    #[test]
    fn lookup_treats_head_as_get() {
        let specs = AdminRoutes::new()
            .get("/a", h, auth())
            .post("/a", h, Access::Public)
            .finish()
            .1;
        let t = AccessTable::new(&specs);
        assert_eq!(t.lookup(&Method::GET, "/a"), Some(auth()));
        assert_eq!(t.lookup(&Method::HEAD, "/a"), Some(auth()));
        assert_eq!(t.lookup(&Method::POST, "/a"), Some(Access::Public));
        assert_eq!(t.lookup(&Method::DELETE, "/a"), None);
        assert_eq!(t.lookup(&Method::GET, "/zzz"), None);
    }

    #[test]
    fn decide_maps_each_access_kind_and_a_miss() {
        let specs = AdminRoutes::new()
            .get("/a", h, auth())
            .post("/a", h, Access::Public)
            .put("/a", h, Access::admin("admin:users"))
            .finish()
            .1;
        let t = AccessTable::new(&specs);
        assert_eq!(decide(&t, &Method::GET, "/a"), Decision::Authenticate);
        assert_eq!(decide(&t, &Method::HEAD, "/a"), Decision::Authenticate);
        assert_eq!(decide(&t, &Method::POST, "/a"), Decision::Public);
        assert_eq!(
            decide(&t, &Method::PUT, "/a"),
            Decision::Grant {
                resource: "admin:users",
                verb: Verb::Admin
            }
        );
        assert_eq!(t.allow("/a"), "GET, HEAD, POST, PUT");
        // A listed path with an unlisted method (405 with Allow), and an unlisted path.
        assert_eq!(decide(&t, &Method::DELETE, "/a"), Decision::Miss);
        assert_eq!(decide(&t, &Method::GET, "/zzz"), Decision::Miss);
    }

    /// Every `.rs` file under src/admin (recursively) except the top-level access.rs: (path relative to src/admin, source).
    fn admin_sources() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, rel: &str, out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                let rel_name = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                if path.is_dir() {
                    walk(&path, &rel_name, out);
                } else if name.ends_with(".rs") && rel_name != "access.rs" {
                    out.push((rel_name, std::fs::read_to_string(&path).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin"),
            "",
            &mut out,
        );
        out.sort();
        out
    }

    /// Non-test code of `src` without comment lines, whitespace collapsed to single spaces.
    fn collapsed_code(src: &str) -> String {
        non_test_code(src)
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// (file, snippet prefix, exact number of occurrences in that file).
    type Allowed<'a> = &'a [(&'a str, &'a str, usize)];

    /// Route-registering calls in `src` (file `name`) that the allow-list does not cover, and allow-list entries whose count is wrong.
    fn route_registration_offences(name: &str, src: &str, allowed: Allowed) -> Vec<String> {
        // Blanks around dots and parens removed so `. route (` and a line break cannot hide a call.
        let norm = collapsed_code(src)
            .replace(" .", ".")
            .replace(". ", ".")
            .replace(" (", "(")
            .replace("( ", "(");
        let mut counts = vec![0usize; allowed.len()];
        let mut offences = Vec::new();
        for pat in [
            ".route(",
            ".route_service(",
            ".nest(",
            ".nest_service(",
            ".merge(",
            ".fallback(",
            ".fallback_service(",
            ".route_layer(",
            ".layer(",
            "Router::route(",
        ] {
            let mut from = 0;
            while let Some(i) = norm[from..].find(pat) {
                let at = from + i;
                from = at + pat.len();
                let rest = &norm[at..];
                match allowed
                    .iter()
                    .position(|(f, s, _)| *f == name && rest.starts_with(s))
                {
                    Some(k) => counts[k] += 1,
                    None => {
                        let end = rest.find(')').map(|e| e + 1).unwrap_or(rest.len());
                        offences.push(format!("{name}: {}", &rest[..end]));
                    }
                }
            }
        }
        for (k, (f, s, n)) in allowed.iter().enumerate() {
            if *f == name && counts[k] != *n {
                offences.push(format!("{name}: `{s}` appears {} times, allowed exactly {n}", counts[k]));
            }
        }
        offences
    }

    /// Spec A2: no admin source file may register routes or layers except through the builder.
    #[test]
    fn no_raw_route_registration_outside_the_builder() {
        // The router constructors in mod.rs: each snippet may appear exactly this many times.
        const ALLOWED: Allowed = &[
            ("mod.rs", ".merge(session_routes::routes())", 1),
            ("mod.rs", ".merge(openapi::routes())", 1),
            ("mod.rs", ".layer(axum::middleware::from_fn(openapi::check::layer))", 1),
            ("mod.rs", ".merge(api_key_routes::own_routes())", 1),
            ("mod.rs", ".merge(approval_api::routes())", 1),
            ("mod.rs", ".merge(notice_grant_routes::routes())", 1),
            ("mod.rs", ".merge(export_routes::routes())", 1),
            ("mod.rs", ".merge(agent_run_api::routes())", 1),
            ("mod.rs", ".merge(tool_call_api::routes())", 1),
            ("mod.rs", ".merge(discovery_routes::routes())", 1),
            ("mod.rs", ".merge(permissions_routes::routes())", 1),
            ("mod.rs", ".merge(watchers_routes::routes())", 1),
            ("mod.rs", ".merge(activity_api::routes())", 1),
            ("mod.rs", ".merge(access_grant_routes::routes())", 1),
            ("mod.rs", ".merge(delegated_api::routes())", 1),
            ("mod.rs", ".merge(delegated_approvals::routes())", 1),
            ("mod.rs", ".merge(delegated_activity::routes())", 1),
            ("mod.rs", ".merge(delegated_runs::routes())", 1),
            ("mod.rs", ".merge(delegated_audit::routes())", 1),
            ("mod.rs", ".merge(activity_api::stream_routes())", 1),
            ("mod.rs", ".merge(delegated_approvals::stream_routes())", 1),
            ("mod.rs", ".merge(delegated_activity::stream_routes())", 1),
            ("mod.rs", ".merge(run_events::routes())", 1),
            ("mod.rs", ".merge(run_events::stream_routes())", 1),
            ("mod.rs", ".merge(audit_export::stream_routes())", 1),
            ("mod.rs", ".merge(export_routes::stream_routes())", 1),
            ("mod.rs", ".merge(streams)", 1),
            ("mod.rs", ".merge(crate::net::healthz_router(health))", 1),
            ("mod.rs", ".route_layer(layer())", 2),
            ("mod.rs", ".layer(axum::middleware::from_fn_with_state(", 1),
            ("mod.rs", ".layer(axum::middleware::from_fn(envelope::seal))", 1),
        ];
        let mut offences = Vec::new();
        for (name, src) in admin_sources() {
            offences.extend(route_registration_offences(&name, &src, ALLOWED));
        }
        assert!(
            offences.is_empty(),
            "raw route registration outside access.rs: {offences:#?}"
        );
    }

    #[test]
    fn route_scanner_detects_violations() {
        let none: Allowed = &[];
        // After an item-level cfg(test) and inside a test module that must be ignored.
        let src = "struct A; impl A { #[cfg(test)] fn t(&self) {} fn r() -> Router { Router::new().route(\"/x\", get(h)) } }\n\
                   #[cfg(test)]\nmod tests { fn x() { Router::new().route(\"/ok\", get(h)); } }";
        assert_eq!(route_registration_offences("f.rs", src, none).len(), 1);
        // Broken across lines.
        let src = "fn r() { Router::new()\n    .\n    route\n    (\"/x\", get(h)); }";
        assert_eq!(route_registration_offences("f.rs", src, none).len(), 1);
        for call in [
            ".fallback(h)",
            ".fallback_service(s)",
            ".nest_service(\"/a\", s)",
            ".route_layer(l)",
            ".layer(l)",
            ".merge(r)",
            ".nest(\"/a\", r)",
            ".route_service(\"/a\", s)",
        ] {
            let src = format!("fn r() {{ x{call}; }}");
            assert_eq!(route_registration_offences("f.rs", &src, none).len(), 1, "{call}");
        }
        assert_eq!(
            route_registration_offences("f.rs", "fn r() { Router::route(a, \"/x\", m); }", none).len(),
            1
        );
        // Count-exact allow-list: one allowed, two present, is an offence; exactly one is not; zero is too.
        let allowed: Allowed = &[("f.rs", ".merge(streams)", 1)];
        assert!(route_registration_offences("f.rs", "fn r() { a.merge(streams); }", allowed).is_empty());
        assert_eq!(
            route_registration_offences("f.rs", "fn r() { a.merge(streams); b.merge(streams); }", allowed).len(),
            1
        );
        assert_eq!(route_registration_offences("f.rs", "fn r() {}", allowed).len(), 1);
        // A comment line is not code.
        assert!(route_registration_offences("f.rs", "// x.route(\"/a\", h)\nfn r() {}", none).is_empty());
    }

    /// The (file, enclosing fn) pairs of every call of `needle` in `src` (file `file`): comment lines and the test module are
    /// ignored, a `fn needle(` definition counts as a pair of its own.
    fn call_sites_in(file: &str, src: &str, needle: &str) -> std::collections::BTreeSet<(String, String)> {
        let norm = collapsed_code(src).replace(" (", "(");
        let mut out = std::collections::BTreeSet::new();
        let mut from = 0;
        while let Some(i) = norm[from..].find(needle) {
            let at = from + i;
            from = at + needle.len();
            // Whole identifier only (`_with_kind` suffixes and longer names are different functions).
            if norm[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            let head = &norm[..at];
            let enclosing = if head.ends_with("fn ") {
                needle.trim_end_matches('(').to_string()
            } else {
                let f = head.rfind("fn ").expect("a call outside any fn");
                let name = &head[f + 3..];
                name.split(['(', '<']).next().unwrap().to_string()
            };
            out.insert((file.to_string(), enclosing));
        }
        out
    }

    fn call_sites(needle: &str) -> std::collections::BTreeSet<(String, String)> {
        admin_sources()
            .iter()
            .flat_map(|(file, src)| call_sites_in(file, src, needle))
            .collect()
    }

    fn set(pairs: &[(&str, &str)]) -> std::collections::BTreeSet<(String, String)> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn call_site_scanner_detects_violations() {
        // After an item-level cfg(test), and broken across lines.
        let src = "struct A { #[cfg(test)] x: u8 }\nfn later() {\n    require_admin_grant\n    (p, r, v);\n}\n\
                   #[cfg(test)]\nmod tests { fn in_test() { require_admin_grant(p); } }";
        assert_eq!(
            call_sites_in("f.rs", src, "require_admin_grant("),
            set(&[("f.rs", "later")])
        );
        // Longer identifiers are other functions; a definition is a site of its own; comments are not code.
        let src = "fn require_admin_grant(a: u8) {}\nfn b() { require_admin_grant_with_kind(1); }\n// require_admin_grant(x)\n";
        assert_eq!(
            call_sites_in("f.rs", src, "require_admin_grant("),
            set(&[("f.rs", "require_admin_grant")])
        );
    }

    /// An in-handler authorization or authentication outside the middleware is a conscious exception. A new one must be added HERE and,
    /// for a second grant check on a Grant route, to `SECOND_CHECK_ROUTES` (and for a handler-enforced rule to `HANDLER_ENFORCED`)
    /// in `tests/admin_access_table.rs`, which pins the audit-row count and the access kind of each.
    #[test]
    fn in_handler_grant_checks_are_exactly_the_known_second_checks() {
        assert_eq!(
            call_sites("require_admin_grant("),
            set(&[
                ("channel_instance_routes.rs", "require_roles_for_oidc_override"),
                ("mod.rs", "require_admin_grant"),
                ("permissions_routes.rs", "holds_read"),
                ("permissions_routes.rs", "require_reads"),
                ("registry_routes.rs", "require_roles_for_mandatory_scope"),
                ("task_routes.rs", "task_tree_route"),
                ("volume_routes.rs", "may_add_classes"),
            ]),
            "update this list AND SECOND_CHECK_ROUTES / HANDLER_ENFORCED in tests/admin_access_table.rs"
        );
        assert_eq!(
            call_sites("authenticated_principal_with_kind("),
            set(&[
                ("mod.rs", "authenticated_principal_with_kind"),
                ("approval_api.rs", "approver"),
                ("activity_api.rs", "reader"),
                ("delegated_stream.rs", "session_check"),
                ("run_events.rs", "credential"),
            ]),
            "update this list AND HANDLER_ENFORCED in tests/admin_access_table.rs"
        );
    }
}
