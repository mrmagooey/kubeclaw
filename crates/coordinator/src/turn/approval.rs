//! Tool-approval primitives (spec 3.4-3.7, 4.2): the code generator, the `/approve` / `/deny` parser, the canonical
//! argument renderer, the `gated()` predicate and the in-memory pending registry. Pure and I/O-free; the turn loop and
//! the channel wire them in.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::turn::control::{Owner, SlotKey};
use crate::turn::tools::ToolSource;

/// 31 characters: digits and capitals without the confusable `0 1 I L O`.
pub const CODE_ALPHABET: &[u8; 31] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
pub const CODE_LEN: usize = 6;
/// Default for `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (docs/specs/2026-11-09-v2-approval-args-ceiling.md): the largest
/// canonical-args size (bytes) a prompt may show; over it the call is refused with `args_too_large`.
pub const DEFAULT_APPROVAL_MAX_ARGS_BYTES: usize = 4000;
/// The bounds `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` accepts; also what `TurnControl::with_approval_max_args_bytes` clamps to.
pub const MIN_APPROVAL_MAX_ARGS_BYTES: usize = 1000;
pub const MAX_APPROVAL_MAX_ARGS_BYTES: usize = 32768;
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 120;

/// A byte is accepted only below 248 = 31 * 8, so `% 31` is unbiased.
const REJECT_AT: u8 = 248;

pub fn generate_code() -> String {
    let mut buf = [0u8; 32];
    loop {
        OsRng.fill_bytes(&mut buf);
        if let Some(c) = code_from_bytes(&mut buf.iter().copied()) {
            return c;
        }
    }
}

/// Pure core of `generate_code`: rejection-samples `CODE_LEN` characters, `None` if the bytes run out first.
pub fn code_from_bytes(bytes: &mut impl Iterator<Item = u8>) -> Option<String> {
    let mut code = String::with_capacity(CODE_LEN);
    for b in bytes {
        if b >= REJECT_AT {
            continue;
        }
        code.push(CODE_ALPHABET[(b % 31) as usize] as char);
        if code.len() == CODE_LEN {
            return Some(code);
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Deny,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// `code: None` = a token is present but is not a well-formed code (the no-match path, not usage).
    Decide {
        decision: Decision,
        code: Option<String>,
    },
    Usage,
}

/// `None` = not a command (an ordinary message).
pub fn parse_command(effective_text: &str) -> Option<Command> {
    let t = effective_text.trim_start();
    let (word, rest) = match t.find(char::is_whitespace) {
        Some(i) => t.split_at(i),
        None => (t, ""),
    };
    let decision = if word.eq_ignore_ascii_case("/approve") {
        Decision::Approve
    } else if word.eq_ignore_ascii_case("/deny") {
        Decision::Deny
    } else {
        return None;
    };
    let mut tokens = rest.split_whitespace();
    let (Some(tok), None) = (tokens.next(), tokens.next()) else {
        return Some(Command::Usage);
    };
    let upper = tok.to_ascii_uppercase();
    let well_formed = upper.len() == CODE_LEN && upper.bytes().all(|b| CODE_ALPHABET.contains(&b));
    Some(Command::Decide {
        decision,
        code: well_formed.then_some(upper),
    })
}

/// Compact JSON with object keys sorted at every level (independent of serde_json's `preserve_order`).
pub fn canonical_args(args: &Value) -> String {
    /// A JSON string literal; bidi controls and invisible format characters become lowercase `\uXXXX`, so the shown
    /// text cannot differ from what runs (the escaped text parses back to the identical value).
    fn string_lit(s: &str, out: &mut String) {
        for c in serde_json::to_string(s).unwrap_or_default().chars() {
            if matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}'
                | '\u{061c}' | '\u{2060}' | '\u{feff}')
            {
                out.push_str(&format!("\\u{:04x}", c as u32));
            } else {
                out.push(c);
            }
        }
    }
    fn write(v: &Value, out: &mut String) {
        match v {
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(x, out);
                }
                out.push(']');
            }
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    string_lit(k, out);
                    out.push(':');
                    write(&m[k], out);
                }
                out.push('}');
            }
            Value::String(st) => string_lit(st, out),
            scalar => out.push_str(&serde_json::to_string(scalar).unwrap_or_default()),
        }
    }
    let mut out = String::new();
    write(args, &mut out);
    out
}

