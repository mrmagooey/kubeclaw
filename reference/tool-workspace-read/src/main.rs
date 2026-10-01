use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Read;

#[derive(Deserialize)]
struct ToolInvocation {
    #[allow(dead_code)]
    tool: String,
    #[allow(dead_code)]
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

fn main() -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("reading invocation from stdin")?;
    let invocation: ToolInvocation =
        serde_json::from_str(&input).context("parsing invocation JSON")?;
    let result = run(&invocation.workspace);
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
}
