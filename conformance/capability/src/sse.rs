use serde_json::Value;

/// Decodes an SSE body the way the coordinator does (guide 5i): the response is the event whose JSON `id`
/// equals `id` and that carries `result` or `error`; events with a `method` (notifications and server-to-client
/// requests), empty priming events and non-JSON events are skipped. Tolerates CRLF and multi-line `data:`.
pub fn decode_sse(body: &str, id: &Value) -> Result<Value, String> {
    let norm = body.replace("\r\n", "\n").replace('\r', "\n");
    for event in norm.split("\n\n") {
        let data: Vec<&str> = event
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|r| r.strip_prefix(' ').unwrap_or(r))
            .collect();
        if data.is_empty() {
            continue;
        }
        let joined = data.join("\n");
        if joined.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&joined) else {
            continue;
        };
        if v.get("method").is_some() {
            continue;
        }
        if v.get("id") == Some(id) && (v.get("result").is_some() || v.get("error").is_some()) {
            return Ok(v);
        }
    }
    Err(format!(
        "no SSE event carried a JSON-RPC response for id {id}"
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
    fn ignores_non_json() {
        let b = "data: hello\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(decode_sse(b, &json!(7)).unwrap(), ok7());
    }
}
