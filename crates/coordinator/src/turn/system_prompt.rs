//! The operator system prompt: its size cap and validation (spec 2026-10-20 §3).

/// Cap on an operator system prompt, in UTF-8 bytes. One constant for the admin check and the env default.
pub const SYSTEM_PROMPT_MAX_BYTES: usize = 32768;

/// Why `s` is not an acceptable system prompt, `None` when it is.
pub fn system_prompt_problem(s: &str) -> Option<&'static str> {
    if s.len() > SYSTEM_PROMPT_MAX_BYTES {
        Some("system_prompt is longer than 32768 bytes")
    } else if s.trim().is_empty() {
        Some("system_prompt is blank")
    } else if s.contains('\0') {
        Some("system_prompt contains a NUL character")
    } else {
        None
    }
}

/// The deployment default prompt from `KUBECLAW_DEFAULT_SYSTEM_PROMPT`: unset, empty or whitespace-only is no
/// default; over the cap is an error (never truncated). The value is not trimmed.
pub fn parse_default_system_prompt(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw {
        None => Ok(None),
        Some(s) if s.trim().is_empty() => Ok(None),
        Some(s) if s.len() > SYSTEM_PROMPT_MAX_BYTES => Err(format!(
            "KUBECLAW_DEFAULT_SYSTEM_PROMPT is longer than {SYSTEM_PROMPT_MAX_BYTES} bytes"
        )),
        Some(s) => Ok(Some(s.to_string())),
    }
}

/// Startup's read of the default prompt through `get`, so a test can drive the function `main` calls.
pub fn default_system_prompt_from_env(
    get: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<String>> {
    parse_default_system_prompt(get("KUBECLAW_DEFAULT_SYSTEM_PROMPT").as_deref())
        .map_err(|e| anyhow::anyhow!(e))
}

/// The prompt a turn sends: the instance's, else the deployment default.
pub fn effective_system_prompt(instance: Option<&str>, default: Option<&str>) -> Option<String> {
    instance.or(default).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_prompt_prefers_the_instance_then_the_default() {
        assert_eq!(
            effective_system_prompt(Some("i"), Some("d")).as_deref(),
            Some("i")
        );
        assert_eq!(
            effective_system_prompt(Some("i"), None).as_deref(),
            Some("i")
        );
        assert_eq!(
            effective_system_prompt(None, Some("d")).as_deref(),
            Some("d")
        );
        assert_eq!(effective_system_prompt(None, None), None);
    }

    #[test]
    fn default_prompt_parsing() {
        assert_eq!(parse_default_system_prompt(None), Ok(None));
        assert_eq!(parse_default_system_prompt(Some("")), Ok(None));
        assert_eq!(parse_default_system_prompt(Some("  \n")), Ok(None));
        // Not trimmed.
        assert_eq!(
            parse_default_system_prompt(Some(" x ")),
            Ok(Some(" x ".to_string()))
        );
        assert_eq!(
            parse_default_system_prompt(Some(&"a".repeat(32769))),
            Err("KUBECLAW_DEFAULT_SYSTEM_PROMPT is longer than 32768 bytes".to_string())
        );
        assert!(parse_default_system_prompt(Some(&"a".repeat(32768))).is_ok());
    }

    #[test]
    fn accepts_a_normal_prompt() {
        assert_eq!(system_prompt_problem("be brief"), None);
    }

    #[test]
    fn the_cap_is_in_bytes_not_chars() {
        // 'é' is 2 bytes: 16384 of them is exactly the cap, one more byte is over.
        let at_cap = "é".repeat(SYSTEM_PROMPT_MAX_BYTES / 2);
        assert_eq!(at_cap.len(), SYSTEM_PROMPT_MAX_BYTES);
        assert!(at_cap.chars().count() < SYSTEM_PROMPT_MAX_BYTES);
        assert_eq!(system_prompt_problem(&at_cap), None);
        let over = format!("{at_cap}a");
        assert_eq!(over.len(), 32769);
        assert_eq!(
            system_prompt_problem(&over),
            Some("system_prompt is longer than 32768 bytes")
        );
    }

    #[test]
    fn refuses_blank_and_nul() {
        assert_eq!(
            system_prompt_problem("  \n"),
            Some("system_prompt is blank")
        );
        assert_eq!(system_prompt_problem(""), Some("system_prompt is blank"));
        assert_eq!(
            system_prompt_problem("a\0b"),
            Some("system_prompt contains a NUL character")
        );
    }
}
