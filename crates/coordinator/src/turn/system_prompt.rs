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

#[cfg(test)]
mod tests {
    use super::*;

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
