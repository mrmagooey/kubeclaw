//! Credential stamping for static catalog entries: reads the secret the entry names and writes it into the
//! entry's position (header, named header, query, body, basic or JSON body). Every failure is a `Deny` with the
//! status and body the handler always answered.

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use base64::Engine;
use zeroize::Zeroizing;

use super::{DecisionCtx, Deny};
use crate::catalog::{CatalogEntry, CredentialPosition, SecretRef};
use crate::egress_report::Reason;
use crate::position;
use crate::secrets::{
    SecretError, SecretLocator, SecretStore, StoredSecret, CODE_SECRET_STORE_UNAVAILABLE,
};
use crate::token::ServicePosition;

/// Whether the position reads or rewrites the request body (and so needs it before the secret is read).
pub(crate) fn needs_body(position: &CredentialPosition) -> bool {
    matches!(
        position,
        CredentialPosition::Body { .. }
            | CredentialPosition::Basic { .. }
            | CredentialPosition::JsonBody { .. }
    )
}

/// Reads the secret a static entry's `credential_ref` names (spec 4.5). The value is zeroized on drop.
pub(crate) async fn read_static_secret(
    secrets: &dyn SecretStore,
    secret_ref: &SecretRef,
) -> Result<StoredSecret, SecretError> {
    let locator = SecretLocator::from_catalog_ref(secret_ref)?;
    secrets.get(&locator).await
}

/// The one mapping from a `SecretError` on a static entry to a refusal: `Unavailable` is a coded 503, `NotFound` and
/// `Denied` the generic 502 `secret unavailable`. Detail goes to the operator log only.
pub(crate) fn secret_error_deny(entry_id: &str, e: &SecretError) -> Deny {
    match e {
        SecretError::Unavailable(detail) => Deny::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            CODE_SECRET_STORE_UNAVAILABLE,
            "secret store unavailable",
            format!("secret store unavailable for entry '{entry_id}': {detail}"),
            Reason::NoCredential,
        ),
        SecretError::NotFound | SecretError::Denied => Deny::opaque(
            StatusCode::BAD_GATEWAY,
            format!("secret store lookup failed for entry '{entry_id}': {e}"),
            "secret unavailable",
            Reason::NoCredential,
        ),
    }
}

fn json_refusal(entry_id: &str, why: position::JsonStampError) -> Deny {
    Deny::opaque(
        StatusCode::BAD_REQUEST,
        format!("entry '{entry_id}': {}", why.0),
        "request malformed",
        Reason::NoCredential,
    )
}

fn unusable_secret(entry_id: &str, what: &str) -> Deny {
    Deny::opaque(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{what} for entry '{entry_id}' is not a valid header value"),
        "secret unavailable",
        Reason::NoCredential,
    )
}

/// Stamps `entry`'s credential per its position. `body` is the buffered request body; `None` is treated as empty and
/// stays `None` unless a body position rewrote it. `headers` is the working copy of the request headers (already
/// stripped); `query` is the caller's raw query on entry and the query to send on exit.
pub(crate) async fn stamp_static(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    secret_ref: &SecretRef,
    query: &mut Option<String>,
    body: &mut Option<Bytes>,
    headers: &mut HeaderMap,
) -> Result<(), Deny> {
    let mut current = body.clone().unwrap_or_default();
    stamp_with(
        &*ctx.0.secrets,
        entry,
        secret_ref,
        query,
        &mut current,
        headers,
    )
    .await?;
    if body.as_deref().unwrap_or(&[]) != current.as_ref() {
        *body = Some(current);
    }
    Ok(())
}

/// The stamping core, taking the store directly: `proxy::stamp_credential` (still used by the WebSocket handler until
/// it migrates) wraps this.
pub(crate) async fn stamp_with(
    secrets: &dyn SecretStore,
    entry: &CatalogEntry,
    secret_ref: &SecretRef,
    query: &mut Option<String>,
    body: &mut Bytes,
    headers: &mut HeaderMap,
) -> Result<(), Deny> {
    // What we would do with the secret is checked BEFORE it is read: no branch below touches the store for a request
    // that was never going to use the result.
    match &entry.position {
        CredentialPosition::Body { field } => {
            let secret = read(secrets, entry, secret_ref).await?;
            // Discard any caller-supplied value for the field, then insert the real secret and re-encode.
            let mut pairs: Vec<(String, String)> = form_urlencoded::parse(body)
                .into_owned()
                .filter(|(k, _)| k != field)
                .collect();
            pairs.push((field.clone(), secret.value.to_string()));
            let encoded = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&pairs)
                .finish();
            *body = Bytes::from(encoded);
            // The caller's Content-Length is stale now; reqwest recomputes it.
            headers.remove(header::CONTENT_LENGTH);
        }
        CredentialPosition::Basic { username_field } => {
            stamp_basic(secrets, entry, secret_ref, username_field, body, headers).await?
        }
        CredentialPosition::Header => {
            let secret = read(secrets, entry, secret_ref).await?;
            let mut value = HeaderValue::from_str(&format!("Bearer {}", secret.value.as_str()))
                .map_err(|_| unusable_secret(&entry.id, "secret"))?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
        CredentialPosition::NamedHeader { name } => {
            let secret = read(secrets, entry, secret_ref).await?;
            position::put_header(headers, name, secret.value.as_str()).map_err(|why| {
                Deny::opaque(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("entry '{}': {why}", entry.id),
                    "secret unavailable",
                    Reason::NoCredential,
                )
            })?;
        }
        CredentialPosition::Query { param } => {
            let secret = read(secrets, entry, secret_ref).await?;
            *query = Some(position::stamp_query(
                query.as_deref(),
                param,
                secret.value.as_str(),
            ));
        }
        CredentialPosition::JsonBody { field } => {
            // A malformed request is refused before the secret store is read.
            position::check_json_request(headers, body)
                .map_err(|why| json_refusal(&entry.id, why))?;
            let secret = read(secrets, entry, secret_ref).await?;
            position::stamp_json_body(field, secret.value.as_str(), body, headers)
                .map_err(|why| json_refusal(&entry.id, why))?;
        }
    }
    Ok(())
}

