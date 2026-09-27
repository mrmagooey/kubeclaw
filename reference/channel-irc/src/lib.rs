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
/// IRC's wire grammar lets only the *last* param use trailing-param
/// encoding (a leading `:`, allowing spaces and an embedded `:`). A
/// middle param that is empty, contains a space, or starts with `:` has
/// no legal representation -- serialising it as a bare word would either
/// truncate it at the first space or be misread as the start of the
/// trailing param, silently corrupting the line on the wire. There is no
/// way to sanitise that away without changing the caller's data, so this
/// case is refused instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerializeError {
    /// Index into `IrcLine::params` of the offending param.
    pub param_index: usize,
}

impl std::fmt::Display for SerializeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "param {} is empty, contains a space, or starts with ':', but is not the last param -- cannot be represented on the wire",
            self.param_index
        )
    }
}

impl std::error::Error for SerializeError {}

/// Strips embedded CR/LF from a single line-part (command, prefix, or a
/// param) before it goes on the wire. Every part here is untrusted in the
/// sense that it may have been built by code far from this module (e.g.
/// Task 4's reply routing) -- serialisation must never let one make it
/// onto the wire as a smuggled extra line, so we sanitise rather than
/// trust the caller.
fn strip_crlf(s: &str) -> String {
    if s.bytes().any(|b| b == b'\r' || b == b'\n') {
        s.chars().filter(|c| *c != '\r' && *c != '\n').collect()
    } else {
        s.to_string()
    }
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
/// Returns [`SerializeError`] if any *non-last* param is empty, contains
/// a space, or starts with `:` -- see [`SerializeError`] for why that
/// case cannot be sanitised instead.
pub fn serialize_line(line: &IrcLine) -> Result<String, SerializeError> {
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
    out.push_str(&strip_crlf(&line.command));
    for (i, param) in line.params.iter().enumerate() {
        let is_last = i == line.params.len() - 1;
        let needs_trailing = param.is_empty() || param.contains(' ') || param.starts_with(':');
        if needs_trailing && !is_last {
            return Err(SerializeError { param_index: i });
        }
        out.push(' ');
        if needs_trailing {
            // Only reachable when is_last, given the refusal above.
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
            Err(SerializeError { param_index: 0 })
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
            Err(SerializeError { param_index: 0 })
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
            Err(SerializeError { param_index: 0 })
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
}
