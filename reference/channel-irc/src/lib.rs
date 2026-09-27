//! `channel-irc`: pure, unit-testable logic (I1) -- the IRC line codec
//! (this module), CAP/SASL/registration state machine, mention detection,
//! line splitting (Task 2), the CONNECT-tunnel + TLS connector (Task 3),
//! and reply routing (Task 4). `main.rs` (Task 5) is config plus the two
//! I/O loops.

use std::collections::BTreeMap;

/// Maximum raw line length this parser accepts, in bytes, including any
/// IRCv3 message-tags prefix -- matches the IRCv3 message-tags spec's
/// 8191-byte line-length ceiling (RFC 1459's 512 bytes plus up to 8191
/// bytes of tags is the de facto modern limit; we bound the whole line at
/// 8191 rather than track the two limits separately).
const MAX_LINE_LEN: usize = 8191;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IrcLine {
    pub tags: BTreeMap<String, String>,
    pub prefix: Option<String>,
    pub command: String,
    pub params: Vec<String>,
}

fn unescape_tag_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(';'),
            Some('s') => out.push(' '),
            Some('\\') => out.push('\\'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other), // malformed escape: pass through literally
            None => {}                      // trailing backslash: drop it
        }
    }
    out
}

fn escape_tag_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            ';' => out.push_str(r"\:"),
            ' ' => out.push_str(r"\s"),
            '\\' => out.push_str(r"\\"),
            '\r' => out.push_str(r"\r"),
            '\n' => out.push_str(r"\n"),
            other => out.push(other),
        }
    }
    out
}

/// Why [`serialize_line`] refused to serialise an [`IrcLine`].
///
/// `serialize_line`'s threat model: every field of an `IrcLine` may have
/// been built by code far from this module (e.g. Task 4's reply
/// routing), so it is treated as untrusted. Two kinds of untrusted
/// content are handled differently:
///
/// - **CR/LF** anywhere in the prefix, command, or a param is silently
///   stripped (see [`strip_crlf`]) -- it can only ever smuggle a second
///   line onto the wire, never change the meaning of the first, so
///   removing it is safe and keeps the common case (e.g. a user message
///   containing a stray newline) working without an error return. Tag
///   *values* never need stripping: [`escape_tag_value`] already turns a
///   real CR/LF into the two-char `\r`/`\n` escape sequence.
/// - Everything else that could **reshape** the line -- relocate the
///   command, misparse a tag boundary, or (for NUL, which has no escape
///   at all) simply cannot be removed without changing the data -- is
///   refused outright rather than silently rewritten. That covers: a
///   non-last param that needs trailing-encoding; an empty prefix or one
///   containing a space; a command that isn't ASCII letters or exactly
///   three ASCII digits; a tag key that's empty or contains a space,
///   `=`, `;`, or `:`; and a NUL byte anywhere (prefix, command, params,
///   tag keys, or tag values).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerializeError {
    /// A non-last param is empty, contains a space, or starts with `:`
    /// -- IRC's wire grammar gives it no legal position other than last.
    InvalidMiddleParam { index: usize },
    /// The prefix is empty, or contains a space -- either would let a
    /// reader mis-split the line and reinterpret a later word as the
    /// command.
    InvalidPrefix,
    /// The command is empty, or is not (ASCII letters only) or (exactly
    /// three ASCII digits) -- IRC's two legal command shapes. A command
    /// containing a space or `:` in particular could relocate where the
    /// command boundary falls on the wire.
    InvalidCommand,
    /// A tag key is empty, or contains a space, `=`, `;`, or `:` -- any
    /// of which would be misread as ending the key, ending the tag, or
    /// starting the next tag or the prefix.
    InvalidTagKey { key: String },
    /// A NUL byte appeared in the prefix, command, a param, a tag key,
    /// or a tag value. NUL has no IRCv3 escape and is not a legal octet
    /// in an IRC message, so it can only be refused, never sanitised.
    EmbeddedNul,
}