pub fn render_prompt(tool: &str, canonical_args: &str, code: &str, expires_at: DateTime<Utc>, seconds: u64) -> String {
    render_prompt_noted(tool, canonical_args, code, expires_at, seconds, None)
}

/// [`render_prompt`] plus, when a guard rewrote the arguments shown, the line `arguments were modified by guard <cap>` directly
/// under them (docs/specs/2026-10-30-v2-tool-call-guard.md 4.6). `rewritten_by` is a validated capability name.
pub fn render_prompt_noted(
    tool: &str,
    canonical_args: &str,
    code: &str,
    expires_at: DateTime<Utc>,
    seconds: u64,
    rewritten_by: Option<&str>,
) -> String {
    render_prompt_asked(tool, canonical_args, code, expires_at, seconds, rewritten_by, &[])
}

/// [`render_prompt_noted`] plus, per guard that asked for the approval (capability-name order), the line
/// `approval requested by guard <cap>` and, when it gave one, `reason given by guard <cap>: "<reason>"`
/// (docs/specs/2026-11-12-v2-tool-call-ask.md 4.4). Capability names are validated; each reason is already sanitised to one line.
pub fn render_prompt_asked(
    tool: &str,
    canonical_args: &str,
    code: &str,
    expires_at: DateTime<Utc>,
    seconds: u64,
    rewritten_by: Option<&str>,
    asked_by: &[(&str, Option<&str>)],
) -> String {
    let mut note = rewritten_by
        .map(|c| format!("\n{}", super::hooks::arguments_modified_note(c)))
        .unwrap_or_default();
    for (cap, reason) in asked_by {
        note.push_str(&format!("\napproval requested by guard {cap}"));
        if let Some(r) = reason {
            note.push_str(&format!("\nreason given by guard {cap}: \"{r}\""));
        }
    }
    format!(
        "Approval needed: the assistant wants to run the tool {tool} with these arguments:\n{canonical_args}{note}\n\n\
         To allow it, reply: /approve {code}\nTo refuse it, reply: /deny {code}\n\
         This request expires at {} UTC (in {seconds} seconds).",
        expires_at.format("%H:%M:%S")
    )
}

/// Whether a call to a tool of this source needs approval (spec 4.1). Builtins and hooks are never gated.
pub fn gated(source: &ToolSource) -> bool {
    match source {
        ToolSource::Registry(m) => m.requires_approval,
        ToolSource::Capability {
            capability,
            raw_tool_name,
        } => capability.approval_gated(raw_tool_name),
        ToolSource::Builtin(_) => false,
    }
}

/// `gated`, ORed with the operator egress profile's `requires_approval` (P9). The flag applies to registry tools only.
pub fn gated_with(source: &ToolSource, profile_requires_approval: bool) -> bool {
    gated(source) || (profile_requires_approval && matches!(source, ToolSource::Registry(_)))
}

#[derive(Debug, PartialEq, Eq)]
pub struct NoMatch;

struct Entry {
    code: String,
    owner: Owner,
    deadline: Instant,
    tx: Option<oneshot::Sender<Decision>>,
}

/// At most one pending approval per conversation slot (turns per slot are sequential). A statically approval-gated call is a barrier in
/// the parallel schedule: it never overlaps any other call of its turn. A call a guard asked about is not: it can prompt while earlier
/// admitted siblings of its segment are still running (docs/specs/2026-11-12-v2-tool-call-ask.md section 3).
#[derive(Default)]
pub struct ApprovalRegistry {
    inner: Mutex<HashMap<SlotKey, Entry>>,
}

