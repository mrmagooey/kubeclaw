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
        case: "dynamic_body_positions_stamped",
        reason: "[pre-approved, spec 6.3/D4] The dynamic-service `body` and `json_body` positions read or rewrite the request body, which ext_authz does not see: each is refused 403 `unsupported_position` as above (pinned by `envoy_unsupported_positions_are_refused_untouched`). The header, basic and query positions run on both planes in `dynamic_positions_stamped`.",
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
        reason: "[NEW-DIVERGENCE] Envoy's HTTP/1 codec removes `transfer-encoding: chunked` from the headers ext_authz is shown, and ext_authz does not buffer the body of an upgrade request, so a handshake with a chunked body cannot be refused: it is upgraded (101) and the body bytes are tunnel data. When the upstream answers anything but 101, Envoy closes the upstream connection after that answer (`c4b_non_101_answer_to_a_chunked_handshake_closes_the_upstream`), so the pipelined body bytes are never parsed there as a further request. A handshake with a content-length is refused as on the Rust plane (`ws_refusals`). No exposure: the upstream sees what the client sends on a tunnel it was entitled to open.",
    },
    Divergence {
        plane: "envoy",
        case: "path_upstream_101_with_bare_websocket_upgrade_becomes_502",
        reason: "[NEW-DIVERGENCE] A request with `Upgrade: websocket` and `Connection: upgrade` that is not handshake shaped is a path request on the Rust plane (upstream 101: 502 at once). Envoy must let every such request upgrade before ext_authz can classify it (the 413 of `error_post_with_upgrade_over_8_mib_is_413` depends on it), and cannot answer from the response flow, so an upstream 101 to it holds the stream until the upstream ends or the 300 s stream idle timeout. Needs an operator-configured hostile upstream; the client harms only its own connection.",
    },
    Divergence {
        plane: "envoy",
        case: "errors_codec_laxity_differences",
        reason: "[NEW-DIVERGENCE] Envoy's HTTP/1 codec reads these bytes differently from hyper, none of them reaching a handler: a missing or malformed `Host`, and `content-length` with `chunked` are refused 400 (stricter than hyper, which serves them); an HTTP version that does not exist (`HTTP/2.0`) is read as HTTP/1.0 and served (hyper refuses 400; with `accept_http_10` on, as the controller ruled, Envoy has no way to refuse it; HTTP/1.0 itself, with or without `Host`, now matches); a request line with two spaces is normalised and served (hyper refuses 400); a broken chunk header is an empty 400 (the Rust plane decides on the headers first and never reads that body: here the catalog's 404); an asterisk-form target is an empty 404/400 (hyper: the catalog's 404). The Envoy answers are pinned by `envoy_codec_answers_are_pinned`. No config option aligns them and every one fails closed or is harmless to the egress boundary.",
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
