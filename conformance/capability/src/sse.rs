use serde_json::Value;

/// Whether `msg`'s `id` is request `id` (mirrors the coordinator's `id_matches`): the same integer as a JSON
/// number (`7`, `7.0`) or as the decimal string `"7"`.
pub fn id_matches(msg: &Value, id: u64) -> bool {
    match msg.get("id") {
        Some(Value::Number(n)) => {
            n.as_u64() == Some(id) || n.as_f64().is_some_and(|f| f == id as f64)
        }
        Some(Value::String(s)) => *s == id.to_string(),
        _ => false,
    }
}

/// A JSON-RPC error with `id: null` (the answer to a request the server could not parse); mirrors the coordinator.
pub fn null_id_error(msg: &Value) -> bool {
    msg.get("id").is_some_and(Value::is_null) && msg.get("error").is_some()
}

/// Decodes an SSE body the way the coordinator does (guide 5i; mirrors `decode_sse_response`): the response is the
/// first event without a `method` whose id matches (`id_matches` or a null-id error) and that carries `result` or
/// `error`. Notifications, server-to-client requests, other ids and empty priming events are skipped; a malformed
/// JSON data payload is an error. Lines end at CRLF/CR/LF; a bare `data` line is a field with an empty value;
/// `data:` lines of one event join with `\n`; an event the server did not terminate is still dispatched.
pub fn decode_sse(body: &str, id: &Value) -> Result<Value, String> {
    let want = id
        .as_u64()
        .ok_or_else(|| format!("request id {id} is not an unsigned integer"))?;
    let norm = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut data = String::new();
    let mut has_data = false;
    let mut seen: Vec<String> = Vec::new();
    // One extra empty line flushes a final event the server did not terminate.
    for line in norm.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if has_data && !data.trim().is_empty() {
                let v: Value = serde_json::from_str(data.trim())
                    .map_err(|e| format!("malformed SSE data line {data:?}: {e}"))?;
                if v.get("method").is_none()
                    && (id_matches(&v, want) || null_id_error(&v))
                    && (v.get("result").is_some() || v.get("error").is_some())
                {
                    return Ok(v);
                }
                seen.push(match v.get("method").and_then(Value::as_str) {
                    Some(m) => format!("method {m}"),
                    None => format!("id {}", v.get("id").unwrap_or(&Value::Null)),
                });
            }
            data.clear();
            has_data = false;
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        if field == "data" {
            if has_data {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
            has_data = true;
        }
    }
    Err(format!(
        "no SSE event carried a JSON-RPC response for id {id} (events seen: [{}])",
        seen.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok7() -> Value {
        json!({"jsonrpc":"2.0","id":7,"result":{"ok":true}})
    }

    #[test]
    fn plain() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(decode_sse(b, &json!(7)).unwrap(), ok7());
    }

    #[test]
    fn skips_notification() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(decode_sse(b, &json!(7)).unwrap(), ok7());
    }

    #[test]
    fn skips_server_request() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"sampling/createMessage\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(decode_sse(b, &json!(7)).unwrap(), ok7());
    }

    #[test]
    fn skips_priming() {
        let b = "id: 1\ndata:\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(decode_sse(b, &json!(7)).unwrap(), ok7());
    }

    #[test]
    fn crlf() {
        let b = "id: 1\r\ndata:\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\r\n\r\n";
        assert_eq!(decode_sse(b, &json!(7)).unwrap(), ok7());
    }

    #[test]
    fn multiline_data() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":7,\ndata: \"result\":{}}\n\n";
        let v = decode_sse(b, &json!(7)).unwrap();
        assert_eq!(v["result"], json!({}));
    }

    #[test]
    fn id_mismatch() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":8,\"result\":{}}\n\n";
        let e = decode_sse(b, &json!(7)).unwrap_err();
        assert!(e.contains("no SSE event"), "{e}");
    }

    #[test]
    fn malformed_json_is_an_error() {
        let b = "data: hello\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        let e = decode_sse(b, &json!(7)).unwrap_err();
        assert!(e.contains("malformed SSE data"), "{e}");
    }

    #[test]
    fn string_id_matches() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":\"7\",\"result\":{}}\n\n";
        assert!(decode_sse(b, &json!(7)).is_ok());
    }

    #[test]
    fn float_id_matches() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":7.0,\"result\":{}}\n\n";
        assert!(decode_sse(b, &json!(7)).is_ok());
    }

    #[test]
    fn null_id_error_matches() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32700}}\n\n";
        assert!(decode_sse(b, &json!(7)).unwrap().get("error").is_some());
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":null,\"result\":{}}\n\n";
        assert!(decode_sse(b, &json!(7)).is_err());
    }

    #[test]
    fn bare_data_line_is_empty_field() {
        let b = "data\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n";
        assert!(decode_sse(b, &json!(7)).is_ok());
        // A bare `data` line contributes an empty line to a multi-line payload.
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":7,\ndata\ndata: \"result\":{}}\n\n";
        assert!(decode_sse(b, &json!(7)).is_ok());
    }

    #[test]
    fn no_space_after_colon() {
        let b = "data:{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n";
        assert!(decode_sse(b, &json!(7)).is_ok());
    }

    #[test]
    fn unterminated_final_event() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}";
        assert!(decode_sse(b, &json!(7)).is_ok());
    }

    #[test]
    fn mismatch_error_lists_events_seen() {
        let b = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":8,\"result\":{}}\n\n";
        let e = decode_sse(b, &json!(7)).unwrap_err();
        assert!(
            e.contains("notifications/progress") && e.contains("id 8"),
            "{e}"
        );
    }
}
