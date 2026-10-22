//! Where the broker places a credential: query parameter, JSON body member, named header. Pure functions shared by the static
//! (`proxy.rs`, `websocket.rs`) and dynamic (`dynamic.rs`) stamping paths so the two cannot drift (spec 4).
#![allow(dead_code)] // consumers land in the next task

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};

/// 1..=64 characters of `[A-Za-z0-9._-]`: the rule for a query parameter or JSON field name (spec 3.3).
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// ---- named header ----------------------------------------------------------------------------

pub(crate) fn put_header(
    headers: &mut HeaderMap,
    name: &str,
    secret: &str,
) -> Result<(), &'static str> {
    let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| "header name is invalid")?;
    let mut value =
        HeaderValue::from_str(secret).map_err(|_| "secret is not a valid header value")?;
    value.set_sensitive(true);
    headers.remove(&name); // HeaderMap::remove drops every value of the name
    headers.insert(name, value);
    Ok(())
}

// ---- query parameter -------------------------------------------------------------------------

/// True if the pair `seg` (`key`, `key=value` or empty) names `param` the way an upstream could read it: the key is the bytes
/// before the first `=`, `+` is a space, percent-escapes are decoded (lossily), and the comparison ignores ASCII case.
fn key_names_param(seg: &str, param: &str) -> bool {
    let key = seg
        .split_once('=')
        .map_or(seg, |(k, _)| k)
        .replace('+', " ");
    percent_encoding::percent_decode_str(&key)
        .decode_utf8_lossy()
        .eq_ignore_ascii_case(param)
}

/// The query string to send upstream: the caller's pairs without any that an upstream could read as `param`, every other
/// segment byte-for-byte with the separator (`&` or `;`) that originally preceded it, then `<param>=<secret>` joined with `&`.
pub(crate) fn stamp_query(raw: Option<&str>, param: &str, secret: &str) -> String {
    let mut out = String::new();
    let mut kept_any = false;
    if let Some(raw) = raw {
        let mut lead: Option<char> = None; // separator that preceded the current segment
        let mut rest = raw;
        loop {
            let end = rest.find(['&', ';']).unwrap_or(rest.len());
            let seg = &rest[..end];
            if !key_names_param(seg, param) {
                if let (true, Some(sep)) = (kept_any, lead) {
                    out.push(sep);
                }
                out.push_str(seg);
                kept_any = true;
            }
            if end == rest.len() {
                break;
            }
            lead = rest[end..].chars().next();
            rest = &rest[end + 1..]; // '&' and ';' are one byte
        }
    }
    if !out.is_empty() {
        out.push('&');
    }
    out.push_str(param);
    out.push('=');
    out.extend(form_urlencoded::byte_serialize(secret.as_bytes()));
    out
}

// ---- JSON body member ------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct JsonStampError(pub &'static str);

const NOT_JSON_CT: JsonStampError =
    JsonStampError("json_body position needs Content-Type application/json or +json");
const NOT_OBJECT: JsonStampError =
    JsonStampError("json_body position needs an empty body or a JSON object body");

fn is_json_media_type(value: &str) -> bool {
    let media = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    media == "application/json" || (media.contains('/') && media.ends_with("+json"))
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

/// Length of the single JSON value at the start of `b`, measured by serde_json's own parser (so UTF-8, escapes and the
/// recursion limit are enforced; `IgnoredAny` has no limit, hence `Value`); `b` must not start with whitespace. Anything
/// after the value is left alone.
fn value_len(b: &[u8]) -> Option<usize> {
    let mut stream = serde_json::Deserializer::from_slice(b).into_iter::<serde_json::Value>();
    stream.next()?.ok()?;
    Some(stream.byte_offset())
}

struct Member<'a> {
    key: String,
    key_raw: &'a [u8],
    value_raw: &'a [u8],
}

