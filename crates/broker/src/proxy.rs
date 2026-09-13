//! The reverse proxy: the only place in the system a plaintext secret is
//! read, and the only place a bearer credential is stamped onto a request
//! (spec §5).
//!
//! Two route kinds, selected purely by `CatalogEntry.credential_ref`:
//!   - credentialled: verify the capability token, check the credential id
//!     is in its allowed set, read the real secret, stamp it, forward.
//!   - passthrough (`credential_ref: None`): forward as-is, stamping
//!     nothing. This is how a tool gets arbitrary web fetch without a
//!     NetworkPolicy exception (spec §3.1).
//!
//! In both cases any client-supplied `Authorization` header is stripped
//! *before* the route kind is even decided, so a workload can never smuggle
//! its own credential past the broker and have it survive alongside — or
//! instead of — the one the broker stamps.
//!
//! `Catalog::route` returns the upstream path unsanitized (fine for pure
//! string splitting, not fine once that path is dialed over the network).
//! Before any upstream connection is attempted, the upstream path is
//! rejected if it contains a `..` path segment — checked on the fully
//! percent-decoded path so neither a bare `..`, a percent-encoded form
//! (`%2e%2e`, any case), nor a `%2f`-smuggled extra segment slips past.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Router,
};

use crate::catalog::{Catalog, CredentialPosition, SecretRef};
use crate::token::KeyRing;

/// The plaintext value of a secret, once read from the store. Never
/// serialized, never logged — it exists only long enough to be stamped onto
/// an outbound request and then dropped.
pub struct SecretValue(pub String);

/// Reads real secret material. M1 ships `FileSecretStore`, backed by a
/// mounted Kubernetes Secret volume; Vault/ESO slot in behind this trait
/// later without touching the proxy handler at all (spec §5.3).
pub trait SecretStore: Send + Sync {
    fn get(&self, r: &SecretRef) -> anyhow::Result<SecretValue>;
}

/// Reads secrets from files under `base_dir`, one subdirectory per Secret
/// name and one file per key — the layout a Kubernetes Secret volume mount
/// gives you for free, so there is no operator-facing format to invent.
pub struct FileSecretStore {
    pub base_dir: PathBuf,
}

/// True if `component` is safe to use as a single path segment joined onto
/// a base directory: no separator of either flavor, and not a `.`/`..`
/// segment. The catalog is operator-authored, not workload-controlled, so
/// this isn't reachable from a request today — but rejecting (not
/// sanitizing) here keeps the defense symmetric with the URL-path guard
/// above, rather than leaving this side open for whenever catalog entries
/// stop being static.
fn is_safe_path_component(component: &str) -> bool {
    !component.is_empty()
        && !component.contains('/')
        && !component.contains('\\')
        && component != "."
        && component != ".."
}

impl SecretStore for FileSecretStore {
    fn get(&self, r: &SecretRef) -> anyhow::Result<SecretValue> {
        if !is_safe_path_component(&r.name) || !is_safe_path_component(&r.key) {
            anyhow::bail!(
                "secret ref name/key must be a single safe path segment, got name={:?} key={:?}",
                r.name,
                r.key
            );
        }
        let path = self.base_dir.join(&r.name).join(&r.key);
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            anyhow::anyhow!(
                "reading secret {}/{} from {}: {e}",
                r.name,
                r.key,
                path.display()
            )
        })?;
        Ok(SecretValue(raw.trim_end_matches('\n').to_string()))
    }
}

/// Everything a running broker needs to serve a request. Constructed once
/// at startup and shared (via `Arc`) across every connection.
pub struct AppState {
    pub catalog: Catalog,
    pub keyring: KeyRing,
    pub secrets: Arc<dyn SecretStore>,
    pub http: reqwest::Client,
}

