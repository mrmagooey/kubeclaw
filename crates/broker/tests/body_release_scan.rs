//! Source scan: the buffered request body is never used after the call that sends it, its reservation is released
//! before the response is relayed, and the proxy fallback no longer extracts a whole body ahead of the decision.
//! Each check runs against a deliberately wrong sample first, so a scan that matches nothing fails.

use std::path::Path;

fn source(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(name);
    std::fs::read_to_string(path).unwrap()
}

/// The non-test part of a source file.
fn production(src: &str) -> &str {
    src.split("\n#[cfg(test)]\nmod ").next().unwrap()
}

/// The body of `fn name`: from its signature to the next top-level item.
fn function<'a>(src: &'a str, name: &str) -> &'a str {
    let start = src
        .find(&format!("fn {name}("))
        .unwrap_or_else(|| panic!("no fn {name}"));
    let rest = &src[start..];
    let end = rest.find("\n}\n").map_or(rest.len(), |i| i + 3);
    &rest[..end]
}

/// Checks one sending function: after its `.send().await`, the reservation is dropped before anything relays the
/// response, and the buffered `body` variable is not named again.
fn check_send_then_release(f: &str) -> Result<(), String> {
    let sent = f.find(".send().await").ok_or("no send")?;
    let after = &f[sent..];
    let release = after
        .find("drop(reservation)")
        .ok_or("the reservation is never dropped after the send")?;
    let relay = after
        .find("relay_upstream_response")
        .ok_or("the response is never relayed")?;
    if release > relay {
        return Err("the reservation is dropped after the response is relayed".into());
    }
    let tail = &after[".send().await".len()..];
    let word = regex_free_word_hits(tail, "body");
    if word > 0 {
        return Err(format!(
            "the buffered body is named {word} time(s) after it was sent"
        ));
    }
    Ok(())
}

/// Occurrences of `word` as a whole identifier in `text`.
fn regex_free_word_hits(text: &str, word: &str) -> usize {
    let bytes = text.as_bytes();
    text.match_indices(word)
        .filter(|(i, _)| {
            let before = *i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let end = i + word.len();
            let after =
                end >= bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
            before && after
        })
        .count()
}

#[test]
fn the_scan_catches_a_late_release_and_a_reuse_of_the_body() {
    let late =
        "let r = c.body(body).send().await;\nrelay_upstream_response(x);\ndrop(reservation);";
    assert!(check_send_then_release(late).is_err());
    let reuse = "let r = c.body(body).send().await;\ndrop(reservation);\nlog(body.len());\nrelay_upstream_response(x);";
    assert!(check_send_then_release(reuse).is_err());
    let missing = "let r = c.body(body).send().await;\nrelay_upstream_response(x);";
    assert!(check_send_then_release(missing).is_err());
    let good =
        "let r = c.body(body).send().await;\ndrop(reservation);\nrelay_upstream_response(x);";
    assert!(check_send_then_release(good).is_ok());
}

#[test]
fn every_sender_releases_its_reservation_right_after_the_send() {
    for (file, name) in [
        ("proxy.rs", "send_static"),
        ("public.rs", "handle"),
        ("dynamic.rs", "handle"),
    ] {
        let src = source(file);
        let f = function(production(&src), name);
        check_send_then_release(f).unwrap_or_else(|e| panic!("{file} {name}: {e}"));
    }
}

#[test]
fn the_proxy_handler_takes_no_whole_body_and_the_fallback_has_no_body_limit_layer() {
    let src = source("proxy.rs");
    let prod = production(&src);
    let handler = function(prod, "proxy_handler");
    let sig = &handler[..handler.find(") -> Response").unwrap()];
    assert!(
        !sig.contains("Bytes") && !sig.contains("BytesRejection"),
        "{sig}"
    );
    assert!(sig.contains("body: Body"), "{sig}");
    assert!(
        !prod.contains("DefaultBodyLimit"),
        "the fallback still has a body limit layer"
    );
    assert!(!prod.contains("BytesRejection"));
    // Positive control for the signature check.
    let old = "async fn proxy_handler(body: Result<Bytes, BytesRejection>) -> Response {";
    assert!(old[..old.find(") -> Response").unwrap()].contains("Bytes"));
}

#[test]
fn the_decision_is_made_on_the_headers_before_any_body_is_read() {
    let src = source("proxy.rs");
    let inner = function(production(&src), "proxy_inner");
    let first = inner
        .find("decide(&ctx, meta(None))")
        .expect("the header-only pass");
    let read = inner.find("read_request_body(").expect("the body read");
    let second = inner.find("meta(Some(").expect("the second pass");
    assert!(
        first < read && read < second,
        "decide(None), then read, then decide(Some)"
    );
}