impl std::fmt::Display for SerializeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SerializeError::InvalidMiddleParam { index } => write!(
                f,
                "param {index} is empty, contains a space, or starts with ':', but is not the last param -- cannot be represented on the wire"
            ),
            SerializeError::InvalidPrefix => write!(
                f,
                "prefix is empty or contains a space -- cannot be represented on the wire"
            ),
            SerializeError::InvalidCommand => write!(
                f,
                "command must be non-empty ASCII letters or exactly three ASCII digits -- cannot be represented on the wire"
            ),
            SerializeError::InvalidTagKey { key } => write!(
                f,
                "tag key {key:?} is empty or contains a space, '=', ';', or ':' -- cannot be represented on the wire"
            ),
            SerializeError::EmbeddedNul => {
                write!(f, "a NUL byte cannot be represented on the wire")
            }
        }
    }
}

impl std::error::Error for SerializeError {}

/// Strips embedded CR/LF from a single line-part (command, prefix, or a
/// param) before it goes on the wire -- see [`SerializeError`] for why
/// CR/LF is sanitised while other unrepresentable content is refused.
fn strip_crlf(s: &str) -> String {
    if s.bytes().any(|b| b == b'\r' || b == b'\n') {
        s.chars().filter(|c| *c != '\r' && *c != '\n').collect()
    } else {
        s.to_string()
    }
}

fn contains_nul(s: &str) -> bool {
    s.bytes().any(|b| b == 0)
}

/// Parses one raw IRC line (no trailing `\r\n` required, but a single
/// trailing `\r\n`, lone `\n`, or lone `\r` is tolerated and stripped).
/// Returns `None` -- never panics -- for: an empty/whitespace-only line;
/// a line over [`MAX_LINE_LEN`] bytes; a line containing an embedded NUL;
/// or a line containing a CR/LF anywhere other than as that single
/// trailing terminator (a smuggled second line).
pub fn parse_line(raw: &str) -> Option<IrcLine> {
    if raw.len() > MAX_LINE_LEN {
        return None;
    }
    if raw.bytes().any(|b| b == 0) {
        return None;
    }
    let content = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .or_else(|| raw.strip_suffix('\r'))
        .unwrap_or(raw);
    if content.contains(['\r', '\n']) {
        return None;
    }

    let mut rest = content.trim_start();
    if rest.is_empty() {
        return None;
    }

    let mut tags = BTreeMap::new();
    if let Some(tag_rest) = rest.strip_prefix('@') {
        let (tag_str, after) = tag_rest.split_once(' ').unwrap_or((tag_rest, ""));
        for kv in tag_str.split(';') {
            if kv.is_empty() {
                continue;
            }
            match kv.split_once('=') {
                Some((k, v)) => {
                    tags.insert(k.to_string(), unescape_tag_value(v));
                }
                None => {
                    tags.insert(kv.to_string(), String::new());
                }
            }
        }
        rest = after.trim_start();
    }

    let mut prefix = None;
    if let Some(prefix_rest) = rest.strip_prefix(':') {
        let (p, after) = prefix_rest.split_once(' ').unwrap_or((prefix_rest, ""));
        prefix = Some(p.to_string());
        rest = after.trim_start();
    }

    if rest.is_empty() {
        return None; // tags/prefix with no command is not a valid line
    }

    let mut params = Vec::new();
    let mut command = String::new();
    let mut remaining = rest;
    let mut first = true;
    loop {
        if remaining.is_empty() {
            break;
        }
        if let Some(trailing) = remaining.strip_prefix(':') {
            params.push(trailing.to_string());
            break;
        }
        let (word, after) = remaining.split_once(' ').unwrap_or((remaining, ""));
        if first {
            command = word.to_string();
            first = false;
        } else {
            params.push(word.to_string());
        }
        remaining = after.trim_start();
    }

    if command.is_empty() {
        return None;
    }
    Some(IrcLine {
        tags,
        prefix,
        command,
        params,
    })
}