/// Removes its entry on drop, but only while the entry is still the one it registered (same code).
pub struct Guard<'a> {
    registry: &'a ApprovalRegistry,
    key: SlotKey,
    code: String,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let mut map = self.registry.lock();
        if map.get(&self.key).is_some_and(|e| e.code == self.code) {
            map.remove(&self.key);
        }
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Returned by `register` when the slot already has a pending entry (a bug in the caller; it fails the call closed).
#[derive(Debug, PartialEq, Eq)]
pub struct Collision;

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SlotKey, Entry>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers the single pending entry of `key`. The returned `DateTime` is for display only; expiry is tracked on
    /// the tokio clock.
    #[allow(clippy::type_complexity)]
    pub fn register(
        &self,
        key: &SlotKey,
        owner: Owner,
        _tool: &str,
        timeout: Duration,
    ) -> Result<
        (
            String,
            oneshot::Receiver<Decision>,
            Guard<'_>,
            DateTime<Utc>,
        ),
        Collision,
    > {
        let mut map = self.lock();
        // An entry past its deadline is vacant: overwrite it (its sender drops, so the old receiver sees a closed channel).
        if map.get(key).is_some_and(|e| Instant::now() < e.deadline) {
            return Err(Collision);
        }
        let code = generate_code();
        let (tx, rx) = oneshot::channel();
        map.insert(
            key.clone(),
            Entry {
                code: code.clone(),
                owner,
                deadline: Instant::now() + timeout,
                tx: Some(tx),
            },
        );
        let expires_at = Utc::now()
            + chrono::Duration::from_std(timeout).unwrap_or_else(|_| chrono::Duration::zero());
        Ok((
            code.clone(),
            rx,
            Guard {
                registry: self,
                key: key.clone(),
                code,
            },
            expires_at,
        ))
    }

    /// No entry, expired, wrong owner and wrong code are indistinguishable (`NoMatch`) and leave a live entry untouched.
    pub fn decide(
        &self,
        key: &SlotKey,
        owner: &Owner,
        code: &str,
        decision: Decision,
    ) -> Result<(), NoMatch> {
        let mut map = self.lock();
        let Some(e) = map.get(key) else {
            return Err(NoMatch);
        };
        if Instant::now() >= e.deadline {
            map.remove(key);
            return Err(NoMatch);
        }
        let code_ok = ct_eq(e.code.as_bytes(), code.to_ascii_uppercase().as_bytes());
        if e.owner != *owner || !code_ok {
            return Err(NoMatch);
        }
        // A gone receiver (the turn's wait was dropped) means the call will never run: not a success.
        match map.remove(key).and_then(|mut e| e.tx.take()) {
            Some(tx) => tx.send(decision).map_err(|_| NoMatch),
            None => Err(NoMatch),
        }
    }

    pub fn pending(&self, key: &SlotKey) -> bool {
        self.lock().contains_key(key)
    }
}

/// Why a gated call was refused before dispatch (spec 4.1). `reason()` is the audit reason; `text()` is what the model sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Declined,
    Expired,
    NoUser,
    ArgsTooLarge,
    PromptFailed,
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::Declined => "declined",
            Refusal::Expired => "expired",
            Refusal::NoUser => "no_user",
            Refusal::ArgsTooLarge => "args_too_large",
            Refusal::PromptFailed => "prompt_failed",
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Refusal::Declined => "The user declined this tool call.",
            Refusal::Expired => "This tool call was not approved before the approval request expired.",
            Refusal::NoUser => "This tool requires approval but no user is present to approve it.",
            Refusal::ArgsTooLarge => "This tool call needs approval but its arguments are too large to review.",
            Refusal::PromptFailed => "The approval request could not be delivered to the user, so the tool call was not run.",
        }
    }
}

pub const RECORD_FAILED_TEXT: &str = "The approval could not be recorded, so the tool call was not run.";

/// What a refusal is remembered under: a statically gated tool by qualified name (any arguments), a guard-asked call by tool and
/// canonical arguments (the same tool with other arguments is asked again).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ApprovalKey {
    Tool(String),
    Call { tool: String, canonical_args: String },
}

/// Per-turn first refusal text by [`ApprovalKey`]: a call refused once is not offered for approval again this turn.
#[derive(Default)]
pub struct TurnApprovals {
    refused: Mutex<HashMap<ApprovalKey, &'static str>>,
}

