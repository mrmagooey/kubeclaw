//! Per-case, per-plane divergence allow-list (spec 6.3). Empty for `rust`.

use crate::runner::Case;

pub const KNOWN_PLANES: [&str; 2] = ["rust", "envoy"];

/// A case a plane is allowed to skip, with the recorded reason.
pub struct Divergence {
    pub plane: &'static str,
    pub case: &'static str,
    pub reason: &'static str,
}

/// Every line says whether the controller pre-approved it (spec 6.3, the Task 10 brief) or is a NEW-DIVERGENCE awaiting
/// review. The `rust` plane has none.
pub const DIVERGENCES: &[Divergence] = &[
    // --- pre-approved: body credential positions (decision D4, spec 5.4) -----------------------------------------
    Divergence {
        plane: "envoy",
        case: "path_body_form_stamped",
        reason: "[pre-approved, spec 6.3/D4] Envoy never buffers the body for ext_authz, so a `body` position cannot be stamped: the request is refused 403 `unsupported_position` (body \"credential position not supported by this data plane\") and the broker warns at start.",
    },
    Divergence {
        plane: "envoy",
        case: "path_basic_stamped",
        reason: "[pre-approved, spec 6.3/D4] A `basic` position builds the header from a form field of the body, which ext_authz does not see: refused 403 `unsupported_position`.",
    },
    Divergence {
        plane: "envoy",
        case: "path_json_body_stamped",
        reason: "[pre-approved, spec 6.3/D4] A `json_body` position rewrites a member of the body, which ext_authz does not see: refused 403 `unsupported_position`.",
    },
    Divergence {
        plane: "envoy",
        case: "dynamic_positions_stamped",
        reason: "[pre-approved, spec 6.3/D4] The dynamic-service `body` and `json_body` positions read or rewrite the request body, which ext_authz does not see: each is refused 403 `unsupported_position` as above (the header, basic and query positions of the same case work).",
    },
    // --- pre-approved: request head limit ------------------------------------------------------------------------
    Divergence {
        plane: "envoy",
        case: "error_request_header_limit_recorded",
        reason: "[pre-approved, controller ruling] Envoy's `max_request_headers_kb: 496` (507 904 bytes) is measured at 507 828 request-head bytes (76 fewer than hyper's 507 904: Envoy counts header names and values, not the framing). It stays at 496: fail-closed and stricter.",
    },
    // --- NEW-DIVERGENCE -------------------------------------------------------------------------------------------
    Divergence {
        plane: "envoy",
        case: "websocket_handshake_chunked_body_is_refused",
        reason: "[NEW-DIVERGENCE] Envoy's HTTP/1 codec removes `transfer-encoding: chunked` from the headers ext_authz is shown, and ext_authz does not buffer the body of an upgrade request, so a handshake with a chunked body cannot be refused: it is upgraded (101) and the body bytes are tunnel data. A handshake with a content-length is refused as on the Rust plane (`ws_refusals`). No exposure: the upstream sees what the client sends on a tunnel it was entitled to open.",
    },
    Divergence {
        plane: "envoy",
        case: "errors_codec_laxity_differences",
        reason: "[NEW-DIVERGENCE] Envoy's HTTP/1 codec reads these bytes differently from hyper, none of them reaching a handler: a missing or malformed `Host`, `content-length` with `chunked` and HTTP/1.0 are refused 400 (stricter than hyper, which serves them); a request line with two spaces is normalised and served (hyper refuses 400); a broken chunk header is an empty 400 (hyper: `bad request body`); an asterisk-form target is an empty 404/400 (hyper: the catalog's 404). The Envoy answers are pinned by `envoy_codec_answers_are_pinned`. No config option aligns them and every one fails closed or is harmless to the egress boundary.",
    },
    Divergence {
        plane: "envoy",
        case: "envoy_query_stamped_value_absent_from_access_log_wire",
        reason: "[NEW-DIVERGENCE] The ext_authz answer replaces `:path` with the query-stamped one, and Envoy writes the request path as it is when the stream ends into the access-log entry it sends to the decision service on 127.0.0.1, so the stamped value crosses that stream (it appears in no log line, metric, event or audit line, and the consumer keeps nothing of the path). Envoy has no setting to leave the path out of an entry.",
    },
];

pub fn divergence<'a>(list: &'a [Divergence], plane: &str, case: &str) -> Option<&'a Divergence> {
    list.iter().find(|d| d.plane == plane && d.case == case)
}

/// Every entry must name a known plane, an existing case and carry a reason.
pub fn check_allowlist(list: &[Divergence], cases: &[Case], planes: &[&str]) -> Result<(), String> {
    for d in list {
        if !planes.contains(&d.plane) {
            return Err(format!(
                "allow-list entry for case '{}' names unknown plane '{}'",
                d.case, d.plane
            ));
        }
        if !cases.iter().any(|c| c.name == d.case) {
            return Err(format!(
                "allow-list entry names unknown case '{}' (plane '{}')",
                d.case, d.plane
            ));
        }
        if d.reason.trim().is_empty() {
            return Err(format!(
                "allow-list entry '{}' for plane '{}' has an empty reason",
                d.case, d.plane
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divergence_matches_plane_and_case() {
        let list = [Divergence {
            plane: "envoy",
            case: "a",
            reason: "r",
        }];
        assert!(divergence(&list, "envoy", "a").is_some());
        assert!(divergence(&list, "rust", "a").is_none());
        assert!(divergence(&list, "envoy", "b").is_none());
    }
}