/// Inverse of [`parse_line`], always producing a `\r\n`-terminated line.
/// The last param is trailing-encoded (prefixed with `:`, never further
/// split) whenever it is empty, contains a space, or itself starts with
/// `:` -- the same three conditions that make a raw line ambiguous
/// without it. Every part is passed through [`strip_crlf`] first, so a
/// caller-supplied CR/LF anywhere in tags/prefix/command/params can never
/// smuggle a second line onto the wire; the only CR/LF in the output is
/// the single terminator this function appends itself.
///
/// Returns [`SerializeError`] -- refusing to serialise, never rewriting
/// the data -- for any of the structural problems listed on
/// [`SerializeError`]'s variants: a NUL anywhere; a non-last param that
/// needs trailing-encoding; an empty/space-containing prefix; a command
/// that isn't letters or a 3-digit code; or a tag key outside the
/// allowed charset.
pub fn serialize_line(line: &IrcLine) -> Result<String, SerializeError> {
    // NUL is never representable, anywhere -- checked first, and on the
    // raw (pre-strip) content, since nothing later strips or escapes it.
    if line.prefix.as_deref().is_some_and(contains_nul)
        || contains_nul(&line.command)
        || line.params.iter().any(|p| contains_nul(p))
        || line
            .tags
            .iter()
            .any(|(k, v)| contains_nul(k) || contains_nul(v))
    {
        return Err(SerializeError::EmbeddedNul);
    }

    // Structural validation: refuse anything that could reshape where
    // the line's fields fall apart on the wire, rather than silently
    // rewriting it. Checked against the CR/LF-stripped form, since CR/LF
    // removal is the one rewrite this function does perform.
    if let Some(prefix) = &line.prefix {
        let stripped = strip_crlf(prefix);
        if stripped.is_empty() || stripped.contains(' ') {
            return Err(SerializeError::InvalidPrefix);
        }
    }
    let command = strip_crlf(&line.command);
    let command_is_valid = !command.is_empty()
        && (command.chars().all(|c| c.is_ascii_alphabetic())
            || (command.len() == 3 && command.chars().all(|c| c.is_ascii_digit())));
    if !command_is_valid {
        return Err(SerializeError::InvalidCommand);
    }
    for k in line.tags.keys() {
        let stripped = strip_crlf(k);
        if stripped.is_empty() || stripped.contains([' ', '=', ';', ':']) {
            return Err(SerializeError::InvalidTagKey { key: k.clone() });
        }
    }
    for (i, param) in line.params.iter().enumerate() {
        let is_last = i == line.params.len() - 1;
        let needs_trailing = param.is_empty() || param.contains(' ') || param.starts_with(':');
        if needs_trailing && !is_last {
            return Err(SerializeError::InvalidMiddleParam { index: i });
        }
    }

    // Every field is now known representable; build the line.
    let mut out = String::new();
    if !line.tags.is_empty() {
        out.push('@');
        let mut first = true;
        for (k, v) in &line.tags {
            if !first {
                out.push(';');
            }
            first = false;
            out.push_str(&strip_crlf(k));
            if !v.is_empty() {
                out.push('=');
                // Not stripped: escape_tag_value already turns a real CR/LF
                // into the two-char `\r`/`\n` escape sequence, so it can
                // never smuggle a raw CR/LF onto the wire.
                out.push_str(&escape_tag_value(v));
            }
        }
        out.push(' ');
    }
    if let Some(prefix) = &line.prefix {
        out.push(':');
        out.push_str(&strip_crlf(prefix));
        out.push(' ');
    }
    out.push_str(&command);
    for (i, param) in line.params.iter().enumerate() {
        out.push(' ');
        let is_last = i == line.params.len() - 1;
        let needs_trailing =
            is_last && (param.is_empty() || param.contains(' ') || param.starts_with(':'));
        if needs_trailing {
            out.push(':');
        }
        out.push_str(&strip_crlf(param));
    }
    out.push_str("\r\n");
    Ok(out)
}