impl TurnApprovals {
    pub fn recorded(&self, key: &ApprovalKey) -> Option<&'static str> {
        self.refused.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied()
    }

    /// The first refusal wins.
    pub fn record(&self, key: &ApprovalKey, r: Refusal) {
        self.refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_insert(r.text());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::control::{Owner, SlotKey};
    use kubeclaw_store::PrincipalId;
    use std::time::Duration;

    fn key() -> SlotKey {
        SlotKey::new("chan", "conv")
    }
    fn owner(p: u128) -> Owner {
        Owner::new(PrincipalId(uuid::Uuid::from_u128(p)), "native")
    }

    #[test]
    fn refusal_reasons_and_texts_and_first_refusal_wins() {
        let all = [
            (Refusal::Declined, "declined", "The user declined this tool call."),
            (Refusal::Expired, "expired", "This tool call was not approved before the approval request expired."),
            (Refusal::NoUser, "no_user", "This tool requires approval but no user is present to approve it."),
            (Refusal::ArgsTooLarge, "args_too_large", "This tool call needs approval but its arguments are too large to review."),
            (Refusal::PromptFailed, "prompt_failed", "The approval request could not be delivered to the user, so the tool call was not run."),
        ];
        for (r, reason, text) in all {
            assert_eq!((r.reason(), r.text()), (reason, text));
        }
        let t = TurnApprovals::default();
        let (a, b) = (ApprovalKey::Tool("a".into()), ApprovalKey::Tool("b".into()));
        assert_eq!(t.recorded(&a), None);
        t.record(&a, Refusal::Declined);
        t.record(&a, Refusal::Expired);
        assert_eq!(t.recorded(&a), Some(Refusal::Declined.text()));
        assert_eq!(t.recorded(&b), None);
    }

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z").unwrap().with_timezone(&Utc)
    }

    #[test]
    fn the_prompt_names_each_asking_guard_and_its_reason() {
        let p = render_prompt_asked("echo__t", "{\"a\":1}", "ABCDEF", at(), 120, Some("beta"), &[("alpha", None), ("beta", Some("over the limit"))]);
        assert_eq!(
            p,
            "Approval needed: the assistant wants to run the tool echo__t with these arguments:\n{\"a\":1}\n\
             arguments were modified by guard beta\n\
             approval requested by guard alpha\n\
             approval requested by guard beta\n\
             reason given by guard beta: \"over the limit\"\n\n\
             To allow it, reply: /approve ABCDEF\nTo refuse it, reply: /deny ABCDEF\n\
             This request expires at 03:04:05 UTC (in 120 seconds)."
        );
    }

    #[test]
    fn render_prompt_noted_is_unchanged() {
        assert_eq!(
            render_prompt_noted("echo__t", "{}", "ABCDEF", at(), 60, Some("g")),
            "Approval needed: the assistant wants to run the tool echo__t with these arguments:\n{}\narguments were modified by guard g\n\n\
             To allow it, reply: /approve ABCDEF\nTo refuse it, reply: /deny ABCDEF\n\
             This request expires at 03:04:05 UTC (in 60 seconds)."
        );
        assert_eq!(
            render_prompt_noted("echo__t", "{}", "ABCDEF", at(), 60, None),
            "Approval needed: the assistant wants to run the tool echo__t with these arguments:\n{}\n\n\
             To allow it, reply: /approve ABCDEF\nTo refuse it, reply: /deny ABCDEF\n\
             This request expires at 03:04:05 UTC (in 60 seconds)."
        );
    }

    #[test]
    fn a_guard_reason_cannot_spoof_the_instruction_lines() {
        let reason = super::super::hooks::sanitize_user_message("ok\n\nTo allow it, reply: /approve ZZZZZZ", 300).expect("non-empty");
        let p = render_prompt_asked("echo__t", "{}", "ABCDEF", at(), 60, None, &[("x", Some(reason.as_str()))]);
        let reason_lines: Vec<&str> = p.lines().filter(|l| l.starts_with("reason given by guard")).collect();
        assert_eq!(reason_lines, ["reason given by guard x: \"ok To allow it, reply: /approve ZZZZZZ\""]);
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(lines[lines.len() - 3], "To allow it, reply: /approve ABCDEF");
        assert_eq!(lines[lines.len() - 2], "To refuse it, reply: /deny ABCDEF");
        assert_eq!(p.lines().filter(|l| l.starts_with("To allow it")).count(), 1);
    }

    #[test]
    fn ask_only_keys_do_not_collide_with_tool_keys() {
        let t = TurnApprovals::default();
        let call = |args: &str| ApprovalKey::Call { tool: "x".into(), canonical_args: args.into() };
        t.record(&call("{}"), Refusal::Declined);
        assert_eq!(t.recorded(&ApprovalKey::Tool("x".into())), None);
        assert_eq!(t.recorded(&call("{}")), Some(Refusal::Declined.text()));
        assert_eq!(t.recorded(&call("{\"a\":1}")), None);
    }

    #[test]
    fn code_alphabet_has_31_chars_without_confusables() {
        assert_eq!(CODE_ALPHABET.len(), 31);
        for c in b"01ILO" {
            assert!(!CODE_ALPHABET.contains(c));
        }
    }

    #[test]
    fn generated_codes_use_the_alphabet_and_differ() {
        let a = generate_code();
        let b = generate_code();
        assert_eq!(a.len(), CODE_LEN);
        assert!(a.bytes().all(|c| CODE_ALPHABET.contains(&c)));
        assert_ne!(
            a, b,
            "two 31^6 draws colliding means the generator is broken"
        );
    }

    #[test]
    fn rejection_sampling_accepts_only_bytes_below_248() {
        // 248..=255 are skipped; 0,1,2,3,4,30 -> '2','3','4','5','6','Z' (248 = 31 * 8, so no modulo bias).
        let mut it = [255u8, 248, 0, 1, 2, 3, 4, 30].into_iter();
        assert_eq!(code_from_bytes(&mut it).as_deref(), Some("23456Z"));
        let mut exhausted = [250u8, 251].into_iter();
        assert_eq!(code_from_bytes(&mut exhausted), None);
    }

    #[test]
    fn parser_accepts_commands() {
        let d = |decision, code: &str| {
            Some(Command::Decide {
                decision,
                code: Some(code.to_string()),
            })
        };
        assert_eq!(
            parse_command("/approve ab2cd3"),
            d(Decision::Approve, "AB2CD3")
        );
        assert_eq!(parse_command("/DENY ab2cd3"), d(Decision::Deny, "AB2CD3"));
        assert_eq!(
            parse_command("  \n\t/Approve\tAB2CD3  \n"),
            d(Decision::Approve, "AB2CD3")
        );
        assert_eq!(
            parse_command("\u{3000}/deny AB2CD3"),
            d(Decision::Deny, "AB2CD3")
        ); // ideographic space
    }

    #[test]
    fn parser_ordinary_messages_are_not_commands() {
        for t in [
            "/approved AB2CD3",
            "/denying AB2CD3",
            "approve AB2CD3",
            "please /approve AB2CD3",
            "",
            "/approv",
            "/approve:AB2CD3",
        ] {
            assert_eq!(parse_command(t), None, "{t:?}");
        }
    }

    #[test]
    fn parser_usage_and_malformed_tokens() {
        assert_eq!(parse_command("/approve"), Some(Command::Usage));
        assert_eq!(parse_command("/deny   "), Some(Command::Usage));
        assert_eq!(parse_command("/approve AB2CD3 extra"), Some(Command::Usage));
        // malformed token (wrong length, excluded char) is NOT a usage error: the no-match path
        for t in [
            "/approve ABC",
            "/approve ABCDEFG",
            "/approve 0O1ILX",
            "/approve ab2cd!",
        ] {
            assert_eq!(
                parse_command(t),
                Some(Command::Decide {
                    decision: Decision::Approve,
                    code: None
                }),
                "{t}"
            );
        }
    }

    #[test]
    fn canonical_args_sorts_keys_at_every_level_and_is_compact() {
        let v = serde_json::json!({"b": 1, "a": {"z": [3, {"y": 1, "x": 2}], "c": "é€😀"}});
        assert_eq!(
            canonical_args(&v),
            r#"{"a":{"c":"é€😀","z":[3,{"x":2,"y":1}]},"b":1}"#
        );
    }

    #[test]
    fn canonical_args_escapes_invisible_and_bidi_controls_as_lowercase_u_escapes() {
        let v = serde_json::json!({"k": "a\u{202e}b\u{200b}c\u{feff}", "\u{2066}key": "é€😀"});
        let text = canonical_args(&v);
        assert_eq!(
            text,
            r#"{"k":"a\u202eb\u200bc\ufeff","\u2066key":"é€😀"}"#
        );
        assert!(text.is_ascii() || text.contains("é€😀"));
        for c in ['\u{202e}', '\u{2066}', '\u{200b}', '\u{feff}'] {
            assert!(!text.contains(c));
        }
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), v);
        // every listed code point
        let all: String = ('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}')
            .chain(['\u{200e}', '\u{200f}', '\u{61c}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}'])
            .collect();
        let v2 = Value::String(all.clone());
        let t2 = canonical_args(&v2);
        assert!(t2.chars().all(|c| c.is_ascii()));
        assert_eq!(serde_json::from_str::<Value>(&t2).unwrap(), v2);
    }

    #[test]
    fn prompt_matches_the_template_exactly() {
        let t = chrono::DateTime::parse_from_rfc3339("2026-10-22T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let got = render_prompt("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120);
        let want = "Approval needed: the assistant wants to run the tool mail__send with these arguments:\n{\"to\":\"a\"}\n\nTo allow it, reply: /approve AB2CD3\nTo refuse it, reply: /deny AB2CD3\nThis request expires at 03:04:05 UTC (in 120 seconds).";
        assert_eq!(got, want);
        assert!(!got.ends_with('\n'));
    }

    #[test]
    fn a_rewrite_note_is_its_own_line_under_the_arguments() {
        let t = chrono::DateTime::parse_from_rfc3339("2026-10-22T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let plain = render_prompt("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120);
        assert_eq!(render_prompt_noted("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120, None), plain);
        let noted = render_prompt_noted("mail__send", r#"{"to":"a"}"#, "AB2CD3", t, 120, Some("ga"));
        let want = plain.replacen("{\"to\":\"a\"}\n\n", "{\"to\":\"a\"}\narguments were modified by guard ga\n\n", 1);
        assert_ne!(want, plain, "positive control: the replacement applied");
        assert_eq!(noted, want);
    }

    #[test]
    fn args_size_boundary_is_on_the_canonical_bytes() {
        let at = serde_json::json!({"k": "a".repeat(DEFAULT_APPROVAL_MAX_ARGS_BYTES - r#"{"k":""}"#.len())});
        assert_eq!(canonical_args(&at).len(), DEFAULT_APPROVAL_MAX_ARGS_BYTES);
        assert!(canonical_args(&at).len() <= DEFAULT_APPROVAL_MAX_ARGS_BYTES);
        let over = serde_json::json!({"k": "a".repeat(DEFAULT_APPROVAL_MAX_ARGS_BYTES - r#"{"k":""}"#.len() + 1)});
        assert!(canonical_args(&over).len() > DEFAULT_APPROVAL_MAX_ARGS_BYTES);
        // multi-byte: 4000 bytes counts bytes, not chars
        let multi = serde_json::json!({"k": "€".repeat(1334)});
        assert!(canonical_args(&multi).len() > DEFAULT_APPROVAL_MAX_ARGS_BYTES);
    }

    #[tokio::test]
    async fn decide_matches_case_insensitively_and_is_single_use() {
        let r = ApprovalRegistry::new();
        let (code, rx, _g, _exp) = r
            .register(&key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            r.decide(&key(), &owner(1), &code.to_lowercase(), Decision::Approve),
            Ok(())
        );
        assert_eq!(rx.await, Ok(Decision::Approve));
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
    }

    #[tokio::test]
    async fn decide_with_a_dropped_receiver_is_no_match_and_clears_the_entry() {
        let r = ApprovalRegistry::new();
        let (code, rx, _g, _e) = r
            .register(&key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        drop(rx);
        assert!(r.pending(&key()));
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
        assert!(!r.pending(&key()));
    }

    #[tokio::test]
    async fn wrong_owner_and_wrong_code_leave_the_entry_pending() {
        let r = ApprovalRegistry::new();
        let (code, _rx, _g, _e) = r
            .register(&key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            r.decide(&key(), &owner(2), &code, Decision::Deny),
            Err(NoMatch)
        );
        assert_eq!(
            r.decide(&key(), &owner(1), "ZZZZZZ", Decision::Deny),
            Err(NoMatch)
        );
        assert_eq!(
            r.decide(
                &SlotKey::new("chan", "other"),
                &owner(1),
                &code,
                Decision::Deny
            ),
            Err(NoMatch)
        );
        assert!(r.pending(&key()));
        assert_eq!(r.decide(&key(), &owner(1), &code, Decision::Deny), Ok(()));
    }

    #[tokio::test]
    async fn anonymous_owners_are_split_by_native_identity() {
        let anon = PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
        let r = ApprovalRegistry::new();
        let (code, _rx, _g, _e) = r
            .register(
                &key(),
                Owner::new(anon, "alice"),
                "t",
                Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            r.decide(&key(), &Owner::new(anon, "bob"), &code, Decision::Approve),
            Err(NoMatch)
        );
        assert_eq!(
            r.decide(&key(), &Owner::new(anon, "alice"), &code, Decision::Approve),
            Ok(())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_entry_is_no_match() {
        let r = ApprovalRegistry::new();
        let (code, _rx, _g, _e) = r
            .register(&key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
    }

    #[tokio::test]
    async fn guard_drop_removes_the_entry_and_one_entry_per_key() {
        let r = ApprovalRegistry::new();
        let (code, rx, g, _e) = r
            .register(&key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        assert!(r
            .register(&key(), owner(1), "t2", Duration::from_secs(60))
            .is_err());
        drop(g);
        assert!(!r.pending(&key()));
        assert_eq!(
            r.decide(&key(), &owner(1), &code, Decision::Approve),
            Err(NoMatch)
        );
        assert!(rx.await.is_err(), "the removed entry's sender is dropped");
        assert!(r
            .register(&key(), owner(1), "t2", Duration::from_secs(60))
            .is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_entry_is_vacant_for_register() {
        let r = ApprovalRegistry::new();
        let (old, old_rx, _g, _e) = r
            .register(&key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        let (new, _rx, _g2, _e2) = r
            .register(&key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        assert!(
            old_rx.await.is_err(),
            "the overwritten entry's sender is dropped"
        );
        assert_eq!(
            r.decide(&key(), &owner(1), &old, Decision::Approve),
            Err(NoMatch)
        );
        assert_eq!(r.decide(&key(), &owner(1), &new, Decision::Approve), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_guard_does_not_remove_the_replacement_entry() {
        let r = ApprovalRegistry::new();
        let (_a, _arx, guard_a, _e) = r
            .register(&key(), owner(1), "t", Duration::from_secs(10))
            .unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        let (b, _brx, _guard_b, _e2) = r
            .register(&key(), owner(1), "t", Duration::from_secs(60))
            .unwrap();
        drop(guard_a);
        assert!(r.pending(&key()));
        assert_eq!(r.decide(&key(), &owner(1), &b, Decision::Approve), Ok(()));
    }

    fn manifest(requires_approval: bool) -> crate::jobs::ToolManifestRow {
        crate::jobs::ToolManifestRow {
            requires_approval,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "t".to_string(),
            image: "example.com/t@sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            description: "d".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
        }
    }

    fn cap(items: &[&str], raw: &str) -> ToolSource {
        ToolSource::Capability {
            capability: kubeclaw_store::capability::CapabilityRow {
                upstream: None,
                tools: None,
                name: "c".into(),
                endpoint: "http://c".into(),
                hooks: vec![],
                user_credentials: vec![],
                uses: Default::default(),
                identity_claims: None,
                hook_config: Default::default(),
                approval_tools: items.iter().map(|s| s.to_string()).collect(),
                parallel_tools: Vec::new(),
            },
            raw_tool_name: raw.to_string(),
        }
    }

    /// Review Focus 4: the profile flag ORs into the manifest flag for REGISTRY tools only.
    #[test]
    fn gated_with_ors_the_profile_flag_for_registry_tools_only() {
        let reg = |m: bool| ToolSource::Registry(manifest(m));
        for (manifest_flag, profile_flag, expected) in
            [(false, false, false), (true, false, true), (false, true, true), (true, true, true)]
        {
            assert_eq!(gated_with(&reg(manifest_flag), profile_flag), expected, "{manifest_flag}/{profile_flag}");
        }
        // The profile flag never gates a capability tool or a builtin, and never un-gates a gated capability tool.
        assert!(!gated_with(&cap(&["send"], "read"), true));
        assert!(gated_with(&cap(&["send"], "send"), false));
        assert_eq!(gated_with(&reg(true), false), gated(&reg(true)));
        assert_eq!(gated_with(&reg(false), false), gated(&reg(false)));
    }

    #[test]
    fn gated_follows_the_registry_flag_and_capability_list() {
        // The Builtin arm is `false` by the exhaustive match in `gated`.
        assert!(gated(&ToolSource::Registry(manifest(true))));
        assert!(!gated(&ToolSource::Registry(manifest(false))));
        assert!(gated(&cap(&["send"], "send")));
        assert!(gated(&cap(&["*"], "anything")));
        assert!(!gated(&cap(&["send"], "read")));
        assert!(!gated(&cap(&[], "send")))
    }
}
