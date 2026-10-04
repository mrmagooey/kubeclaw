use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Read;

#[derive(Deserialize)]
struct ToolInvocation {
    #[allow(dead_code)]
    tool: String,
    arguments: Value,
    #[allow(dead_code)]
    turn_id: String,
    workspace: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct CallToolResult {
    content: Vec<ContentBlock>,
    #[serde(rename = "isError")]
    is_error: bool,
}

/// Spec §5: reads `<workspace>/attachments/manifest.json`. An ABSENT
/// file is treated identically to an empty array -- this tool never
/// distinguishes "the init container never ran" (needs_workspace:
/// false, or a turn with no attachments) from "it ran and found
/// nothing," per the spec's own framing-format note.
fn read_manifest(workspace: &str) -> anyhow::Result<Vec<Value>> {
    let path = format!("{workspace}/attachments/manifest.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let v: Value = serde_json::from_str(&text)
                .with_context(|| format!("manifest at {path} was not valid JSON"))?;
            Ok(v.as_array().cloned().unwrap_or_default())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading manifest at {path}")),
    }
}

fn run(workspace: &str) -> CallToolResult {
    match read_manifest(workspace) {
        Ok(entries) if entries.is_empty() => CallToolResult {
            content: vec![ContentBlock {
                kind: "text".into(),
                text: "saw 0 files".into(),
            }],
            is_error: false,
        },
        Ok(entries) => CallToolResult {
            content: entries
                .iter()
                .map(|e| ContentBlock {
                    kind: "text".into(),
                    text: format!(
                        "saw {} {}",
                        e.get("mime").and_then(Value::as_str).unwrap_or("?"),
                        e.get("sha256").and_then(Value::as_str).unwrap_or("?")
                    ),
                })
                .collect(),
            is_error: false,
        },
        Err(e) => CallToolResult {
            content: vec![ContentBlock {
                kind: "text".into(),
                text: format!("reading workspace manifest failed: {e}"),
            }],
            is_error: true,
        },
    }
}

// TEST-ONLY override of where the identity file is read from (unit tests; the Job always
// mounts the default path).
const IDENTITY_FILE_ENV: &str = "KUBECLAW_IDENTITY_FILE";
const DEFAULT_IDENTITY_FILE: &str = "/var/run/kubeclaw/identity";

/// !!! TEST VEHICLE ONLY. NEVER echo an identity token into a tool result. !!!
/// The result flows into model context and conversation history, and the token is
/// replayable until `exp`. Real tools must consume the file and return only DERIVED data.
/// This vehicle does it solely so the e2e test can verify signature, `aud` and `exp`.
///
/// Spec §8: the identity file's raw contents (the e2e test verifies the signature, `aud` and
/// `exp` itself), or an explicit absence marker: an absent file is not an error, it is exactly
/// what an undeclared tool is supposed to see.
fn identity_block(path: &str) -> ContentBlock {
    let text = match std::fs::read_to_string(path) {
        Ok(token) => format!("identity_token={}", token.trim()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "identity_file=absent".to_string(),
        Err(e) => format!("identity_file=unreadable: {e}"),
    };
    ContentBlock {
        kind: "text".into(),
        text,
    }
}

/// `run`, plus (when asked) the identity block FIRST: fake-llm echoes only the first block of
/// a tool result back to the test.
fn run_with_identity(workspace: &str, show_identity: bool, identity_path: &str) -> CallToolResult {
    let mut result = run(workspace);
    if show_identity {
        result.content.insert(0, identity_block(identity_path));
    }
    result
}

fn main() -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("reading invocation from stdin")?;
    let invocation: ToolInvocation =
        serde_json::from_str(&input).context("parsing invocation JSON")?;
    let show_identity = invocation
        .arguments
        .get("show_identity")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let identity_path =
        std::env::var(IDENTITY_FILE_ENV).unwrap_or_else(|_| DEFAULT_IDENTITY_FILE.to_string());
    let result = run_with_identity(&invocation.workspace, show_identity, &identity_path);
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_manifest_reports_zero_files() {
        let dir = tempfile::tempdir().unwrap();
        let result = run(dir.path().to_str().unwrap());
        assert_eq!(
            result,
            CallToolResult {
                content: vec![ContentBlock {
                    kind: "text".into(),
                    text: "saw 0 files".into()
                }],
                is_error: false
            }
        );
    }

    #[test]
    fn an_empty_manifest_array_reports_zero_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("attachments")).unwrap();
        std::fs::write(dir.path().join("attachments/manifest.json"), "[]").unwrap();
        let result = run(dir.path().to_str().unwrap());
        assert!(!result.is_error);
        assert_eq!(result.content[0].text, "saw 0 files");
    }

    #[test]
    fn a_populated_manifest_reports_each_entrys_mime_and_sha256() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("attachments")).unwrap();
        std::fs::write(
            dir.path().join("attachments/manifest.json"),
            serde_json::json!([{"path": "x", "mime": "image/png", "size": 3, "sha256": "abc123"}])
                .to_string(),
        )
        .unwrap();
        let result = run(dir.path().to_str().unwrap());
        assert!(!result.is_error);
        assert_eq!(result.content.len(), 1);
        assert_eq!(result.content[0].text, "saw image/png abc123");
    }

    #[test]
    fn malformed_manifest_json_is_reported_as_an_error_result_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("attachments")).unwrap();
        std::fs::write(dir.path().join("attachments/manifest.json"), "not json").unwrap();
        let result = run(dir.path().to_str().unwrap());
        assert!(result.is_error);
    }

    #[test]
    fn show_identity_puts_the_identity_file_contents_first_and_reports_absence() {
        let dir = tempfile::tempdir().unwrap();
        let id_path = dir.path().join("identity");
        std::fs::write(&id_path, "aaa.bbb.ccc\n").unwrap();
        let r = run_with_identity(
            dir.path().to_str().unwrap(),
            true,
            id_path.to_str().unwrap(),
        );
        assert_eq!(
            r.content[0].text, "identity_token=aaa.bbb.ccc",
            "first block: the token, newline trimmed"
        );
        assert_eq!(
            r.content[1].text, "saw 0 files",
            "the normal output follows"
        );
        // absent file: reported, not an error
        let r = run_with_identity(
            dir.path().to_str().unwrap(),
            true,
            dir.path().join("nope").to_str().unwrap(),
        );
        assert_eq!(r.content[0].text, "identity_file=absent");
        assert!(!r.is_error);
        // positive control: without show_identity nothing is added
        let r = run_with_identity(
            dir.path().to_str().unwrap(),
            false,
            id_path.to_str().unwrap(),
        );
        assert_eq!(r.content.len(), 1);
        assert_eq!(r.content[0].text, "saw 0 files");
    }
}