#[cfg(test)]
mod codec_tests {
    use super::*;

    #[test]
    fn a_bare_privmsg_with_no_tags_or_prefix_round_trips() {
        let line = parse_line("PRIVMSG #kubeclaw :hello there").unwrap();
        assert!(line.tags.is_empty());
        assert_eq!(line.prefix, None);
        assert_eq!(line.command, "PRIVMSG");
        assert_eq!(line.params, vec!["#kubeclaw", "hello there"]);
        assert_eq!(
            serialize_line(&line).unwrap(),
            "PRIVMSG #kubeclaw :hello there\r\n"
        );
    }

    #[test]
    fn a_prefixed_message_with_tags_parses_all_three_parts() {
        let raw = "@msgid=abc123;account=alice :alice!a@host PRIVMSG #kubeclaw :hi";
        let line = parse_line(raw).unwrap();
        assert_eq!(line.tags.get("msgid"), Some(&"abc123".to_string()));
        assert_eq!(line.tags.get("account"), Some(&"alice".to_string()));
        assert_eq!(line.prefix, Some("alice!a@host".to_string()));
        assert_eq!(line.command, "PRIVMSG");
        assert_eq!(line.params, vec!["#kubeclaw", "hi"]);
    }

    #[test]
    fn escaped_tag_values_are_unescaped_on_parse_and_escaped_on_serialize() {
        // IRCv3 message-tags escaping: \: -> ';', \s -> ' ', \\ -> '\',
        // \r -> CR, \n -> LF.
        let raw = r"@account=alice\sbob;note=a\:b PING :x";
        let line = parse_line(raw).unwrap();
        assert_eq!(line.tags.get("account"), Some(&"alice bob".to_string()));
        assert_eq!(line.tags.get("note"), Some(&"a;b".to_string()));

        let out = IrcLine {
            tags: BTreeMap::from([("account".to_string(), "alice bob".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&out).unwrap();
        assert!(
            serialized.starts_with(r"@account=alice\sbob "),
            "got: {serialized}"
        );
    }

    #[test]
    fn a_backslash_in_a_tag_value_round_trips() {
        let raw = r"@note=a\\b PING :x";
        let line = parse_line(raw).unwrap();
        assert_eq!(line.tags.get("note"), Some(&r"a\b".to_string()));

        let out = IrcLine {
            tags: BTreeMap::from([("note".to_string(), r"a\b".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&out).unwrap();
        assert!(serialized.starts_with(r"@note=a\\b "), "got: {serialized}");
    }

    #[test]
    fn a_cr_in_a_tag_value_round_trips() {
        let raw = r"@note=a\rb PING :x";
        let line = parse_line(raw).unwrap();
        assert_eq!(line.tags.get("note"), Some(&"a\rb".to_string()));

        let out = IrcLine {
            tags: BTreeMap::from([("note".to_string(), "a\rb".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&out).unwrap();
        assert!(serialized.starts_with(r"@note=a\rb "), "got: {serialized}");
    }

    #[test]
    fn a_lf_in_a_tag_value_round_trips() {
        let raw = r"@note=a\nb PING :x";
        let line = parse_line(raw).unwrap();
        assert_eq!(line.tags.get("note"), Some(&"a\nb".to_string()));

        let out = IrcLine {
            tags: BTreeMap::from([("note".to_string(), "a\nb".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&out).unwrap();
        assert!(serialized.starts_with(r"@note=a\nb "), "got: {serialized}");
    }

    #[test]
    fn a_valueless_flag_tag_parses_as_an_empty_string() {
        let line = parse_line("@k2 PING :x").unwrap();
        assert_eq!(line.tags.get("k2"), Some(&String::new()));

        let line2 = parse_line("@a=1;k2 PING :x").unwrap();
        assert_eq!(line2.tags.get("a"), Some(&"1".to_string()));
        assert_eq!(line2.tags.get("k2"), Some(&String::new()));
    }

    #[test]
    fn a_valueless_flag_tag_round_trips_without_an_equals_sign() {
        let out = IrcLine {
            tags: BTreeMap::from([("k2".to_string(), String::new())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&out).unwrap(), "@k2 PING x\r\n");
    }

    #[test]
    fn a_trailing_param_containing_a_colon_and_spaces_is_preserved_verbatim() {
        let line = parse_line("PRIVMSG #c :time is 10:30, ok?").unwrap();
        assert_eq!(line.params, vec!["#c", "time is 10:30, ok?"]);
    }

    #[test]
    fn params_with_no_trailing_marker_are_split_on_single_spaces() {
        let line = parse_line("JOIN #kubeclaw").unwrap();
        assert_eq!(line.command, "JOIN");
        assert_eq!(line.params, vec!["#kubeclaw"]);
    }

    #[test]
    fn an_empty_line_returns_none_control_a_command_only_line_parses() {
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("   "), None);
        assert!(parse_line("PING :abc").is_some());
    }

    #[test]
    fn serialize_omits_the_tags_prefix_when_none_are_present() {
        let line = IrcLine {
            command: "NICK".to_string(),
            params: vec!["kubeclaw".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line).unwrap(), "NICK kubeclaw\r\n");
    }

    #[test]
    fn serialize_adds_a_trailing_colon_only_when_the_last_param_needs_it() {
        // "needs it" = empty, or contains a space, or starts with ':'.
        let plain = IrcLine {
            command: "JOIN".to_string(),
            params: vec!["#kubeclaw".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&plain).unwrap(), "JOIN #kubeclaw\r\n");

        let with_space = IrcLine {
            command: "PRIVMSG".to_string(),
            params: vec!["#kubeclaw".to_string(), "hi there".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&with_space).unwrap(),
            "PRIVMSG #kubeclaw :hi there\r\n"
        );
    }

    #[test]
    fn a_middle_param_that_is_empty_is_refused() {
        let line = IrcLine {
            command: "FOO".to_string(),
            params: vec![String::new(), "bar".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidMiddleParam { index: 0 })
        );
    }

    #[test]
    fn a_middle_param_containing_a_space_is_refused() {
        let line = IrcLine {
            command: "FOO".to_string(),
            params: vec!["has space".to_string(), "bar".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidMiddleParam { index: 0 })
        );
    }

    #[test]
    fn a_middle_param_starting_with_a_colon_is_refused() {
        let line = IrcLine {
            command: "FOO".to_string(),
            params: vec![":oops".to_string(), "bar".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidMiddleParam { index: 0 })
        );
    }

    #[test]
    fn the_same_unrepresentable_text_serialises_fine_as_the_last_param() {
        // Positive control for the three refusal tests above: the exact
        // same three texts, each moved to the last position, are all
        // legally representable as a trailing param.
        for text in ["", "has space", ":oops"] {
            let line = IrcLine {
                command: "FOO".to_string(),
                params: vec!["bar".to_string(), text.to_string()],
                ..Default::default()
            };
            assert_eq!(
                serialize_line(&line).unwrap(),
                format!("FOO bar :{text}\r\n"),
                "text: {text:?}"
            );
        }
    }

    #[test]
    fn a_trailing_param_that_itself_starts_with_a_colon_round_trips() {
        let line = IrcLine {
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), ":foo".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&line).unwrap();
        assert_eq!(serialized, "PRIVMSG #c ::foo\r\n");

        let parsed = parse_line(&serialized).unwrap();
        assert_eq!(parsed.params, vec!["#c", ":foo"]);
    }

    #[test]
    fn a_line_of_exactly_the_max_length_still_parses() {
        // "PRIVMSG #c :" (12 bytes) + filler to hit exactly MAX_LINE_LEN.
        let prefix = "PRIVMSG #c :";
        let filler = "x".repeat(MAX_LINE_LEN - prefix.len());
        let raw = format!("{prefix}{filler}");
        assert_eq!(raw.len(), MAX_LINE_LEN);
        let line = parse_line(&raw).unwrap();
        assert_eq!(line.params[1].len(), filler.len());
    }

    #[test]
    fn a_line_over_the_max_length_is_rejected_not_panicked_on() {
        let prefix = "PRIVMSG #c :";
        let filler = "x".repeat(MAX_LINE_LEN - prefix.len() + 1);
        let raw = format!("{prefix}{filler}");
        assert!(raw.len() > MAX_LINE_LEN);
        assert_eq!(parse_line(&raw), None);
    }

    #[test]
    fn an_embedded_nul_is_rejected_not_panicked_on() {
        assert_eq!(parse_line("PRIVMSG #c :hi\0there"), None);
    }

    #[test]
    fn an_embedded_cr_or_lf_before_the_end_is_rejected() {
        // A single well-formed trailing terminator is fine; a second,
        // embedded one is a smuggled extra protocol line and must not be
        // silently accepted as part of the trailing param.
        assert_eq!(parse_line("PRIVMSG #c :hi\r\nQUIT :bye"), None);
        assert_eq!(parse_line("PRIVMSG #c :hi\nQUIT :bye"), None);
        assert_eq!(parse_line("PRIVMSG #c :hi\rQUIT :bye"), None);
        // But exactly one trailing CRLF/LF/CR is still tolerated and
        // stripped, per the doc comment on parse_line.
        assert!(parse_line("PING :abc\r\n").is_some());
        assert!(parse_line("PING :abc\n").is_some());
        assert!(parse_line("PING :abc\r").is_some());
    }

    #[test]
    fn serialize_never_emits_embedded_cr_or_lf() {
        let line = IrcLine {
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), "hi\r\nQUIT :bye".to_string()],
            ..Default::default()
        };
        let out = serialize_line(&line).unwrap();
        let body = out.strip_suffix("\r\n").expect("terminator");
        assert!(!body.contains('\r') && !body.contains('\n'), "got: {out:?}");
    }

    #[test]
    fn serialize_sanitises_a_dirty_command_and_prefix_too() {
        let line = IrcLine {
            prefix: Some("evil\r\nQUIT".to_string()),
            command: "PRIV\nMSG".to_string(),
            params: vec!["#c".to_string()],
            ..Default::default()
        };
        let out = serialize_line(&line).unwrap();
        let body = out.strip_suffix("\r\n").expect("terminator");
        assert!(!body.contains('\r') && !body.contains('\n'), "got: {out:?}");
    }

    // --- fix round 2: prefix/command/tag-key reshaping, and NUL -------

    #[test]
    fn a_prefix_containing_a_space_is_refused_not_silently_reshaped() {
        // Regression: this used to serialise as
        // `:nick evil PRIVMSG #c :hi\r\n`, which reparses with command
        // "evil" instead of "PRIVMSG" -- the prefix silently relocated
        // the command. Refuse it instead of ever emitting that line.
        let line = IrcLine {
            prefix: Some("nick evil".to_string()),
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), "hi".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidPrefix));
    }

    #[test]
    fn an_empty_prefix_is_refused() {
        let line = IrcLine {
            prefix: Some(String::new()),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidPrefix));
    }

    #[test]
    fn a_valid_prefix_round_trips() {
        // Positive control for the two prefix-refusal tests above.
        let line = IrcLine {
            prefix: Some("nick!user@host".to_string()),
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), "hi there".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&line).unwrap();
        assert_eq!(serialized, ":nick!user@host PRIVMSG #c :hi there\r\n");
        let parsed = parse_line(&serialized).unwrap();
        assert_eq!(parsed.prefix, Some("nick!user@host".to_string()));
        assert_eq!(parsed.command, "PRIVMSG");
    }

    #[test]
    fn an_empty_command_is_refused() {
        let line = IrcLine {
            command: String::new(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidCommand));
    }

    #[test]
    fn a_command_containing_a_space_is_refused_not_silently_reshaped() {
        // Regression: this used to serialise as `PRIV MSG #c :hi\r\n`,
        // which reparses with command "PRIV" and an extra leading param
        // "MSG".
        let line = IrcLine {
            command: "PRIV MSG".to_string(),
            params: vec!["#c".to_string(), "hi".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidCommand));
    }

    #[test]
    fn a_command_containing_a_colon_is_refused() {
        let line = IrcLine {
            command: "PRIV:MSG".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidCommand));
    }

    #[test]
    fn a_four_digit_numeric_command_is_refused() {
        let line = IrcLine {
            command: "1234".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidCommand));
    }

    #[test]
    fn a_three_digit_numeric_reply_command_round_trips() {
        // Positive control for the command-refusal tests above (the
        // second of the two legal command shapes: three ASCII digits).
        let line = IrcLine {
            command: "001".to_string(),
            params: vec!["nick".to_string(), "Welcome aboard".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&line).unwrap();
        assert_eq!(serialized, "001 nick :Welcome aboard\r\n");
        let parsed = parse_line(&serialized).unwrap();
        assert_eq!(parsed.command, "001");
    }

    #[test]
    fn a_tag_key_containing_a_space_is_refused_not_silently_reshaped() {
        let line = IrcLine {
            tags: BTreeMap::from([("bad key".to_string(), "v".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidTagKey {
                key: "bad key".to_string()
            })
        );
    }

    #[test]
    fn tag_keys_containing_a_reserved_separator_are_refused() {
        for key in ["has=eq", "has;semi", "has:colon"] {
            let line = IrcLine {
                tags: BTreeMap::from([(key.to_string(), "v".to_string())]),
                command: "PING".to_string(),
                params: vec!["x".to_string()],
                ..Default::default()
            };
            assert_eq!(
                serialize_line(&line),
                Err(SerializeError::InvalidTagKey {
                    key: key.to_string()
                }),
                "key: {key:?}"
            );
        }
    }

    #[test]
    fn an_empty_tag_key_is_refused() {
        let line = IrcLine {
            tags: BTreeMap::from([(String::new(), "v".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidTagKey { key: String::new() })
        );
    }

    #[test]
    fn a_valid_tag_key_round_trips() {
        // Positive control for the three tag-key-refusal tests above.
        let line = IrcLine {
            tags: BTreeMap::from([("msgid".to_string(), "abc".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&line).unwrap();
        assert_eq!(serialized, "@msgid=abc PING x\r\n");
        let parsed = parse_line(&serialized).unwrap();
        assert_eq!(parsed.tags.get("msgid"), Some(&"abc".to_string()));
    }

    #[test]
    fn a_nul_in_the_prefix_is_refused() {
        let line = IrcLine {
            prefix: Some("nick\0evil".to_string()),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::EmbeddedNul));
    }

    #[test]
    fn a_nul_in_the_command_is_refused() {
        let line = IrcLine {
            command: "PI\0NG".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::EmbeddedNul));
    }

    #[test]
    fn a_nul_in_a_param_is_refused() {
        let line = IrcLine {
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), "hi\0there".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::EmbeddedNul));
    }

    #[test]
    fn a_nul_in_a_tag_key_is_refused() {
        let line = IrcLine {
            tags: BTreeMap::from([("bad\0key".to_string(), "v".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::EmbeddedNul));
    }

    #[test]
    fn a_nul_in_a_tag_value_is_refused() {
        let line = IrcLine {
            tags: BTreeMap::from([("note".to_string(), "bad\0value".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::EmbeddedNul));
    }

    #[test]
    fn a_line_with_no_nul_anywhere_serialises_fine() {
        // Positive control for the five NUL-refusal tests above.
        let line = IrcLine {
            tags: BTreeMap::from([("msgid".to_string(), "abc".to_string())]),
            prefix: Some("nick!user@host".to_string()),
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), "hi there".to_string()],
        };
        assert!(serialize_line(&line).is_ok());
    }
}