/// The header a workload presents its capability token in. Kept distinct
/// from `Authorization`, which is reserved for the *upstream's* credential
/// — that separation is what makes "strip, then maybe stamp" unconditional
/// and simple: the broker never has to guess which Authorization header, if
/// any, was the client's own.
const TOKEN_HEADER: &str = "x-kubeclaw-token";

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new().fallback(proxy_handler).with_state(state)
}

/// True if any segment of `path`, after fully percent-decoding the path
/// (not segment-by-segment — decoding first is what catches a `%2f`-encoded
/// slash smuggling an extra segment past a naive per-segment check), is
/// exactly `..`. A segment merely *containing* `..` (`/v1/a..b`) is fine;
/// only an exact `..` segment means "go up a directory".
///
/// Decodes exactly once, deliberately — not in a loop until the output
/// stops changing. A compliant upstream also decodes percent-encoding
/// exactly once, so single-decoding here is what makes this check agree
/// with what the upstream will actually see; decode-until-stable would
/// reject doubly-encoded paths that are perfectly safe once the upstream
/// applies its own single decode.
fn has_dotdot_segment(path: &str) -> bool {
    let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    decoded.split('/').any(|segment| segment == "..")
}

async fn proxy_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((entry, upstream_path)) = state.catalog.route(uri.path()) else {
        return (StatusCode::NOT_FOUND, "no catalog entry for this path").into_response();
    };

    // Reject path traversal before any upstream connection is attempted —
    // see the module-level doc comment. This must happen before auth so a
    // hostile path never even reaches token verification.
    if has_dotdot_segment(&upstream_path) {
        return (StatusCode::BAD_REQUEST, "path traversal is not allowed").into_response();
    }

    let mut out_headers = headers.clone();
    out_headers.remove(header::HOST);
    out_headers.remove(TOKEN_HEADER);
    // Strip unconditionally, first. A credentialled route below replaces
    // this with the real secret; a passthrough route leaves it removed.
    // Either way the workload's own Authorization header never reaches the
    // upstream, and it never coexists with the broker's stamped one.
    out_headers.remove(header::AUTHORIZATION);

    if let Some(secret_ref) = &entry.credential_ref {
        let Some(token) = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()) else {
            return (StatusCode::UNAUTHORIZED, "missing capability token").into_response();
        };
        let claims = match state.keyring.verify(token) {
            Ok(c) => c,
            Err(e) => {
                return (StatusCode::UNAUTHORIZED, format!("invalid token: {e}")).into_response()
            }
        };
        // Fail closed: a *valid* token is necessary but not sufficient — it
        // must specifically name this catalog entry's credential id.
        if !claims.creds.iter().any(|c| c == &entry.id) {
            return (
                StatusCode::FORBIDDEN,
                format!("token does not authorize credential '{}'", entry.id),
            )
                .into_response();
        }

        // Check what we'd do with the secret *before* reading it — a Body
        // route is going to 501 regardless, so there's no reason to touch
        // the secret store (and the plaintext it returns) for a route that
        // was never going to use the result.
        match entry.position {
            CredentialPosition::Body => {
                // M1 scope: no catalog entry needs body-position stamping
                // yet (rewriting a JSON field before forwarding). Build it
                // against the first real one rather than guessing the shape.
                return (
                    StatusCode::NOT_IMPLEMENTED,
                    "body-position credential stamping is not implemented in M1",
                )
                    .into_response();
            }
            CredentialPosition::Header => {
                let secret = match state.secrets.get(secret_ref) {
                    Ok(s) => s,
                    Err(e) => {
                        return (StatusCode::BAD_GATEWAY, format!("secret unavailable: {e}"))
                            .into_response()
                    }
                };
                let value = match HeaderValue::from_str(&format!("Bearer {}", secret.0)) {
                    Ok(v) => v,
                    Err(_) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "secret is not a valid header value",
                        )
                            .into_response()
                    }
                };
                out_headers.insert(header::AUTHORIZATION, value);
            }
        }
    }
    // else: passthrough route. `credential_ref` is None — nothing was read
    // from the secret store, and nothing beyond the strip above happens to
    // Authorization. The broker forwards an opaque request it never needed
    // a secret to serve.

    // Reattach the query string (if any) verbatim. Routing and the
    // traversal check above both operate on `uri.path()`/`upstream_path`
    // only, never on the query — a `..` inside a query string can't smuggle
    // past the segment check because it never becomes part of `upstream_path`,
    // and reqwest/url only apply dot-segment normalization to the path
    // component, never to the query that follows `?`.
    let mut upstream_url = format!("https://{}:{}{}", entry.host, entry.port, upstream_path);
    if let Some(query) = uri.query() {
        upstream_url.push('?');
        upstream_url.push_str(query);
    }
    let upstream_req = state
        .http
        .request(method, upstream_url)
        .headers(out_headers)
        .body(body);

    match upstream_req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let resp_headers = resp.headers().clone();
            let mut builder = Response::builder().status(status);
            for (name, value) in resp_headers.iter() {
                // Skip framing headers: the streamed body below gets its own
                // framing from axum/hyper, and forwarding the upstream's
                // Content-Length/Transfer-Encoding verbatim can produce a
                // response with two conflicting framing headers.
                if name == header::CONTENT_LENGTH || name == header::TRANSFER_ENCODING {
                    continue;
                }
                builder = builder.header(name.clone(), value.clone());
            }
            // Stream, don't buffer: this is what makes an SSE/streaming LLM
            // response usable through the broker instead of arriving as one
            // multi-second blob (spec §5.1, "streams the response back").
            builder
                .body(Body::from_stream(resp.bytes_stream()))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            format!("upstream request failed: {e}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_dotdot_segment_is_detected() {
        assert!(has_dotdot_segment("/../secret"));
        assert!(has_dotdot_segment("/v1/../secret"));
    }

    #[test]
    fn percent_encoded_dotdot_is_detected_case_insensitively() {
        assert!(has_dotdot_segment("/%2e%2e/secret"));
        assert!(has_dotdot_segment("/%2E%2E/secret"));
        assert!(has_dotdot_segment("/%2e%2E/secret"));
    }

    #[test]
    fn a_slash_smuggled_inside_a_percent_encoded_segment_is_detected() {
        // "a%2f..%2fsecret" is one raw segment (no literal '/') but decodes
        // to "a/../secret" — three segments, the middle one exactly "..".
        // Decoding must happen before splitting, not after, to catch this.
        assert!(has_dotdot_segment("/a%2f..%2fsecret"));
    }

    #[test]
    fn dotdot_as_a_substring_of_a_segment_is_allowed() {
        assert!(!has_dotdot_segment("/v1/a..b"));
        assert!(!has_dotdot_segment("/v1/messages"));
        assert!(!has_dotdot_segment("/..."));
    }

    #[test]
    fn file_secret_store_rejects_a_traversal_name_or_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore {
            base_dir: dir.path().to_path_buf(),
        };

        let bad_name = SecretRef {
            kind: "Secret".into(),
            name: "..".into(),
            key: "token".into(),
        };
        assert!(store.get(&bad_name).is_err());

        let bad_key = SecretRef {
            kind: "Secret".into(),
            name: "creds".into(),
            key: "../../etc/passwd".into(),
        };
        assert!(store.get(&bad_key).is_err());

        let embedded_slash = SecretRef {
            kind: "Secret".into(),
            name: "creds/../../etc".into(),
            key: "passwd".into(),
        };
        assert!(store.get(&embedded_slash).is_err());
    }

    #[test]
    fn file_secret_store_reads_a_legitimate_secret() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        std::fs::write(dir.path().join("creds").join("token"), "s3cr3t").unwrap();
        let store = FileSecretStore {
            base_dir: dir.path().to_path_buf(),
        };
        let good = SecretRef {
            kind: "Secret".into(),
            name: "creds".into(),
            key: "token".into(),
        };
        assert_eq!(store.get(&good).unwrap().0, "s3cr3t");
    }
}
