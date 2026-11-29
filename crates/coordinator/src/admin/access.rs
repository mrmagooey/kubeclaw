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
    /// No credential (`POST /authenticate` only).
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
pub struct AdminRoutes {
    router: Router<Arc<AdminState>>,
    specs: Vec<RouteSpec>,
}

macro_rules! method_fn {
    ($name:ident, $axum:ident, $method:expr) => {
        pub fn $name<H, T>(mut self, path: &'static str, handler: H, access: Access) -> Self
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
    pub fn new() -> Self {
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
    pub fn merge(mut self, other: AdminRoutes) -> Self {
        self.router = self.router.merge(other.router);
        self.specs.extend(other.specs);
        self
    }

    pub fn specs(&self) -> &[RouteSpec] {
        &self.specs
    }

    pub fn finish(self) -> (Router<Arc<AdminState>>, Vec<RouteSpec>) {
        (self.router, self.specs)
    }
}

/// The lookup the middleware consults: (method, path template) -> access, plus the methods each path allows.
#[derive(Clone)]
pub struct AccessTable {
    by_route: Arc<HashMap<(Method, &'static str), Access>>,
    methods: Arc<HashMap<&'static str, Vec<Method>>>,
}

impl AccessTable {
    pub fn new(specs: &[RouteSpec]) -> Self {
        let mut by_route = HashMap::new();
        let mut methods: HashMap<&'static str, Vec<Method>> = HashMap::new();
        for s in specs {
            by_route.insert((s.method.clone(), s.path), s.access);
            methods.entry(s.path).or_default().push(s.method.clone());
        }
        Self {
            by_route: Arc::new(by_route),
            methods: Arc::new(methods),
        }
    }

    /// The access for `method` on `path`; HEAD is looked up as GET.
    pub fn lookup(&self, method: &Method, path: &str) -> Option<Access> {
        let method = if method == Method::HEAD {
            &Method::GET
        } else {
            method
        };
        let (p, _) = self.methods.get_key_value(path)?;
        self.by_route.get(&(method.clone(), *p)).copied()
    }

    /// The `Allow` header value for `path` (a listed GET also allows HEAD).
    pub fn allow(&self, path: &str) -> String {
        let mut names: Vec<String> = self
            .methods
            .get(path)
            .map(|m| m.iter().map(|m| m.as_str().to_string()).collect())
            .unwrap_or_default();
        if names.iter().any(|n| n == "GET") {
            names.push("HEAD".into());
        }
        names.sort();
        names.dedup();
        names.join(", ")
    }
}

/// State of the [`enforce`] layer.
#[derive(Clone)]
pub struct EnforceState {
    pub state: Arc<AdminState>,
    pub table: AccessTable,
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

/// Fail-closed access middleware; apply with `.route_layer` so unmatched paths stay 404.
pub async fn enforce(State(st): State<EnforceState>, mut req: Request, next: Next) -> Response {
    let Some(template) = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
    else {
        return AdminError::internal().into_response();
    };
    let Some(access) = st.table.lookup(req.method(), &template) else {
        let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
        if let Ok(v) = HeaderValue::from_str(&st.table.allow(&template)) {
            resp.headers_mut().insert(header::ALLOW, v);
        }
        return resp;
    };
    // A disabled activity hub answers 404 to everyone before authentication; the activity handlers re-check it (defence in depth).
    if let Some(e) = super::activity_api::pre_auth_gate(&st.state, &template) {
        return e.into_response();
    }
    let grant = match access {
        Access::Public => return next.run(req).await,
        Access::Authenticated { .. } => None,
        Access::Grant { resource, verb } => Some((resource, verb)),
    };
    let (principal, credential) =
        match authenticated_principal_with_kind(&st.state, req.headers()).await {
            Ok(v) => v,
            Err(e) => return e.into_response(),
        };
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
    fn lookup_treats_head_as_get_and_lists_allow() {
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
        assert_eq!(t.allow("/a"), "GET, HEAD, POST");
    }

    /// Spec A2: no admin source file may register routes except through the builder.
    #[test]
    fn no_raw_route_registration_outside_the_builder() {
        // (file, normalised snippet) pairs that are allowed: the router constructors' merges.
        const ALLOWED: &[(&str, &str)] = &[
            ("mod.rs", ".merge(approval_api::routes())"),
            ("mod.rs", ".merge(activity_api::routes())"),
            ("mod.rs", ".merge(approval_api::stream_routes())"),
            ("mod.rs", ".merge(activity_api::stream_routes())"),
            ("mod.rs", ".merge(streams)"),
            ("mod.rs", ".merge(crate::net::healthz_router())"),
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin");
        let mut offences = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if !name.ends_with(".rs") || name == "access.rs" {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            let src = src.split("#[cfg(test)]").next().unwrap();
            let norm: String = src.split_whitespace().collect::<Vec<_>>().join(" ");
            // Remove blanks around dots and parens so `. route (` and a line break cannot hide a call.
            let norm = norm
                .replace(" .", ".")
                .replace(". ", ".")
                .replace(" (", "(")
                .replace("( ", "(");
            for pat in [".route(", ".route_service(", ".nest(", ".merge("] {
                let mut from = 0;
                while let Some(i) = norm[from..].find(pat) {
                    let at = from + i;
                    let end = norm[at..]
                        .find(')')
                        .map(|e| at + e + 1)
                        .unwrap_or(norm.len());
                    let snippet = &norm[at..end];
                    // Compare allow-list entries by prefix up to the first ')' (nested calls keep their own parens).
                    let ok = ALLOWED
                        .iter()
                        .any(|(f, s)| *f == name && (snippet == *s || norm[at..].starts_with(s)));
                    if !ok {
                        offences.push(format!("{name}: {snippet}"));
                    }
                    from = at + pat.len();
                }
            }
        }
        assert!(
            offences.is_empty(),
            "raw route registration outside access.rs: {offences:#?}"
        );
    }

    /// The (file, enclosing fn) pairs of every call of `needle` in the admin sources except access.rs: comment lines and test modules
    /// are ignored, a `fn needle(` definition counts as a pair of its own.
    fn call_sites(needle: &str) -> std::collections::BTreeSet<(String, String)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin");
        let mut out = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let file = path.file_name().unwrap().to_string_lossy().to_string();
            if !file.ends_with(".rs") || file == "access.rs" {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            let src = src.split("#[cfg(test)]").next().unwrap();
            let code: String = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            let norm = code.split_whitespace().collect::<Vec<_>>().join(" ").replace(" (", "(");
            let mut from = 0;
            while let Some(i) = norm[from..].find(needle) {
                let at = from + i;
                from = at + needle.len();
                // Whole identifier only (`_with_kind` suffixes and longer names are different functions).
                if norm[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_') {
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
                out.insert((file.clone(), enclosing));
            }
        }
        out
    }

    fn set(pairs: &[(&str, &str)]) -> std::collections::BTreeSet<(String, String)> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    /// An in-handler authorization or authentication outside the middleware is a conscious exception. A new one must be added HERE and,
    /// for a second grant check on a Grant route, to `SECOND_CHECK_ROUTES` (and for a handler-enforced rule to `HANDLER_ENFORCED`)
    /// in `tests/admin_access_table.rs`, which pins the audit-row count and the access kind of each.
    #[test]
    fn in_handler_grant_checks_are_exactly_the_known_second_checks() {
        assert_eq!(
            call_sites("require_admin_grant("),
            set(&[
                ("mod.rs", "require_admin_grant"),
                ("api_key_routes.rs", "authorize"),
                ("registry_routes.rs", "require_roles_for_mandatory_scope"),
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
            ]),
            "update this list AND HANDLER_ENFORCED in tests/admin_access_table.rs"
        );
    }
}