/// The members of a top-level JSON object, in order, duplicates included, each as the raw token text. `None` if `body` is not
/// exactly one JSON object (plus surrounding whitespace).
fn members(body: &[u8]) -> Option<Vec<Member<'_>>> {
    let mut i = skip_ws(body, 0);
    if body.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_ws(body, i + 1);
    let mut out = Vec::new();
    if body.get(i) == Some(&b'}') {
        return (skip_ws(body, i + 1) == body.len()).then_some(out);
    }
    loop {
        if body.get(i) != Some(&b'"') {
            return None;
        }
        let klen = value_len(&body[i..])?;
        let key_raw = &body[i..i + klen];
        let key: String = serde_json::from_slice(key_raw).ok()?;
        i = skip_ws(body, i + klen);
        if body.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(body, i + 1);
        let vlen = value_len(&body[i..])?;
        out.push(Member {
            key,
            key_raw,
            value_raw: &body[i..i + vlen],
        });
        i = skip_ws(body, i + vlen);
        match body.get(i) {
            Some(b',') => i = skip_ws(body, i + 1),
            Some(b'}') => return (skip_ws(body, i + 1) == body.len()).then_some(out),
            _ => return None,
        }
    }
}

/// Everything about a `json_body` request that does not need the secret, so a malformed request is refused before the secret
/// store is read (the same discipline as the `basic` position).
pub(crate) fn check_json_request(headers: &HeaderMap, body: &[u8]) -> Result<(), JsonStampError> {
    for v in headers.get_all(header::CONTENT_TYPE) {
        if !v.to_str().is_ok_and(is_json_media_type) {
            return Err(NOT_JSON_CT);
        }
    }
    if !body.is_empty() && members(body).is_none() {
        return Err(NOT_OBJECT);
    }
    Ok(())
}

