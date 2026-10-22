//! The built-in `kubeclaw.on_attachment` sample payload for C17: one 1x1 PNG and one 64-sample silent WAV, both far under
//! 64 KiB, carrying every field the coordinator sends (`type`, `data`, `mimeType`, `index`, `sha256`, `size`, `name`).
use serde_json::{json, Value};

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
const PNG_SHA256: &str = "b1ff9c8ea3a780bad09b346c423d2d0e46815926879b18e841d928376a946640";
const PNG_SIZE: usize = 69;
const WAV_B64: &str = "UklGRqQAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
const WAV_SHA256: &str = "61e1b78ddd49fbaa3b74b81883b4bfb83f3a44ccaec73fddbeeb66a03b679f42";
const WAV_SIZE: usize = 172;

/// The `arguments` of the C17 `tools/call`.
pub fn sample_arguments() -> Value {
    json!({"attachments": [
        {"type": "image", "data": PNG_B64, "mimeType": "image/png", "index": 0,
          "sha256": PNG_SHA256, "size": PNG_SIZE, "name": "conformance.png"},
        {"type": "audio", "data": WAV_B64, "mimeType": "audio/wav", "index": 1,
          "sha256": WAV_SHA256, "size": WAV_SIZE, "name": "conformance.wav"}
    ]})
}

/// The `arguments` of the C17 `tools/call` for an `on_turn_pre` hook.
pub fn sample_turn_pre_arguments() -> Value {
    json!({"turn_kind": "inbound", "first_turn": true, "text": "What is the refund policy?"})
}

/// The `arguments` of the C17 `tools/call` for an `on_turn_post` hook (an opted-in capability's view: `text` and `reply`).
pub fn sample_turn_post_arguments() -> Value {
    json!({"turn_kind": "inbound", "outcome": "completed", "text": "What is the refund policy?",
           "reply": "Refunds are available within 30 days."})
}

/// Either spelling of the attachment hook (with the turn-pre and turn-post checks, the only values `--hook` accepts).
pub fn is_attachment_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_attachment" | "kubeclaw.on_attachment")
}

/// Either spelling of the turn-pre hook.
pub fn is_turn_pre_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_turn_pre" | "kubeclaw.on_turn_pre")
}

/// Either spelling of the turn-post hook.
pub fn is_turn_post_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_turn_post" | "kubeclaw.on_turn_post")
}

/// `Ok(detail)` if `r` is a valid hook result for a non-error reply (MCP content, `isError` absent or false).
pub fn check_hook_result(r: &Value) -> Result<String, String> {
    let Some(content) = r["content"].as_array() else {
        return Err("result has no `content` array".into());
    };
    if r.get("isError").is_some_and(|v| !v.is_boolean()) {
        return Err("`isError` is not a boolean".into());
    }
    if r["isError"] == true {
        return Err(format!(
            "the hook reported isError:true for a valid payload: {}",
            r["content"]
        ));
    }
    for (i, c) in content.iter().enumerate() {
        if !c["type"].is_string() {
            return Err(format!("content[{i}] has no string `type`"));
        }
        if c["type"] == "text" && !c["text"].is_string() {
            return Err(format!(
                "content[{i}] is a text block without a string `text`"
            ));
        }
    }
    Ok(format!("{} content block(s)", content.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use sha2::{Digest, Sha256};

    #[test]
    fn the_sample_matches_the_attachment_args_schema() {
        kubeclaw_proto::validate(
            kubeclaw_proto::SchemaKind::HookOnAttachmentArgs,
            &sample_arguments(),
        )
        .unwrap();
    }

    #[test]
    fn the_turn_pre_sample_matches_its_args_schema() {
        let a = sample_turn_pre_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPreArgs, &a).unwrap();
        assert_eq!(a["text"], "What is the refund policy?");
    }

    #[test]
    fn the_turn_post_sample_matches_its_args_schema() {
        let a = sample_turn_post_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPostArgs, &a).unwrap();
        for k in ["turn_kind", "outcome", "text", "reply"] {
            assert!(a[k].is_string(), "{k}");
        }
    }

    #[test]
    fn turn_post_hook_names() {
        assert!(is_turn_post_hook("kubeclaw/on_turn_post"));
        assert!(is_turn_post_hook("kubeclaw.on_turn_post"));
        for n in ["on_turn_post", "kubeclaw/on_turn_pre", ""] {
            assert!(!is_turn_post_hook(n), "{n}");
        }
    }

    #[test]
    fn turn_pre_hook_names() {
        assert!(is_turn_pre_hook("kubeclaw/on_turn_pre"));
        assert!(is_turn_pre_hook("kubeclaw.on_turn_pre"));
        for n in ["on_turn_pre", "kubeclaw/on_attachment", ""] {
            assert!(!is_turn_pre_hook(n), "{n}");
        }
    }

    #[test]
    fn sha256_and_size_describe_the_decoded_bytes_and_stay_small() {
        for a in sample_arguments()["attachments"].as_array().unwrap() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(a["data"].as_str().unwrap())
                .unwrap();
            assert_eq!(a["size"], bytes.len());
            assert_eq!(a["sha256"], format!("{:x}", Sha256::digest(&bytes)));
            assert!(bytes.len() < 64 * 1024);
        }
    }

    #[test]
    fn hook_names() {
        assert!(is_attachment_hook("kubeclaw/on_attachment"));
        assert!(is_attachment_hook("kubeclaw.on_attachment"));
        for n in [
            "on_attachment",
            "kubeclaw/on_turn_pre",
            "kubeclaw.on_principal_erased",
            "",
        ] {
            assert!(!is_attachment_hook(n), "{n}");
        }
    }

    #[test]
    fn hook_result_validation() {
        use serde_json::json;
        assert!(check_hook_result(&json!({"content": []})).is_ok());
        assert!(check_hook_result(
            &json!({"content": [{"type":"text","text":"x"}], "isError": false})
        )
        .is_ok());
        for bad in [
            json!({}),
            json!({"content": "x"}),
            json!({"content": [], "isError": "no"}),
            json!({"content": [], "isError": true}),
            json!({"content": [{"type":"text"}]}),
            json!({"content": [{"text":"x"}]}),
        ] {
            assert!(check_hook_result(&bad).is_err(), "{bad}");
        }
    }
}