async fn read(
    secrets: &dyn SecretStore,
    entry: &CatalogEntry,
    secret_ref: &SecretRef,
) -> Result<StoredSecret, Deny> {
    read_static_secret(secrets, secret_ref)
        .await
        .map_err(|e| secret_error_deny(&entry.id, &e))
}

/// `Basic`: the username half is the caller's form field (not secret), the password half the stored secret.
async fn stamp_basic(
    secrets: &dyn SecretStore,
    entry: &CatalogEntry,
    secret_ref: &SecretRef,
    username_field: &str,
    body: &Bytes,
    headers: &mut HeaderMap,
) -> Result<(), Deny> {
    let Some((_, username)) = form_urlencoded::parse(body)
        .into_owned()
        .find(|(k, _)| k == username_field)
    else {
        return Err(Deny::opaque(
            StatusCode::BAD_REQUEST,
            format!(
                "request body missing field '{username_field}' required by entry '{}'",
                entry.id
            ),
            "request malformed",
            Reason::NoCredential,
        ));
    };
    let secret = read(secrets, entry, secret_ref).await?;
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(format!("{username}:{}", secret.value.as_str()));
    let mut value = HeaderValue::from_str(&format!("Basic {encoded}"))
        .map_err(|_| unusable_secret(&entry.id, "basic credential"))?;
    value.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, value);
    Ok(())
}

fn sensitive_value(s: &str) -> Result<HeaderValue, &'static str> {
    let mut v = HeaderValue::from_str(s).map_err(|_| "secret is not a valid header value")?;
    v.set_sensitive(true);
    Ok(v)
}

/// Why dynamic stamping failed: `Secret` is a server-side fault (the secret cannot be placed), `Malformed` is the
/// caller's request.
#[derive(Debug)]
pub(crate) enum StampError {
    Secret(&'static str),
    Malformed(&'static str),
}

/// Stamps a dynamic service's credential per the descriptor's position. Any client-supplied value for the stamped
/// header or field is removed here (`Authorization` and `Host` were removed before this runs).
pub(crate) fn stamp_dynamic(
    position: &ServicePosition,
    secret: &str,
    query: &mut Option<String>,
    body: &mut Bytes,
    headers: &mut HeaderMap,
) -> Result<(), StampError> {
    match position {
        ServicePosition::Bearer => {
            let v = Zeroizing::new(format!("Bearer {secret}"));
            headers.insert(
                header::AUTHORIZATION,
                sensitive_value(&v).map_err(StampError::Secret)?,
            );
        }
        ServicePosition::Header { name } => {
            position::put_header(headers, name, secret).map_err(StampError::Secret)?;
        }
        ServicePosition::Basic { username } => {
            let raw = Zeroizing::new(format!("{username}:{secret}"));
            let encoded =
                Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(raw.as_bytes()));
            let v = Zeroizing::new(format!("Basic {}", encoded.as_str()));
            headers.insert(
                header::AUTHORIZATION,
                sensitive_value(&v).map_err(StampError::Secret)?,
            );
        }
        ServicePosition::Body { field } => {
            // Discard any caller-supplied value for the field, then insert the real secret and re-encode (same
            // discipline as the static path).
            let mut pairs: Vec<(String, String)> = form_urlencoded::parse(body)
                .into_owned()
                .filter(|(k, _)| k != field)
                .collect();
            pairs.push((field.clone(), secret.to_string()));
            let encoded = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&pairs)
                .finish();
            *body = Bytes::from(encoded);
            headers.remove(header::CONTENT_LENGTH);
        }
        ServicePosition::Query { param } => {
            *query = Some(position::stamp_query(query.as_deref(), param, secret));
        }
        ServicePosition::JsonBody { field } => {
            position::stamp_json_body(field, secret, body, headers)
                .map_err(|e| StampError::Malformed(e.0))?;
        }
    }
    Ok(())
}