pub(crate) fn stamp_json_body(
    field: &str,
    secret: &str,
    body: &mut Bytes,
    headers: &mut HeaderMap,
) -> Result<(), JsonStampError> {
    check_json_request(headers, body)?;
    let parsed = if body.is_empty() {
        Vec::new()
    } else {
        members(body).ok_or(NOT_OBJECT)?
    };
    let mut out = Vec::with_capacity(body.len() + field.len() + secret.len() + 8);
    out.push(b'{');
    for m in parsed.iter().filter(|m| m.key != field) {
        out.extend_from_slice(m.key_raw);
        out.push(b':');
        out.extend_from_slice(m.value_raw);
        out.push(b',');
    }
    out.extend(serde_json::to_vec(field).expect("a string always serialises"));
    out.push(b':');
    out.extend(serde_json::to_vec(secret).expect("a string always serialises"));
    out.push(b'}');
    *body = Bytes::from(out);
    if !headers.contains_key(header::CONTENT_TYPE) {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    headers.remove(header::CONTENT_LENGTH); // reqwest recomputes it
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};

    const S: &str = "s3&cr=t k"; // encodes to s3%26cr%3Dt+k
    const E: &str = "s3%26cr%3Dt+k";

    fn q(raw: Option<&str>) -> String {
        stamp_query(raw, "api_key", S)
    }

    #[test]
    fn query_none_empty_and_only_the_param() {
        assert_eq!(q(None), format!("api_key={E}"));
        assert_eq!(q(Some("")), format!("api_key={E}"));
        assert_eq!(q(Some("api_key=x")), format!("api_key={E}"));
    }

    #[test]
    fn query_keeps_other_pairs_byte_for_byte_and_appends_last() {
        assert_eq!(q(Some("q=1")), format!("q=1&api_key={E}"));
        assert_eq!(
            q(Some("q=a%20b+c&z=%e2%82%ac&api_key=x&r=2")),
            format!("q=a%20b+c&z=%e2%82%ac&r=2&api_key={E}")
        );
        // A non-UTF-8 percent sequence in a kept pair is not touched.
        assert_eq!(q(Some("z=%ff&k")), format!("z=%ff&k&api_key={E}"));
    }

    #[test]
    fn query_drops_every_spelling_of_the_param() {
        // case, percent-encoded underscore (both hex cases), no '=', empty value, duplicates
        let raw = "API_KEY=x&Api%5Fkey=y&api%5fKEY&api_key&api_key=&%61pi_key=z";
        assert_eq!(q(Some(raw)), format!("api_key={E}"));
        // a value containing '=' belongs to the dropped pair
        assert_eq!(q(Some("api_key=a=b&q=1")), format!("q=1&api_key={E}"));
    }

    #[test]
    fn query_semicolon_separated_hidden_key_is_dropped() {
        assert_eq!(q(Some("a=1;api_key=x;b=2")), format!("a=1;b=2&api_key={E}"));
        // ruling 4: a kept segment keeps the separator that preceded it
        assert_eq!(q(Some("x=1&api_key=2;b=3")), format!("x=1;b=3&api_key={E}"));
        assert_eq!(q(Some("a=1;b=2&api_key=x")), format!("a=1;b=2&api_key={E}"));
        assert_eq!(q(Some("api_key=x;q=1")), format!("q=1&api_key={E}"));
    }

    #[test]
    fn query_plus_and_lookalikes_are_not_the_param() {
        // '+' in a key is a space (never matches), %2B is a literal '+', neither is api_key
        let raw = "api+key=1&api%2Bkey=2&api_key2=3&xapi_key=4&q=5";
        assert_eq!(q(Some(raw)), format!("{raw}&api_key={E}"));
    }

    #[test]
    fn query_secret_is_form_urlencoded() {
        assert_eq!(
            stamp_query(None, "k", "a b&c=d%e+f/é"),
            "k=a+b%26c%3Dd%25e%2Bf%2F%C3%A9"
        );
        assert_eq!(stamp_query(None, "k", "AZaz09-._*"), "k=AZaz09-._*");
    }

    fn json(raw: &str) -> Result<String, JsonStampError> {
        let mut body = Bytes::from(raw.to_string());
        let mut headers = HeaderMap::new();
        stamp_json_body("api_key", "S", &mut body, &mut headers)?;
        Ok(String::from_utf8(body.to_vec()).unwrap())
    }

    #[test]
    fn json_empty_body_and_empty_object() {
        assert_eq!(json("").unwrap(), r#"{"api_key":"S"}"#);
        assert_eq!(json("{}").unwrap(), r#"{"api_key":"S"}"#);
        assert_eq!(json(" {\n} ").unwrap(), r#"{"api_key":"S"}"#);
    }

    #[test]
    fn json_removes_every_duplicate_and_keeps_the_rest_verbatim() {
        assert_eq!(
            json(r#"{"a":1,"api_key":"evil","b":[1, 2],"api_key":{"x":1}}"#).unwrap(),
            r#"{"a":1,"b":[1, 2],"api_key":"S"}"#
        );
        // number and float text are not reformatted, nor is nested whitespace
        assert_eq!(
            json(r#"{"n":12345678901234567890123,"f":1.0,"e":1E+2,"o":{ "k" : [ ] }}"#).unwrap(),
            r#"{"n":12345678901234567890123,"f":1.0,"e":1E+2,"o":{ "k" : [ ] },"api_key":"S"}"#
        );
        // whitespace between members is normalised away; tokens are untouched
        assert_eq!(
            json(" { \"a\" : 1 , \"b\":2 } \n").unwrap(),
            r#"{"a":1,"b":2,"api_key":"S"}"#
        );
    }

    #[test]
    fn json_keys_compare_decoded_and_case_sensitively_and_emit_verbatim() {
        // "a\u0070i_key" decodes to api_key and is removed; "k\u00e9" is kept with its escape intact
        assert_eq!(
            json(r#"{"a\u0070i_key":1,"k\u00e9":2}"#).unwrap(),
            r#"{"k\u00e9":2,"api_key":"S"}"#
        );
        assert_eq!(
            json(r#"{"API_KEY":1}"#).unwrap(),
            r#"{"API_KEY":1,"api_key":"S"}"#
        );
    }

    #[test]
    fn json_secret_is_escaped_as_a_json_string() {
        let secret = "q\"\\x\n\u{1}é";
        let mut body = Bytes::from_static(b"{}");
        stamp_json_body("api_key", secret, &mut body, &mut HeaderMap::new()).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["api_key"], secret);
    }

    #[test]
    fn json_refuses_everything_that_is_not_an_object() {
        for bad in [
            "[]",
            "1",
            "\"x\"",
            "null",
            "{",
            "}",
            "{\"a\":1,}",
            "{\"a\" 1}",
            "{\"a\":1} x",
            "{\"a\":1}{}",
            " ",
            "\n",
            "{\"a\":01}",
            "{'a':1}",
            "{\"a\":1 \"b\":2}",
            "{1:2}",
        ] {
            assert!(json(bad).is_err(), "must refuse {bad:?}");
        }
        let mut body = Bytes::from_static(b"\xff");
        assert!(stamp_json_body("api_key", "S", &mut body, &mut HeaderMap::new()).is_err());
        // serde_json's own recursion limit applies to a hostile value
        let deep = format!("{{\"a\":{}{}}}", "[".repeat(200), "]".repeat(200));
        assert!(json(&deep).is_err());
        // a refused body is left unmodified
        let mut body = Bytes::from_static(b"[]");
        let _ = stamp_json_body("api_key", "S", &mut body, &mut HeaderMap::new());
        assert_eq!(&body[..], b"[]");
    }

    #[test]
    fn json_content_type_rules() {
        let try_ct = |ct: Option<&str>| {
            let mut h = HeaderMap::new();
            if let Some(ct) = ct {
                h.insert("content-type", HeaderValue::from_str(ct).unwrap());
            }
            let mut b = Bytes::new();
            let r = stamp_json_body("api_key", "S", &mut b, &mut h);
            (r.is_ok(), h)
        };
        let (ok, h) = try_ct(None);
        assert!(ok);
        assert_eq!(h.get("content-type").unwrap(), "application/json");
        for good in [
            "application/json",
            "application/json; charset=utf-8",
            "Application/JSON",
            "application/vnd.api+json",
        ] {
            assert!(try_ct(Some(good)).0, "{good}");
        }
        for bad in [
            "text/plain",
            "application/x-www-form-urlencoded",
            "application/jsonx",
            "application/json-seq",
            "json",
        ] {
            assert!(!try_ct(Some(bad)).0, "{bad}");
        }
        // ruling 3: every Content-Type value must be JSON
        let mut h = HeaderMap::new();
        h.append("content-type", HeaderValue::from_static("application/json"));
        h.append("content-type", HeaderValue::from_static("text/plain"));
        assert!(check_json_request(&h, b"{}").is_err());
    }

    #[test]
    fn json_drops_content_length_and_keeps_other_headers() {
        let mut h = HeaderMap::new();
        h.insert("content-length", HeaderValue::from_static("2"));
        h.insert("x-other", HeaderValue::from_static("1"));
        let mut b = Bytes::from_static(b"{}");
        stamp_json_body("api_key", "S", &mut b, &mut h).unwrap();
        assert!(h.get("content-length").is_none());
        assert_eq!(h.get("x-other").unwrap(), "1");
    }

    #[test]
    fn put_header_replaces_every_caller_value_case_insensitively_and_is_sensitive() {
        let mut h = HeaderMap::new();
        h.append(
            HeaderName::from_static("x-subscription-token"),
            HeaderValue::from_static("a1"),
        );
        h.append(
            HeaderName::from_static("x-subscription-token"),
            HeaderValue::from_static("a2"),
        );
        put_header(&mut h, "X-Subscription-Token", "sk").unwrap();
        let all: Vec<_> = h.get_all("x-subscription-token").iter().collect();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0], "sk");
        assert!(all[0].is_sensitive());
    }

    #[test]
    fn put_header_refuses_bad_names_and_secrets_without_touching_the_map() {
        let mut h = HeaderMap::new();
        h.insert("x-k", HeaderValue::from_static("keep"));
        assert!(put_header(&mut h, "x-k", "line1\nline2").is_err());
        assert!(put_header(&mut h, "bad name", "v").is_err());
        assert_eq!(h.get("x-k").unwrap(), "keep");
    }

    #[test]
    fn valid_name_table() {
        for ok in ["a", "api_key", "api.key-1", &"a".repeat(64)] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "a b", "a=b", "a&b", "a/b", "é", "a\n", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }
}
