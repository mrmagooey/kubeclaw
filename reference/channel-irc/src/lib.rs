//! `channel-irc`: pure, unit-testable logic (I1) -- the IRC line codec
//! (this module), CAP/SASL/registration state machine, mention detection,
//! line splitting (Task 2), the CONNECT-tunnel + TLS connector (Task 3),
//! and reply routing (Task 4). `main.rs` (Task 5) is config plus the two
//! I/O loops.

use std::collections::BTreeMap;

use kubeclaw_proto::channel::Inbound;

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
/// `serialize_line` never rewrites data to make it fit the wire grammar.
/// An earlier version stripped embedded CR/LF instead of refusing it,
/// which is itself unsafe: a param that is *only* CR/LF strips down to
/// empty and silently vanishes from the line; a param starting with CR
/// followed by `:oops` strips down to `:oops`, which then reparses as
/// the trailing param, silently merging two params into one. So every
/// field of an `IrcLine` (which may have been built by code far from
/// this module, e.g. Task 4's reply routing) is validated as-is, and
/// anything that doesn't fit is refused:
///
/// - a non-last param that is empty, contains a space, or starts with
///   `:` (no legal position other than last);
/// - a NUL, CR, or LF anywhere in the prefix, command, a param (in any
///   position, including the last), or a tag key -- none of the three
///   has any representation in those fields, and splitting reply text
///   across multiple wire lines is the caller's job, not this
///   function's (see [`serialize_line`]'s doc comment);
/// - an empty prefix, or one containing a space;
/// - a command that isn't (ASCII letters only) or (exactly three ASCII
///   digits) -- IRC's two legal command shapes; this also rules out a
///   NUL/CR/LF/space/`:` in the command for free;
/// - a tag key that's empty or contains a space, `=`, `;`, `:`, NUL, CR,
///   or LF;
/// - a NUL in a tag value. CR and LF remain *legal* in a tag value --
///   [`escape_tag_value`] represents them as the two-char `\r`/`\n`
///   escape sequence -- but NUL has no IRCv3 escape at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerializeError {
    /// A non-last param is empty, contains a space, or starts with `:`.
    InvalidMiddleParam { index: usize },
    /// A param -- any position, including the last -- contains a NUL,
    /// CR, or LF.
    InvalidParam { index: usize },
    /// The prefix is empty, or contains a space, NUL, CR, or LF.
    InvalidPrefix,
    /// The command is empty, or is not (ASCII letters only) or (exactly
    /// three ASCII digits).
    InvalidCommand,
    /// A tag key is empty, or contains a space, `=`, `;`, `:`, NUL, CR,
    /// or LF.
    InvalidTagKey { key: String },
    /// A tag value contains a NUL byte, which -- unlike CR/LF -- has no
    /// IRCv3 escape.
    InvalidTagValue { key: String },
}

impl std::fmt::Display for SerializeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SerializeError::InvalidMiddleParam { index } => write!(
                f,
                "param {index} is empty, contains a space, or starts with ':', but is not the last param -- cannot be represented on the wire"
            ),
            SerializeError::InvalidParam { index } => write!(
                f,
                "param {index} contains a NUL, CR, or LF -- cannot be represented on the wire"
            ),
            SerializeError::InvalidPrefix => write!(
                f,
                "prefix is empty, or contains a space, NUL, CR, or LF -- cannot be represented on the wire"
            ),
            SerializeError::InvalidCommand => write!(
                f,
                "command must be non-empty ASCII letters or exactly three ASCII digits -- cannot be represented on the wire"
            ),
            SerializeError::InvalidTagKey { key } => write!(
                f,
                "tag key {key:?} is empty, or contains a space, '=', ';', ':', NUL, CR, or LF -- cannot be represented on the wire"
            ),
            SerializeError::InvalidTagValue { key } => write!(
                f,
                "tag value for key {key:?} contains a NUL byte -- cannot be represented on the wire"
            ),
        }
    }
}

impl std::error::Error for SerializeError {}

/// True if `s` contains a NUL, CR, or LF byte -- the three octets that
/// have no representation in the prefix, command, a param, or a tag key
/// (see [`SerializeError`]).
fn contains_unrepresentable_control_char(s: &str) -> bool {
    s.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
}

/// True if `s` contains a NUL byte -- the one octet [`escape_tag_value`]
/// cannot represent in a tag value (CR and LF remain legal there via the
/// `\r`/`\n` escape sequences).
fn contains_nul(s: &str) -> bool {
    s.bytes().any(|b| b == 0)
}

/// Parses one raw IRC line (no trailing `\r\n` required, but a single
/// trailing `\r\n`, lone `\n`, or lone `\r` is tolerated and stripped).
/// Returns `None` -- never panics -- for: an empty/whitespace-only line;
/// a line over [`MAX_LINE_LEN`] bytes; a line containing an embedded NUL;
/// or a line containing a CR/LF anywhere other than as that single
/// trailing terminator (a smuggled second line).
///
/// Tokenises on the space character (`0x20`) only, never on other
/// Unicode/ASCII whitespace (tab, vertical tab, ...) -- IRC's grammar
/// uses space as the sole param separator, and a tab or similar inside a
/// param is ordinary, legal content that must survive the round trip.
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

    let mut rest = content.trim_start_matches(' ');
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
        rest = after.trim_start_matches(' ');
    }

    let mut prefix = None;
    if let Some(prefix_rest) = rest.strip_prefix(':') {
        let (p, after) = prefix_rest.split_once(' ').unwrap_or((prefix_rest, ""));
        prefix = Some(p.to_string());
        rest = after.trim_start_matches(' ');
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
        remaining = after.trim_start_matches(' ');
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
/// without it. Nothing is stripped or rewritten -- see [`SerializeError`]
/// for why -- so the only CR/LF this function ever emits is the single
/// terminator it appends itself. Splitting multi-line reply text into
/// separate wire lines is the caller's job: Task 2's line splitter
/// splits reply text on newlines before any of it reaches this function.
///
/// Returns [`SerializeError`] -- refusing to serialise, never rewriting
/// the data -- for any of the problems listed on [`SerializeError`]'s
/// variants: a non-last param that needs trailing-encoding; a NUL/CR/LF
/// anywhere it has no representation (prefix, command, any param, or a
/// tag key); an empty/space-containing prefix; a command that isn't
/// letters or a 3-digit code; a tag key outside its allowed charset; or
/// a NUL in a tag value.
pub fn serialize_line(line: &IrcLine) -> Result<String, SerializeError> {
    if let Some(prefix) = &line.prefix {
        if prefix.is_empty()
            || prefix.contains(' ')
            || contains_unrepresentable_control_char(prefix)
        {
            return Err(SerializeError::InvalidPrefix);
        }
    }
    let command_is_valid = !line.command.is_empty()
        && (line.command.chars().all(|c| c.is_ascii_alphabetic())
            || (line.command.len() == 3 && line.command.chars().all(|c| c.is_ascii_digit())));
    if !command_is_valid {
        return Err(SerializeError::InvalidCommand);
    }
    for k in line.tags.keys() {
        if k.is_empty()
            || k.contains([' ', '=', ';', ':'])
            || contains_unrepresentable_control_char(k)
        {
            return Err(SerializeError::InvalidTagKey { key: k.clone() });
        }
    }
    for (k, v) in &line.tags {
        if contains_nul(v) {
            return Err(SerializeError::InvalidTagValue { key: k.clone() });
        }
    }
    for (i, param) in line.params.iter().enumerate() {
        if contains_unrepresentable_control_char(param) {
            return Err(SerializeError::InvalidParam { index: i });
        }
        let is_last = i == line.params.len() - 1;
        let needs_trailing = param.is_empty() || param.contains(' ') || param.starts_with(':');
        if needs_trailing && !is_last {
            return Err(SerializeError::InvalidMiddleParam { index: i });
        }
    }

    // Every field is now known representable, verbatim; build the line.
    let mut out = String::new();
    if !line.tags.is_empty() {
        out.push('@');
        let mut first = true;
        for (k, v) in &line.tags {
            if !first {
                out.push(';');
            }
            first = false;
            out.push_str(k);
            if !v.is_empty() {
                out.push('=');
                out.push_str(&escape_tag_value(v));
            }
        }
        out.push(' ');
    }
    if let Some(prefix) = &line.prefix {
        out.push(':');
        out.push_str(prefix);
        out.push(' ');
    }
    out.push_str(&line.command);
    for (i, param) in line.params.iter().enumerate() {
        out.push(' ');
        let is_last = i == line.params.len() - 1;
        let needs_trailing =
            is_last && (param.is_empty() || param.contains(' ') || param.starts_with(':'));
        if needs_trailing {
            out.push(':');
        }
        out.push_str(param);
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
    fn a_control_char_in_the_trailing_param_is_refused_not_silently_stripped() {
        // Regression (fix round 3): an earlier version of this function
        // stripped CR/LF from every param, including the trailing one,
        // so a trailing param like "hi\r\nQUIT :bye" quietly lost its
        // CR/LF and shipped intact otherwise. There is no representation
        // for CR/LF/NUL in a param at all -- not even the last one --
        // so this is refused instead.
        for text in ["hi\rQUIT :bye", "hi\nQUIT :bye", "hi\0QUIT :bye"] {
            let line = IrcLine {
                command: "PRIVMSG".to_string(),
                params: vec!["#c".to_string(), text.to_string()],
                ..Default::default()
            };
            assert_eq!(
                serialize_line(&line),
                Err(SerializeError::InvalidParam { index: 1 }),
                "text: {text:?}"
            );
        }
    }

    #[test]
    fn the_same_trailing_param_text_without_a_control_char_round_trips() {
        // Positive control for the test above.
        let line = IrcLine {
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), "hiQUIT :bye".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&line).unwrap();
        assert_eq!(serialized, "PRIVMSG #c :hiQUIT :bye\r\n");
        let parsed = parse_line(&serialized).unwrap();
        assert_eq!(parsed.params, vec!["#c", "hiQUIT :bye"]);
    }

    #[test]
    fn a_cr_lf_in_the_command_or_prefix_is_refused_not_silently_stripped() {
        // Regression (fix round 3): an earlier version stripped CR/LF
        // here too, e.g. turning prefix "evil\r\nQUIT" into "evilQUIT"
        // and accepting it. Refused instead, like every other field.
        let bad_prefix = IrcLine {
            prefix: Some("evil\r\nQUIT".to_string()),
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&bad_prefix),
            Err(SerializeError::InvalidPrefix)
        );

        let bad_command = IrcLine {
            command: "PRIV\nMSG".to_string(),
            params: vec!["#c".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&bad_command),
            Err(SerializeError::InvalidCommand)
        );
    }

    #[test]
    fn a_middle_param_that_is_only_cr_lf_is_refused_not_vanished() {
        // Regression (fix round 3, reviewer finding): the middle-param
        // check used to run on the raw param, but the wire got the
        // strip_crlf'd param -- so `["\r\n", "bar"]` passed validation
        // (raw "\r\n" has no space and doesn't start with ':') and then
        // serialised as "FOO  bar", silently dropping a param.
        let line = IrcLine {
            command: "FOO".to_string(),
            params: vec!["\r\n".to_string(), "bar".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidParam { index: 0 })
        );
    }

    #[test]
    fn a_middle_param_starting_with_cr_then_a_colon_is_refused_not_reparsed_as_trailing() {
        // Regression (fix round 3, reviewer finding): raw `"\r:oops"`
        // doesn't start with ':', so it passed the old middle-param
        // check, then stripped down to ":oops" -- which serialised as
        // "FOO :oops bar" and reparses as a single trailing param,
        // silently merging two params into one.
        let line = IrcLine {
            command: "FOO".to_string(),
            params: vec!["\r:oops".to_string(), "bar".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidParam { index: 0 })
        );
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
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidPrefix));
    }

    #[test]
    fn a_nul_in_the_command_is_refused() {
        let line = IrcLine {
            command: "PI\0NG".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(serialize_line(&line), Err(SerializeError::InvalidCommand));
    }

    #[test]
    fn a_nul_in_a_param_is_refused() {
        let line = IrcLine {
            command: "PRIVMSG".to_string(),
            params: vec!["#c".to_string(), "hi\0there".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidParam { index: 1 })
        );
    }

    #[test]
    fn a_nul_in_a_tag_key_is_refused() {
        let line = IrcLine {
            tags: BTreeMap::from([("bad\0key".to_string(), "v".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidTagKey {
                key: "bad\0key".to_string()
            })
        );
    }

    #[test]
    fn a_nul_in_a_tag_value_is_refused() {
        let line = IrcLine {
            tags: BTreeMap::from([("note".to_string(), "bad\0value".to_string())]),
            command: "PING".to_string(),
            params: vec!["x".to_string()],
            ..Default::default()
        };
        assert_eq!(
            serialize_line(&line),
            Err(SerializeError::InvalidTagValue {
                key: "note".to_string()
            })
        );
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

    // --- fix round 4: parser must split/trim on ' ' only --------------

    #[test]
    fn a_middle_param_that_is_a_tab_round_trips() {
        // Regression: `parse_line` used `.trim_start()` after every
        // split, which strips *all* Unicode whitespace, not just the
        // space character that's the actual IRC delimiter. A middle
        // param of exactly "\t" doesn't need trailing-encoding (no
        // space, doesn't start with ':'), so it serialised fine as
        // `FOO \t bar` -- but re-parsing then ate the tab (and the
        // space after it) as if they were both delimiter whitespace,
        // silently dropping the "\t" param and yielding `["bar"]`.
        let line = IrcLine {
            command: "FOO".to_string(),
            params: vec!["\t".to_string(), "bar".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&line).unwrap();
        assert_eq!(serialized, "FOO \t bar\r\n");
        let parsed = parse_line(&serialized).unwrap();
        assert_eq!(parsed.params, vec!["\t", "bar"]);
    }

    #[test]
    fn a_trailing_param_that_is_a_vertical_tab_round_trips() {
        // Same class of bug as above, in the last position and with a
        // different non-space whitespace byte (0x0B).
        let line = IrcLine {
            command: "FOO".to_string(),
            params: vec!["bar".to_string(), "\x0b".to_string()],
            ..Default::default()
        };
        let serialized = serialize_line(&line).unwrap();
        assert_eq!(serialized, "FOO bar \x0b\r\n");
        let parsed = parse_line(&serialized).unwrap();
        assert_eq!(parsed.params, vec!["bar", "\x0b"]);
    }

    /// Every value built from 0, 1, or 2 concatenated pieces of a small
    /// alphabet of characters known to be tricky for a line-oriented
    /// wire protocol: the delimiter (space), the trailing-param marker
    /// (`:`), tag-escaping metacharacters (`\`, `;`, `=`), whitespace
    /// that is *not* the delimiter (tab, vertical tab), the three bytes
    /// with no representation outside tag values (NUL, CR, LF), a plain
    /// ASCII letter, and a non-ASCII letter. 1 + 13 + 13*13 = 183 values
    /// (with some duplicates, which cost nothing but a few redundant
    /// checks).
    fn tricky_values() -> Vec<String> {
        const ALPHABET: [&str; 13] = [
            "", " ", ":", "\t", "\x0b", "a", "é", ";", "=", "\\", "\r", "\n", "\0",
        ];
        let mut values = vec![String::new()];
        for a in ALPHABET {
            values.push(a.to_string());
        }
        for a in ALPHABET {
            for b in ALPHABET {
                values.push(format!("{a}{b}"));
            }
        }
        values
    }

    /// The one invariant `serialize_line`/`parse_line` must never break:
    /// either serialisation refuses the line outright, or the line it
    /// produces reparses back to bit-for-bit the same `IrcLine`. Panics
    /// (rather than returning a bool) so a failure names the exact
    /// input and the mismatching wire text.
    fn assert_round_trips_or_refuses(line: &IrcLine) {
        if let Ok(serialized) = serialize_line(line) {
            let parsed = parse_line(&serialized).unwrap_or_else(|| {
                panic!("serialised to an unparsable line: {serialized:?} from {line:?}")
            });
            assert_eq!(
                &parsed, line,
                "round-trip mismatch; serialised: {serialized:?}"
            );
        }
    }

    #[test]
    fn every_tricky_value_round_trips_or_is_refused_in_every_field() {
        // Mechanical version of the hand-written regressions above (and
        // in fix rounds 1-3): rather than trusting that every reshaping
        // bug has been found by hand, enumerate a broad set of tricky
        // values into every param position of every param-list length
        // 1-3, plus the prefix, a tag key, and a tag value, one field at
        // a time (other fields held to an inert baseline), and check
        // the round-trip invariant on every one of them.
        let values = tricky_values();

        // Every param list of length 1-3, varying one position at a
        // time over every tricky value.
        for len in 1..=3usize {
            for pos in 0..len {
                for v in &values {
                    let mut params = vec!["x".to_string(); len];
                    params[pos] = v.clone();
                    assert_round_trips_or_refuses(&IrcLine {
                        command: "FOO".to_string(),
                        params,
                        ..Default::default()
                    });
                }
            }
        }

        // The prefix, on its own.
        for v in &values {
            assert_round_trips_or_refuses(&IrcLine {
                prefix: Some(v.clone()),
                command: "FOO".to_string(),
                params: vec!["x".to_string()],
                ..Default::default()
            });
        }

        // A tag key, on its own (value held to a safe baseline).
        for v in &values {
            assert_round_trips_or_refuses(&IrcLine {
                tags: BTreeMap::from([(v.clone(), "v".to_string())]),
                command: "FOO".to_string(),
                params: vec!["x".to_string()],
                ..Default::default()
            });
        }

        // A tag value, on its own (key held to a safe baseline).
        for v in &values {
            assert_round_trips_or_refuses(&IrcLine {
                tags: BTreeMap::from([("k".to_string(), v.clone())]),
                command: "FOO".to_string(),
                params: vec!["x".to_string()],
                ..Default::default()
            });
        }

        // The command, on its own (other fields held to a safe
        // baseline): letters, 3-digit numeric, 4-digit numeric (not a
        // legal command shape), empty, and every tricky-alphabet value.
        // Task 2 follow-up: this loop used to be missing entirely, so
        // every case above ran with `command` hardcoded to `"FOO"` --
        // the test's name claimed "every field" without covering one.
        let command_values: Vec<String> = ["FOO", "abc", "a", "001", "999", "1234", ""]
            .into_iter()
            .map(str::to_string)
            .chain(tricky_values())
            .collect();
        for v in &command_values {
            assert_round_trips_or_refuses(&IrcLine {
                command: v.clone(),
                params: vec!["x".to_string()],
                ..Default::default()
            });
        }
    }
}

// ============================================================================
// Task 2: CAP/SASL/registration state machine (I2), mention detection (I7),
// line splitting (I8).
// ============================================================================

/// The 4 characters of an IRC SASL PLAIN payload's base64 alphabet, used
/// nowhere else in this crate -- a full `base64` crate dependency buys
/// nothing over ~15 lines for encode-only, standard-alphabet, no-line-wrap
/// output. ponytail: encode-only; add a real crate if a decode need ever
/// appears here (it hasn't -- AUTHENTICATE's server-to-client leg here is
/// always the literal `+` continuation prompt, never a base64 challenge to
/// decode).
fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18 & 0x3f) as usize] as char);
        out.push(ALPHABET[(n >> 12 & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6 & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Builds an outgoing [`IrcLine`] with no tags/prefix -- every line this
/// state machine sends is one of these.
fn line(command: &str, params: &[&str]) -> IrcLine {
    IrcLine {
        tags: Default::default(),
        prefix: None,
        command: command.to_string(),
        params: params.iter().map(|s| s.to_string()).collect(),
    }
}

/// Registration's state (I2). Drives IRCv3 CAP negotiation, mandatory SASL
/// PLAIN, and channel joining as a pure state machine: every line it needs
/// to send is computed from the current state plus the one line the caller
/// just read off the wire, so Task 5's I/O loop only has to feed lines in
/// and write the returned lines out.
///
/// `AwaitingCapLs` exists because a real server's `CAP LS 302` reply can
/// span multiple `CAP * LS * :...` continuation lines before the final
/// `CAP * LS :...` (no `*` continuation marker) that tells this state
/// machine whether `sasl` was even offered -- an earlier draft of this
/// state machine matched only `CAP * ACK`, which a real server never sends
/// unprompted, and deadlocked permanently against it.
///
/// `Failed` exists because "fail closed" (never register unauthenticated)
/// has to be a state Task 5 can observe and act on (close the connection),
/// not merely an early return -- `on_line`'s signature always has to stay
/// callable, since the caller keeps reading lines off the wire regardless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegState {
    Start,
    AwaitingCapLs,
    AwaitingCapAck,
    AwaitingSasl,
    AwaitingWelcome,
    Joining(usize),
    Ready,
    /// Terminal, fail-closed: `sasl` wasn't offered in `CAP LS`, the `CAP
    /// REQ` was NAK'd, SASL authentication itself failed (a
    /// 902/904/905/906/907 numeric), or the server rejected the nickname
    /// before registration completed (432 erroneous / 433 in-use). The
    /// `String` is a short, static description of which -- never the
    /// password, never anything derived from it. This is a reference
    /// adapter: on a 432/433 it fails closed rather than retrying with a
    /// different nick -- Task 5's connection loop is expected to
    /// reconnect (after its own backoff), not this state machine.
    Failed(String),
}

/// Drives the real IRCv3 registration handshake against a server (I2):
///
/// 1. `CAP LS 302`, `NICK`, `USER` -- sent together, immediately.
/// 2. `CAP * LS :<caps>`, possibly spanning `CAP * LS * :<caps>`
///    continuation lines, accumulated until the final (non-`*`) one.
/// 3. `CAP REQ :sasl [account-tag] [message-tags]` -- `sasl` is mandatory
///    and always requested; the optional two are requested only if the
///    server actually offered them. If `sasl` was never offered, this
///    state machine fails closed here without ever sending `CAP REQ`.
/// 4. `CAP * ACK`/`CAP * NAK` -- a NAK, or an ACK that doesn't include
///    `sasl`, fails closed.
/// 5. `AUTHENTICATE PLAIN`, then on the server's `AUTHENTICATE +`,
///    `AUTHENTICATE <base64(authzid \0 authcid \0 password)>` split into
///    400-byte chunks (one `AUTHENTICATE` line per chunk), with a final
///    `AUTHENTICATE +` if the payload's length is an exact multiple of
///    400 (IRCv3 SASL's own "the last chunk is short, or if not, an empty
///    one follows" disambiguation rule).
/// 6. `900`/`903` succeeds -> `CAP END`. `902`/`904`/`905`/`906`/`907`
///    fails closed.
/// 7. `001` (`RPL_WELCOME`) after `CAP END` -> `JOIN` each configured
///    channel in order, one at a time, advancing on each `JOIN` echo.
///
/// A 432 (erroneous nickname) or 433 (nickname in use) received at any
/// point before `001` fails closed into [`RegState::Failed`], regardless
/// of which state the handshake is currently in -- a real server can send
/// either as soon as it processes our initial `NICK`, which happens
/// before CAP negotiation finishes.
///
/// `Registration` never answers `PING` -- keeping the connection alive
/// (`PING`/`PONG`, in every state including mid-registration) is Task 5's
/// connection loop's job, not this pure state machine's; `on_line` simply
/// ignores any line it doesn't recognise for its current state, which
/// includes a `PING` the connection loop hasn't already intercepted.
pub struct Registration {
    nick: String,
    account: String,
    password: String,
    channels: Vec<String>,
    state: RegState,
    /// Cap names (the part before any `=value`, lower-cased) accumulated
    /// across possibly-multiple `CAP * LS [*] :...` lines.
    offered_caps: Vec<String>,
    /// Set once the base64 SASL PLAIN payload has been sent, so the next
    /// `AUTHENTICATE +` is never mistaken for a second continuation
    /// prompt (PLAIN is a single round trip).
    sasl_payload_sent: bool,
}

impl std::fmt::Debug for Registration {
    /// Hand-written, not derived: `password` must never appear in Debug
    /// output (a `#[derive(Debug)]` would print it verbatim).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration")
            .field("nick", &self.nick)
            .field("account", &self.account)
            .field("password", &"<redacted>")
            .field("channels", &self.channels)
            .field("state", &self.state)
            .field("offered_caps", &self.offered_caps)
            .field("sasl_payload_sent", &self.sasl_payload_sent)
            .finish()
    }
}

impl Registration {
    pub fn new(nick: String, account: String, password: String, channels: Vec<String>) -> Self {
        Registration {
            nick,
            account,
            password,
            channels,
            state: RegState::Start,
            offered_caps: Vec::new(),
            sasl_payload_sent: false,
        }
    }

    pub fn state(&self) -> &RegState {
        &self.state
    }

    /// Lines to send in response to what was just received (`None` only
    /// at the very start, before any server line has arrived).
    ///
    /// Deliberately never answers `PING`: that's Task 5's connection
    /// loop's responsibility, answered in every state (including
    /// mid-registration), not this state machine's.
    pub fn on_line(&mut self, incoming: Option<&IrcLine>) -> Vec<IrcLine> {
        // A 432/433 can arrive as soon as the server processes our initial
        // NICK, before CAP negotiation finishes -- checked globally,
        // ahead of the per-state match below, so it fails closed no
        // matter which state we're currently in.
        if let Some(l) = incoming {
            if !matches!(self.state, RegState::Ready | RegState::Failed(_)) {
                let reason = match l.command.as_str() {
                    "432" => Some("erroneous nickname (432)"),
                    "433" => Some("nickname in use (433)"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    self.state = RegState::Failed(reason.to_string());
                    return vec![];
                }
            }
        }
        match (self.state.clone(), incoming) {
            (RegState::Start, None) => {
                self.state = RegState::AwaitingCapLs;
                vec![
                    line("CAP", &["LS", "302"]),
                    line("NICK", &[&self.nick]),
                    line("USER", &[&self.nick, "0", "*", &self.nick]),
                ]
            }
            (RegState::AwaitingCapLs, Some(l))
                if l.command == "CAP" && l.params.get(1).map(String::as_str) == Some("LS") =>
            {
                self.handle_cap_ls(l)
            }
            (RegState::AwaitingCapAck, Some(l))
                if l.command == "CAP" && l.params.get(1).map(String::as_str) == Some("ACK") =>
            {
                self.handle_cap_ack(l)
            }
            (RegState::AwaitingCapAck, Some(l))
                if l.command == "CAP" && l.params.get(1).map(String::as_str) == Some("NAK") =>
            {
                self.state = RegState::Failed("CAP REQ was NAK'd".to_string());
                vec![]
            }
            (RegState::AwaitingSasl, Some(l))
                if !self.sasl_payload_sent
                    && l.command == "AUTHENTICATE"
                    && l.params.first().map(String::as_str) == Some("+") =>
            {
                self.send_sasl_payload()
            }
            (RegState::AwaitingSasl, Some(l)) if matches!(l.command.as_str(), "900" | "903") => {
                self.state = RegState::AwaitingWelcome;
                vec![line("CAP", &["END"])]
            }
            (RegState::AwaitingSasl, Some(l))
                if matches!(l.command.as_str(), "902" | "904" | "905" | "906" | "907") =>
            {
                self.state =
                    RegState::Failed(format!("SASL authentication failed ({})", l.command));
                vec![]
            }
            (RegState::AwaitingWelcome, Some(l)) if l.command == "001" => self.start_joins(),
            (RegState::Joining(n), Some(l)) if l.command == "JOIN" => self.advance_join(n),
            _ => vec![],
        }
    }

    /// Accumulates one `CAP * LS [*] :<caps>` line's tokens. On the final
    /// (non-continuation) line, decides whether to send `CAP REQ` or fail
    /// closed because `sasl` was never offered.
    fn handle_cap_ls(&mut self, l: &IrcLine) -> Vec<IrcLine> {
        let is_continuation =
            l.params.len() == 4 && l.params.get(2).map(String::as_str) == Some("*");
        let tokens = if is_continuation {
            l.params.get(3)
        } else {
            l.params.get(2)
        };
        if let Some(tokens) = tokens {
            for tok in tokens.split_whitespace() {
                let name = tok.split('=').next().unwrap_or(tok).to_ascii_lowercase();
                if !self.offered_caps.contains(&name) {
                    self.offered_caps.push(name);
                }
            }
        }
        if is_continuation {
            return vec![]; // more CAP LS lines still to come
        }

        if !self.offered_caps.iter().any(|c| c == "sasl") {
            self.state = RegState::Failed("server did not offer the sasl capability".to_string());
            return vec![];
        }
        let mut requested = vec!["sasl"];
        if self.offered_caps.iter().any(|c| c == "account-tag") {
            requested.push("account-tag");
        }
        if self.offered_caps.iter().any(|c| c == "message-tags") {
            requested.push("message-tags");
        }
        self.state = RegState::AwaitingCapAck;
        vec![line("CAP", &["REQ", &requested.join(" ")])]
    }

    /// A `CAP * ACK :<caps>` reply to our `CAP REQ`. Fails closed if the
    /// acked list doesn't include `sasl` -- it should always match what we
    /// asked for, but a non-conforming server is not something to trust.
    fn handle_cap_ack(&mut self, l: &IrcLine) -> Vec<IrcLine> {
        let acked = l.params.last().map(String::as_str).unwrap_or("");
        let has_sasl = acked
            .split_whitespace()
            .any(|c| c.eq_ignore_ascii_case("sasl"));
        if !has_sasl {
            self.state = RegState::Failed("CAP ACK did not include sasl".to_string());
            return vec![];
        }
        self.state = RegState::AwaitingSasl;
        vec![line("AUTHENTICATE", &["PLAIN"])]
    }

    /// The server's `AUTHENTICATE +` continuation prompt: send
    /// `base64(authzid \0 authcid \0 password)` (empty authzid) as one
    /// `AUTHENTICATE` line per 400-byte chunk, plus a trailing empty
    /// `AUTHENTICATE +` if the payload's length is an exact multiple of
    /// 400 (otherwise a short final chunk itself marks the end).
    fn send_sasl_payload(&mut self) -> Vec<IrcLine> {
        let payload = format!("\0{}\0{}", self.account, self.password);
        let b64 = base64_encode(payload.as_bytes());
        self.sasl_payload_sent = true;
        let mut out: Vec<IrcLine> = b64
            .as_bytes()
            .chunks(400)
            .map(|chunk| {
                // The base64 alphabet is pure ASCII, so a byte chunk is
                // always valid UTF-8.
                line("AUTHENTICATE", &[std::str::from_utf8(chunk).unwrap()])
            })
            .collect();
        if b64.len().is_multiple_of(400) {
            out.push(line("AUTHENTICATE", &["+"]));
        }
        out
    }

    fn start_joins(&mut self) -> Vec<IrcLine> {
        if self.channels.is_empty() {
            self.state = RegState::Ready;
            return vec![];
        }
        self.state = RegState::Joining(0);
        vec![line("JOIN", &[&self.channels[0]])]
    }

    fn advance_join(&mut self, n: usize) -> Vec<IrcLine> {
        let next = n + 1;
        if next >= self.channels.len() {
            self.state = RegState::Ready;
            vec![]
        } else {
            self.state = RegState::Joining(next);
            vec![line("JOIN", &[&self.channels[next]])]
        }
    }
}

/// True if `c` can appear in an IRC nickname (RFC 2812's nick grammar:
/// letters, digits, `-`, and the "special" range %x5B-60 / %x7B-7D --
/// `[`, `]`, `\`, `^`, `_`, `` ` ``, `{`, `|`, `}`), used to check that a
/// candidate nick match in `@<nick>` isn't actually a longer nick's
/// prefix (e.g. nick `kubeclaw` must not match inside `kubeclawed` or
/// `bot` inside `bot_helper` -- `_` is part of the nick charset, not a
/// boundary).
fn is_nick_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-[]\\^_{}|`".contains(c)
}

/// IRC casemapping used to compare nicks: `rfc1459` (ASCII case-fold, plus
/// the traditional `{}|^` <-> `[]\~` fold rfc1459 defines for IRC's
/// Scandinavian-originated charset). This is Ergo's default network
/// casemapping, so it's the correct choice for a reference adapter dialing
/// a real Ergo server; ascii-only casemapping would treat e.g. `kube{claw`
/// and `kube[claw` as different nicks when Ergo treats them as the same
/// one.
fn rfc1459_fold(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'A'..='Z' => (c as u8 + 32) as char,
            '[' => '{',
            ']' => '}',
            '\\' => '|',
            '^' => '~',
            other => other,
        })
        .collect()
}

/// Byte offset of the boundary after the first `n` chars of `s`, or `None`
/// if `s` has fewer than `n` chars. Used instead of a raw byte-length
/// slice so a multi-byte character in `text` is never sliced through.
fn nth_char_boundary(s: &str, n: usize) -> Option<usize> {
    if s.chars().count() < n {
        return None;
    }
    Some(s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len()))
}

/// I7: a channel message is answered only when it opens with
/// `<nick>:`/`<nick>,` or `@<nick>` (case-insensitively on the nick, under
/// `rfc1459` casemapping -- see [`rfc1459_fold`]), where in the `@<nick>`
/// case the nick is also required to end at a non-nick character (or the
/// end of the text) so a nick that is a prefix of a longer word (e.g.
/// `kubeclaw` inside `kubeclawed`) is never mistaken for a match. Returns
/// the remaining text, with exactly the delimiter and any following
/// spaces trimmed off; DMs (this function is never called for those) are
/// always addressed regardless.
pub fn addressed_text<'a>(text: &'a str, nick: &str) -> Option<&'a str> {
    let nick_chars = nick.chars().count();
    let folded_nick = rfc1459_fold(nick);

    if let Some(boundary) = nth_char_boundary(text, nick_chars) {
        let candidate = &text[..boundary];
        if rfc1459_fold(candidate) == folded_nick {
            let after = &text[boundary..];
            if let Some(rest) = after.strip_prefix(':').or_else(|| after.strip_prefix(',')) {
                return Some(rest.trim_start_matches(' '));
            }
        }
    }

    if let Some(rest0) = text.strip_prefix('@') {
        if let Some(boundary) = nth_char_boundary(rest0, nick_chars) {
            let candidate = &rest0[..boundary];
            if rfc1459_fold(candidate) == folded_nick {
                let after = &rest0[boundary..];
                let boundary_ok = after.chars().next().is_none_or(|c| !is_nick_char(c));
                if boundary_ok {
                    // Same as the `nick:`/`nick,` form: one optional
                    // punctuation char (`@kubeclaw, hi` / `@kubeclaw: hi`)
                    // plus any spaces after it are stripped along with the
                    // address prefix itself.
                    let after = after
                        .strip_prefix(':')
                        .or_else(|| after.strip_prefix(','))
                        .unwrap_or(after);
                    return Some(after.trim_start_matches(' '));
                }
            }
        }
    }

    None
}

/// Splits `text` on any of `\r\n`, `\n`, or `\r` (in that priority order,
/// so a `\r\n` pair is one separator, not two). Always yields at least one
/// piece (possibly empty), even for an empty `text`.
fn split_on_newlines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            '\n' => lines.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    lines.push(current);
    lines
}

/// Reference overhead reserved for the sender prefix Ergo (and any
/// compliant IRCv3 server) prepends when relaying our own `PRIVMSG` back
/// to the channel: `:<nick>!<user>@<host> `. We don't know our own
/// eventual hostmask when composing an outgoing line (a vhost/cloak can
/// differ from what we connected with), so this reserves conservative
/// upper bounds rather than measuring a real one: a 32-byte nick (Ergo's
/// default `NICKLEN`), an 18-byte ident, a 64-byte host (a generous
/// cloak/vhost length), plus the `:`, `!`, `@` separators and the
/// trailing space: 1 + 32 + 1 + 18 + 1 + 64 + 1 = 118.
const CONSERVATIVE_PREFIX_LEN: usize = 118;

/// I8: splits `text` first on line breaks (`\r\n`, `\n`, `\r`), then packs
/// each resulting line into `PRIVMSG <target> :<chunk>`-sized pieces that
/// fit IRC's 512-byte line limit once the conservative sender-prefix
/// allowance ([`CONSERVATIVE_PREFIX_LEN`]), `PRIVMSG <target> :`, and the
/// trailing `\r\n` are all accounted for. Never splits inside a
/// multi-byte UTF-8 character. No pacing (spec delta: production polish,
/// not a core interface).
///
/// A NUL byte is stripped from `text` first: it's invalid in any IRC
/// field ([`serialize_line`] refuses it), real chat text never legitimately
/// contains one, and dropping it is what guarantees every line this
/// function returns serialises successfully as a `PRIVMSG` param.
///
/// Empty lines (an empty `text`, or ones produced by consecutive, leading,
/// or trailing separators) are dropped rather than represented: Ergo
/// answers an empty `PRIVMSG` trailing with 412 (`ERR_NOTEXTTOSEND`), so
/// emitting one would only fail downstream. A caller that wants a visible
/// blank line should send a single space instead.
pub fn split_for_irc(text: &str, target: &str) -> Vec<String> {
    let text = text.replace('\0', "");
    let overhead =
        CONSERVATIVE_PREFIX_LEN + "PRIVMSG ".len() + target.len() + " :".len() + "\r\n".len();
    let budget = 512usize.saturating_sub(overhead).max(1);

    let mut out = Vec::new();
    for line_text in split_on_newlines(&text) {
        if line_text.is_empty() {
            continue;
        }
        let mut current = String::new();
        for ch in line_text.chars() {
            if current.len() + ch.len_utf8() > budget && !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            current.push(ch);
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    out
}

#[cfg(test)]
mod regstate_tests {
    use super::*;

    fn b64(s: &str) -> String {
        base64_encode(s.as_bytes())
    }

    fn cap_ls(caps: &str) -> IrcLine {
        parse_line(&format!("CAP * LS :{caps}")).unwrap()
    }

    fn cap_ls_continuation(caps: &str) -> IrcLine {
        parse_line(&format!("CAP * LS * :{caps}")).unwrap()
    }

    /// Drives a fresh `Registration` through `CAP LS` -> `CAP REQ` -> `CAP
    /// ACK` -> `AUTHENTICATE PLAIN`, returning the lines sent for each step
    /// so tests can assert on whichever step they care about. Every line
    /// fed in here is exactly what a real server sends unprompted, in
    /// order -- never a fabricated line the real handshake wouldn't
    /// produce at that point.
    struct Handshake {
        reg: Registration,
    }

    impl Handshake {
        fn new(channels: Vec<&str>) -> Self {
            let mut reg = Registration::new(
                "kubeclaw".into(),
                "kubeclaw".into(),
                "hunter2".into(),
                channels.into_iter().map(String::from).collect(),
            );
            reg.on_line(None);
            Handshake { reg }
        }

        /// Advances through `CAP LS` (offering the given caps on a single
        /// line) and `CAP ACK` for whatever was requested, leaving the
        /// state machine at `AwaitingSasl` having just sent
        /// `AUTHENTICATE PLAIN`.
        fn up_to_authenticate_plain(channels: Vec<&str>, offered: &str) -> Self {
            let mut hs = Self::new(channels);
            let req = hs.reg.on_line(Some(&cap_ls(offered)));
            let requested = req[0].params.last().unwrap().clone();
            hs.reg.on_line(Some(
                &parse_line(&format!("CAP * ACK :{requested}")).unwrap(),
            ));
            hs
        }
    }

    #[test]
    fn the_first_call_with_no_incoming_line_sends_cap_ls_nick_and_user() {
        let mut reg = Registration::new(
            "kubeclaw".into(),
            "kubeclaw".into(),
            "hunter2".into(),
            vec!["#kubeclaw".into()],
        );
        let out = reg.on_line(None);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].command, "CAP");
        assert_eq!(out[0].params, vec!["LS".to_string(), "302".to_string()]);
        assert_eq!(out[1].command, "NICK");
        assert_eq!(out[1].params, vec!["kubeclaw".to_string()]);
        assert_eq!(out[2].command, "USER");
        assert_eq!(*reg.state(), RegState::AwaitingCapLs);
    }

    #[test]
    fn cap_ls_offering_sasl_sends_cap_req_with_every_offered_cap() {
        let mut hs = Handshake::new(vec!["#kubeclaw"]);
        let out = hs
            .reg
            .on_line(Some(&cap_ls("sasl account-tag message-tags")));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command, "CAP");
        assert_eq!(out[0].params[0], "REQ");
        assert_eq!(out[0].params[1], "sasl account-tag message-tags");
        assert_eq!(*hs.reg.state(), RegState::AwaitingCapAck);
    }

    #[test]
    fn cap_req_only_asks_for_caps_the_server_actually_offered() {
        // sasl is mandatory and always requested; account-tag and
        // message-tags are requested only when offered -- here only
        // account-tag is.
        let mut hs = Handshake::new(vec!["#kubeclaw"]);
        let out = hs.reg.on_line(Some(&cap_ls("sasl account-tag")));
        assert_eq!(out[0].params[1], "sasl account-tag");
    }

    #[test]
    fn a_multiline_cap_ls_is_accumulated_before_cap_req_is_sent() {
        let mut hs = Handshake::new(vec!["#kubeclaw"]);
        // First continuation line: no CAP REQ yet, still collecting.
        let out1 = hs.reg.on_line(Some(&cap_ls_continuation("sasl")));
        assert!(out1.is_empty());
        assert_eq!(*hs.reg.state(), RegState::AwaitingCapLs);
        // Final line (no trailing `*`): now CAP REQ is sent, covering
        // caps offered across both lines.
        let out2 = hs.reg.on_line(Some(&cap_ls("account-tag message-tags")));
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].params[1], "sasl account-tag message-tags");
        assert_eq!(*hs.reg.state(), RegState::AwaitingCapAck);
    }

    #[test]
    fn cap_ack_for_sasl_starts_authenticate_plain() {
        let mut hs = Handshake::new(vec!["#kubeclaw"]);
        let req = hs
            .reg
            .on_line(Some(&cap_ls("sasl account-tag message-tags")));
        let requested = req[0].params.last().unwrap().clone();
        let out = hs.reg.on_line(Some(
            &parse_line(&format!("CAP * ACK :{requested}")).unwrap(),
        ));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command, "AUTHENTICATE");
        assert_eq!(out[0].params, vec!["PLAIN".to_string()]);
        assert_eq!(*hs.reg.state(), RegState::AwaitingSasl);
    }

    #[test]
    fn no_sasl_in_cap_ls_fails_closed_without_ever_sending_cap_req() {
        let mut hs = Handshake::new(vec!["#kubeclaw"]);
        let out = hs.reg.on_line(Some(&cap_ls("account-tag message-tags")));
        assert!(out.is_empty(), "must never send CAP REQ without sasl");
        assert_eq!(
            *hs.reg.state(),
            RegState::Failed("server did not offer the sasl capability".to_string())
        );
    }

    #[test]
    fn cap_nak_fails_closed() {
        let mut hs = Handshake::new(vec!["#kubeclaw"]);
        hs.reg
            .on_line(Some(&cap_ls("sasl account-tag message-tags")));
        let out = hs.reg.on_line(Some(
            &parse_line("CAP * NAK :sasl account-tag message-tags").unwrap(),
        ));
        assert!(out.is_empty());
        assert!(matches!(hs.reg.state(), RegState::Failed(_)));
    }

    #[test]
    fn authenticate_plus_sends_the_base64_plain_payload() {
        let mut hs = Handshake::up_to_authenticate_plain(vec!["#kubeclaw"], "sasl");
        let plus = parse_line("AUTHENTICATE +").unwrap();
        let out = hs.reg.on_line(Some(&plus));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command, "AUTHENTICATE");
        let payload = "\0kubeclaw\0hunter2";
        assert_eq!(out[0].params, vec![b64(payload)]);
        assert_eq!(*hs.reg.state(), RegState::AwaitingSasl);
    }

    #[test]
    fn a_payload_length_an_exact_multiple_of_400_gets_a_trailing_authenticate_plus() {
        // account (100) + password (198) + 2 NULs = 300 raw bytes, which
        // (being a multiple of 3) base64-encodes with no padding to
        // exactly 400 characters -- one full 400-byte chunk, plus the
        // disambiguating empty terminator IRCv3 SASL requires whenever
        // the payload length is an exact multiple of 400.
        let account = "a".repeat(100);
        let password = "b".repeat(198);
        let mut reg = Registration::new(
            "kubeclaw".into(),
            account.clone(),
            password.clone(),
            vec!["#kubeclaw".into()],
        );
        reg.on_line(None);
        let req = reg.on_line(Some(&cap_ls("sasl")));
        let requested = req[0].params.last().unwrap().clone();
        reg.on_line(Some(
            &parse_line(&format!("CAP * ACK :{requested}")).unwrap(),
        ));
        let out = reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));

        let payload = format!("\0{account}\0{password}");
        let full_b64 = b64(&payload);
        assert_eq!(full_b64.len(), 400, "test setup must hit the 400 boundary");

        assert_eq!(
            out.len(),
            2,
            "expected one 400-byte chunk plus a terminator"
        );
        assert_eq!(out[0].command, "AUTHENTICATE");
        assert_eq!(out[0].params, vec![full_b64]);
        assert_eq!(out[1].command, "AUTHENTICATE");
        assert_eq!(out[1].params, vec!["+".to_string()]);
        for l in &out {
            assert!(serialize_line(l).is_ok());
        }
    }

    #[test]
    fn a_short_payload_gets_no_trailing_terminator() {
        // Positive control for the 400-byte-boundary test above: the
        // ordinary "kubeclaw"/"hunter2" payload base64-encodes to well
        // under 400 bytes, so exactly one AUTHENTICATE line is sent.
        let mut hs = Handshake::up_to_authenticate_plain(vec!["#kubeclaw"], "sasl");
        let out = hs.reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn success_903_sends_cap_end_then_001_joins_every_configured_channel_in_order() {
        let mut hs = Handshake::up_to_authenticate_plain(vec!["#a", "#b"], "sasl");
        hs.reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));

        let out = hs.reg.on_line(Some(
            &parse_line(":irc.example 903 kubeclaw :SASL successful").unwrap(),
        ));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command, "CAP");
        assert_eq!(out[0].params, vec!["END".to_string()]);
        assert_eq!(*hs.reg.state(), RegState::AwaitingWelcome);

        let out2 = hs.reg.on_line(Some(
            &parse_line(":irc.example 001 kubeclaw :welcome").unwrap(),
        ));
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].command, "JOIN");
        assert_eq!(out2[0].params, vec!["#a".to_string()]);
        assert_eq!(*hs.reg.state(), RegState::Joining(0));

        let out3 = hs
            .reg
            .on_line(Some(&parse_line(":kubeclaw!k@h JOIN #a").unwrap()));
        assert_eq!(out3[0].params, vec!["#b".to_string()]);
        assert_eq!(*hs.reg.state(), RegState::Joining(1));

        let out4 = hs
            .reg
            .on_line(Some(&parse_line(":kubeclaw!k@h JOIN #b").unwrap()));
        assert!(out4.is_empty());
        assert_eq!(*hs.reg.state(), RegState::Ready);
    }

    #[test]
    fn success_900_also_progresses_to_cap_end() {
        // Positive control alongside 903: 900 (RPL_LOGGEDIN) is the other
        // documented SASL-success numeric.
        let mut hs = Handshake::up_to_authenticate_plain(vec!["#a"], "sasl");
        hs.reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));
        let out = hs.reg.on_line(Some(
            &parse_line(":irc.example 900 kubeclaw account :You are now logged in").unwrap(),
        ));
        assert_eq!(out[0].command, "CAP");
        assert_eq!(*hs.reg.state(), RegState::AwaitingWelcome);
    }

    #[test]
    fn a_904_sasl_failure_is_terminal_no_further_lines_sent() {
        let mut hs = Handshake::up_to_authenticate_plain(vec!["#a"], "sasl");
        hs.reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));
        let out = hs.reg.on_line(Some(
            &parse_line(":irc.example 904 kubeclaw :SASL failed").unwrap(),
        ));
        assert!(out.is_empty());
        assert!(matches!(hs.reg.state(), RegState::Failed(_)));

        // And once failed, further lines (even a stray 001) produce
        // nothing further -- the adapter must never register.
        let out2 = hs.reg.on_line(Some(
            &parse_line(":irc.example 001 kubeclaw :welcome").unwrap(),
        ));
        assert!(out2.is_empty());
        assert!(matches!(hs.reg.state(), RegState::Failed(_)));
    }

    #[test]
    fn every_other_sasl_failure_numeric_also_fails_closed() {
        for code in ["902", "905", "906", "907"] {
            let mut hs = Handshake::up_to_authenticate_plain(vec!["#a"], "sasl");
            hs.reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));
            let out = hs.reg.on_line(Some(
                &parse_line(&format!(":irc.example {code} kubeclaw :nope")).unwrap(),
            ));
            assert!(out.is_empty(), "code: {code}");
            assert!(
                matches!(hs.reg.state(), RegState::Failed(_)),
                "code: {code}"
            );
        }
    }

    #[test]
    fn the_password_never_appears_in_debug_output_of_registration_or_regstate() {
        let mut reg = Registration::new(
            "kubeclaw".into(),
            "kubeclaw".into(),
            "hunter2-the-secret".into(),
            vec!["#a".into()],
        );
        reg.on_line(None);
        reg.on_line(Some(&cap_ls("sasl")));
        // Drive it all the way to a Failed state too, since that state
        // carries a free-form String -- the one place a careless
        // `format!("...{password}...")` could leak it.
        reg.on_line(Some(&parse_line("CAP * NAK :sasl").unwrap()));

        let debug_str = format!("{reg:?}");
        assert!(!debug_str.contains("hunter2-the-secret"), "{debug_str}");

        let state_debug = format!("{:?}", reg.state());
        assert!(!state_debug.contains("hunter2-the-secret"), "{state_debug}");
    }

    #[test]
    fn nine_hundred_then_nine_oh_three_only_emits_cap_end_once() {
        // 900 (RPL_LOGGEDIN) and 903 (RPL_SASLSUCCESS) can both arrive for
        // one successful SASL exchange; CAP END must be sent exactly once,
        // not once per numeric.
        let mut hs = Handshake::up_to_authenticate_plain(vec!["#a"], "sasl");
        hs.reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));

        let out900 = hs.reg.on_line(Some(
            &parse_line(":irc.example 900 kubeclaw account :You are now logged in").unwrap(),
        ));
        assert_eq!(out900.len(), 1);
        assert_eq!(out900[0].command, "CAP");
        assert_eq!(out900[0].params, vec!["END".to_string()]);
        assert_eq!(*hs.reg.state(), RegState::AwaitingWelcome);

        // Now out of AwaitingSasl, so the following 903 no longer matches
        // the success arm and sends nothing further.
        let out903 = hs.reg.on_line(Some(
            &parse_line(":irc.example 903 kubeclaw :SASL successful").unwrap(),
        ));
        assert!(
            out903.is_empty(),
            "a 903 after an already-successful 900 must not re-send CAP END"
        );
        assert_eq!(*hs.reg.state(), RegState::AwaitingWelcome);
    }

    #[test]
    fn after_a_nak_a_later_903_or_001_still_emits_nothing() {
        // Second Failed-is-terminal test on a different failure path than
        // the 904 test above: a CAP NAK, not a SASL numeric.
        let mut hs = Handshake::new(vec!["#a"]);
        hs.reg.on_line(Some(&cap_ls("sasl")));
        let out_nak = hs
            .reg
            .on_line(Some(&parse_line("CAP * NAK :sasl").unwrap()));
        assert!(out_nak.is_empty());
        assert!(matches!(hs.reg.state(), RegState::Failed(_)));

        let out903 = hs.reg.on_line(Some(
            &parse_line(":irc.example 903 kubeclaw :SASL successful").unwrap(),
        ));
        assert!(out903.is_empty());
        let out001 = hs.reg.on_line(Some(
            &parse_line(":irc.example 001 kubeclaw :welcome").unwrap(),
        ));
        assert!(out001.is_empty());
        assert!(matches!(hs.reg.state(), RegState::Failed(_)));
    }

    #[test]
    fn a_433_nickname_in_use_before_001_fails_closed() {
        // Fix round 1: this used to fall through to the catch-all and
        // hang forever -- a real server can send 433 as soon as it
        // processes our initial NICK, before CAP negotiation even
        // finishes. This is a reference adapter: it fails closed rather
        // than retrying with a different nick; Task 5's connection loop
        // reconnects after its own backoff.
        let mut hs = Handshake::new(vec!["#a"]);
        let out = hs.reg.on_line(Some(
            &parse_line(":irc.example 433 * kubeclaw :Nickname is already in use").unwrap(),
        ));
        assert!(out.is_empty());
        assert_eq!(
            *hs.reg.state(),
            RegState::Failed("nickname in use (433)".to_string())
        );
    }

    #[test]
    fn a_432_erroneous_nickname_before_001_fails_closed() {
        let mut hs = Handshake::new(vec!["#a"]);
        let out = hs.reg.on_line(Some(
            &parse_line(":irc.example 432 * kubeclaw :Erroneous nickname").unwrap(),
        ));
        assert!(out.is_empty());
        assert_eq!(
            *hs.reg.state(),
            RegState::Failed("erroneous nickname (432)".to_string())
        );
    }

    #[test]
    fn without_a_433_the_same_kind_of_handshake_registers_normally() {
        // Positive control for the two tests above: the same shape of
        // handshake, with no 432/433 anywhere in it, reaches Ready.
        let mut hs = Handshake::up_to_authenticate_plain(vec!["#a"], "sasl");
        hs.reg.on_line(Some(&parse_line("AUTHENTICATE +").unwrap()));
        hs.reg.on_line(Some(
            &parse_line(":irc.example 903 kubeclaw :SASL successful").unwrap(),
        ));
        let out = hs.reg.on_line(Some(
            &parse_line(":irc.example 001 kubeclaw :welcome").unwrap(),
        ));
        assert_eq!(out[0].command, "JOIN");
        assert_eq!(*hs.reg.state(), RegState::Joining(0));

        let out2 = hs
            .reg
            .on_line(Some(&parse_line(":kubeclaw!k@h JOIN #a").unwrap()));
        assert!(out2.is_empty());
        assert_eq!(*hs.reg.state(), RegState::Ready);
    }
}

#[cfg(test)]
mod addressing_tests {
    use super::*;

    #[test]
    fn colon_prefix_and_comma_prefix_and_at_prefix_are_all_addressed_control_unaddressed_is_none() {
        assert_eq!(
            addressed_text("kubeclaw: hello there", "kubeclaw"),
            Some("hello there")
        );
        assert_eq!(
            addressed_text("kubeclaw, hello there", "kubeclaw"),
            Some("hello there")
        );
        assert_eq!(
            addressed_text("@kubeclaw hello there", "kubeclaw"),
            Some("hello there")
        );
        // Positive control: plain chatter naming no one is not addressed.
        assert_eq!(addressed_text("hello there", "kubeclaw"), None);
    }

    #[test]
    fn addressing_is_case_insensitive_on_the_nick_but_preserves_text_case() {
        assert_eq!(addressed_text("KubeClaw: Hello", "kubeclaw"), Some("Hello"));
    }

    #[test]
    fn a_different_nick_prefix_is_not_addressed() {
        assert_eq!(addressed_text("someoneelse: hi", "kubeclaw"), None);
    }

    #[test]
    fn a_nick_that_is_a_substring_of_a_longer_word_is_not_addressed() {
        // "kubeclawed" starts with "kubeclaw" but is a different word --
        // neither the colon/comma form (already safe: the character right
        // after the nick isn't ':'/',') nor the `@nick` form (which needs
        // an explicit boundary check) may treat this as addressed.
        assert_eq!(addressed_text("kubeclawed: hi", "kubeclaw"), None);
        assert_eq!(addressed_text("@kubeclawed hi", "kubeclaw"), None);
        // Positive control: the real nick, same prefix, is addressed.
        assert_eq!(addressed_text("@kubeclaw hi", "kubeclaw"), Some("hi"));
    }

    #[test]
    fn a_nick_followed_by_underscore_is_not_addressed() {
        // Fix round 2 (blocking): `_` is part of RFC 2812's nick "special"
        // charset (%x5B-60 / %x7B-7D), not a word boundary -- `is_nick_char`
        // used to omit it, so `bot` would wrongly match inside `bot_helper`.
        assert_eq!(addressed_text("@bot_helper hi", "bot"), None);
        assert_eq!(addressed_text("bot_helper: hi", "bot"), None);
        // Positive control: the real nick, same prefix, is addressed.
        assert_eq!(addressed_text("@bot hi", "bot"), Some("hi"));
    }

    #[test]
    fn at_nick_also_strips_one_trailing_punctuation_char_like_the_colon_comma_form() {
        // Fix round 2 (minor): `@kubeclaw, hi` / `@kubeclaw: hi` should
        // strip the punctuation the same way `kubeclaw,`/`kubeclaw:` do,
        // not leave it as part of the returned message body.
        assert_eq!(addressed_text("@kubeclaw, hi", "kubeclaw"), Some("hi"));
        assert_eq!(addressed_text("@kubeclaw: hi", "kubeclaw"), Some("hi"));
        // Positive control: no punctuation still works as before.
        assert_eq!(addressed_text("@kubeclaw hi", "kubeclaw"), Some("hi"));
    }

    #[test]
    fn casemapping_is_rfc1459_not_plain_ascii() {
        // rfc1459 (Ergo's default network casemapping) treats `{}|^` as
        // the lower-case equivalents of `[]\~`. A plain ASCII-only case
        // fold would treat these as two different nicks.
        assert_eq!(
            addressed_text("foo~bar: hi", "foo^bar"),
            Some("hi"),
            "rfc1459 casemapping should fold ^ and ~ together"
        );
    }
}

#[cfg(test)]
mod splitting_tests {
    use super::*;

    #[test]
    fn short_text_is_a_single_line() {
        let lines = split_for_irc("hello", "#kubeclaw");
        assert_eq!(lines, vec!["hello".to_string()]);
    }

    #[test]
    fn text_over_the_byte_limit_splits_into_multiple_lines_none_exceeding_it() {
        let text = "x".repeat(1000);
        let lines = split_for_irc(&text, "#kubeclaw");
        assert!(
            lines.len() > 1,
            "expected more than one line: {}",
            lines.len()
        );
        let overhead = CONSERVATIVE_PREFIX_LEN
            + "PRIVMSG ".len()
            + "#kubeclaw".len()
            + " :".len()
            + "\r\n".len();
        for l in &lines {
            assert!(
                l.len() + overhead <= 512,
                "line + overhead exceeded 512: {}",
                l.len() + overhead
            );
        }
        assert_eq!(
            lines.concat(),
            text,
            "splitting must not drop or reorder any bytes"
        );
    }

    #[test]
    fn splitting_never_breaks_a_multi_byte_utf8_character() {
        // Each "é" is 2 bytes -- a naive byte-index split could land
        // inside one, producing invalid UTF-8.
        let text = "é".repeat(400);
        let lines = split_for_irc(&text, "#kubeclaw");
        for l in &lines {
            assert!(std::str::from_utf8(l.as_bytes()).is_ok());
        }
        assert_eq!(lines.concat(), text);
    }

    #[test]
    fn a_longer_target_leaves_less_room_per_line() {
        let text = "x".repeat(500);
        let short_target_lines = split_for_irc(&text, "#a");
        let long_target_lines = split_for_irc(&text, "#a-much-longer-channel-name-here");
        assert!(
            long_target_lines.len() >= short_target_lines.len(),
            "a longer target must never produce fewer lines"
        );
    }

    #[test]
    fn text_is_split_on_newlines_before_the_byte_budget_is_applied() {
        assert_eq!(
            split_for_irc("line one\nline two", "#c"),
            vec!["line one".to_string(), "line two".to_string()]
        );
    }

    #[test]
    fn crlf_and_lone_cr_are_also_line_separators() {
        assert_eq!(
            split_for_irc("a\r\nb\rc\nd", "#c"),
            vec![
                "a".to_string(),
                "b".to_string(),
                "c".to_string(),
                "d".to_string()
            ]
        );
    }

    #[test]
    fn empty_lines_are_dropped_not_represented_as_blank_entries() {
        assert_eq!(
            split_for_irc("a\n\nb", "#c"),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(split_for_irc("", "#c"), Vec::<String>::new());
        assert_eq!(split_for_irc("\n\n\n", "#c"), Vec::<String>::new());
    }

    #[test]
    fn every_produced_line_serialises_successfully_as_a_privmsg() {
        let texts = [
            "hello".to_string(),
            "x".repeat(1000),
            "é".repeat(400),
            "line one\nline two\r\nline three\rline four".to_string(),
            "has : colons , commas and\ttabs".to_string(),
            format!("with a\0nul{}", "z".repeat(50)),
        ];
        for text in &texts {
            for chunk in split_for_irc(text, "#kubeclaw") {
                let msg = IrcLine {
                    tags: Default::default(),
                    prefix: None,
                    command: "PRIVMSG".to_string(),
                    params: vec!["#kubeclaw".to_string(), chunk.clone()],
                };
                assert!(
                    serialize_line(&msg).is_ok(),
                    "chunk failed to serialise: {chunk:?}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------
// Task 4: reply routing and inbound mapping (I6, I7, I8, I10, amended
// 2026-09-26). This crate is a reference vehicle for KubeClaw's core
// channel interfaces, not a production IRC adapter -- the earlier
// in-channel refusal suppression (an IRC-etiquette nicety) was trimmed
// from the spec, so there is exactly one send path for a reply, used for
// channels and DMs, success and error, alike.
// ---------------------------------------------------------------------

/// True for the two channel-name sigils IRC servers use (`#` general,
/// `&` server-local) -- anything else is a nick (a DM).
fn is_channel_target(target: &str) -> bool {
    target.starts_with('#') || target.starts_with('&')
}

/// The nick portion of an IRC message prefix (`nick!user@host`, or a bare
/// nick/server name) -- the sender of a `PRIVMSG`. `split` always yields
/// at least one item (the whole string, if neither `!` nor `@` appears),
/// so the `unwrap_or` never actually triggers; it's there so this stays
/// total rather than panicking if that ever stops being true.
fn nick_from_prefix(prefix: &str) -> &str {
    prefix.split(['!', '@']).next().unwrap_or(prefix)
}

/// I6: the IRCv3 `account` message tag, when it actually asserts an
/// identity -- present, non-empty, and not the literal `*` IRCv3 uses for
/// "no account". Anything else maps to `""`, which the coordinator
/// resolves to the anonymous principal (same convention as
/// `reference/channel-web`'s unauthenticated `native_identity`) -- an
/// untagged message is *forwarded*, never dropped, just anonymous.
fn native_identity_from_tags(tags: &BTreeMap<String, String>) -> String {
    match tags.get("account") {
        Some(account) if !account.is_empty() && account != "*" => account.clone(),
        _ => String::new(),
    }
}

/// I10: the IRCv3 `msgid` tag when present and non-empty; otherwise a
/// fallback built from the caller's per-connection `fallback_seq` (never
/// persisted -- a fresh connection restarts the sequence, which is fine,
/// since it only has to be unique among messages this same connection
/// forwards without a `msgid` of their own) namespaced by `instance_id` so
/// two channel instances' fallback counters can't collide if they ever
/// share a dedupe store.
fn idempotency_key_for(
    tags: &BTreeMap<String, String>,
    instance_id: &str,
    fallback_seq: u64,
) -> String {
    match tags.get("msgid") {
        Some(id) if !id.is_empty() => id.clone(),
        _ => format!("irc-fallback:{instance_id}:{fallback_seq}"),
    }
}

/// I7/I10: builds the `Inbound` the coordinator receives for one raw
/// `PRIVMSG` line, or `None` when the line is not forwarded at all:
///
/// - not a `PRIVMSG`, or missing either of its two params (target, text);
/// - from the bot's own nick (rfc1459-folded comparison against
///   `bot_nick`);
/// - a channel message that isn't addressed to `bot_nick` (I7 -- a
///   channel only answers when addressed; see [`addressed_text`]);
/// - a private message whose target isn't `bot_nick` (not one of ours to
///   answer -- shouldn't occur over our own connection, but this stays
///   total rather than assuming).
///
/// `conversation_ref` is namespaced so a channel and a DM peer can never
/// collide: `chan:<folded channel name>` or `dm:<folded peer nick>`. The
/// DM case is keyed on the *nick*, never the account, even when an
/// `account` tag is present -- see [`reply_lines`]'s doc comment for why
/// (routing a reply back needs a nick, not an account); the account is
/// still carried, untouched, as `native_identity`.
pub fn inbound_from_privmsg(
    line: &IrcLine,
    bot_nick: &str,
    instance_id: &str,
    fallback_seq: u64,
) -> Option<Inbound> {
    if line.command != "PRIVMSG" {
        return None;
    }
    let [target, text] = &line.params[..] else {
        return None;
    };
    let sender_nick = nick_from_prefix(line.prefix.as_deref()?);
    if rfc1459_fold(sender_nick) == rfc1459_fold(bot_nick) {
        return None; // never forward the bot's own message
    }

    let (conversation_ref, text) = if is_channel_target(target) {
        let addressed = addressed_text(text, bot_nick)?;
        (
            format!("chan:{}", rfc1459_fold(target)),
            addressed.to_string(),
        )
    } else {
        if rfc1459_fold(target) != rfc1459_fold(bot_nick) {
            return None; // a PM to someone else -- not ours to answer
        }
        (format!("dm:{}", rfc1459_fold(sender_nick)), text.clone())
    };

    Some(Inbound {
        conversation_ref,
        native_identity: native_identity_from_tags(&line.tags),
        text,
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: idempotency_key_for(&line.tags, instance_id, fallback_seq),
        ts: 0,
        signed_payload: vec![],
        signed_request: None,
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    })
}

/// Recovers the routable IRC target (a channel name, incl. its sigil, or
/// a nick) from a `conversation_ref` produced by [`inbound_from_privmsg`].
/// Both namespaces strip to exactly the wire target -- a channel ref's
/// tail already includes its `#`/`&` sigil, and a DM ref's tail is the
/// peer's nick -- so one strip covers both.
///
/// `None` for anything that isn't a well-formed ref of this module's own
/// shape, including a stripped tail that doesn't itself look like the
/// target its namespace promises: without this, a `chan:` ref whose tail
/// happens not to start with `#`/`&` (e.g. a hand-built or corrupted
/// `"chan:eve"`) would strip down to `"eve"` and silently route an
/// intended channel reply to a DM with a stranger named `eve` instead --
/// exactly the kind of misdirected-reply bug this whole module exists to
/// prevent. Refused, not guessed at:
/// - a `chan:` tail that doesn't start with `#`/`&`, or has nothing after
///   the sigil;
/// - a `dm:` tail that is empty, or contains any character outside
///   [`is_nick_char`]'s RFC 2812 nick charset;
/// - an empty remainder for either prefix.
fn irc_target_for(conversation_ref: &str) -> Option<&str> {
    if let Some(chan) = conversation_ref.strip_prefix("chan:") {
        let name = chan.strip_prefix(['#', '&'])?;
        return (!name.is_empty()).then_some(chan);
    }
    if let Some(nick) = conversation_ref.strip_prefix("dm:") {
        let valid = !nick.is_empty() && nick.chars().all(is_nick_char);
        return valid.then_some(nick);
    }
    None
}

/// Fixed, detail-free text sent in place of a turn's real reply when its
/// `OutboundEnd` carries an error -- mirrors
/// `reference/channel-matrix`'s `MATRIX_ERROR_TEXT`. IRC channels are at
/// least as public as a DM (every occupant sees a channel `PRIVMSG`), so
/// the same redaction applies in both: what the 2026-09-26 spec amendment
/// trimmed was the *suppression* of a channel turn error, not this
/// detail-free substitution.
const IRC_ERROR_TEXT: &str = "Sorry, something went wrong processing that message.";

/// The wire lines produced by one call to [`reply_lines`], plus a count
/// of any `split_for_irc` chunk that `serialize_line` then refused.
/// `split_for_irc` guarantees every chunk it returns serialises as a
/// `PRIVMSG` (see its own doc comment), so `skipped` should always be `0`
/// in practice -- it exists purely as a never-panic safety net the caller
/// (Task 5) can log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyLines {
    pub lines: Vec<IrcLine>,
    pub skipped: usize,
}

/// I6/I8: the single send path for one reply, in a channel or a DM alike
/// -- there is no suppression and no branch on conversation kind here at
/// all, which is the entire point of "one send path". `error` is `Some`
/// exactly when the turn's `OutboundEnd` carried one; either way the same
/// `conversation_ref -> target` lookup and the same [`split_for_irc`] +
/// [`serialize_line`] pipeline builds the wire lines, only the source
/// text differs ([`IRC_ERROR_TEXT`] instead of `text` on error, matching
/// `reference/channel-matrix`'s `reply_text_for`, which likewise never
/// forwards the error's own detail regardless of what it says).
///
/// `conversation_ref` not being one this module produced (no `chan:`/
/// `dm:` prefix, or a malformed tail -- see [`irc_target_for`]) yields no
/// lines at all, rather than guessing a target. `conversation_ref` is an
/// opaque token minted by [`inbound_from_privmsg`]; callers (Task 5) must
/// pass it back to this function unmodified, never construct or edit one
/// by hand.
pub fn reply_lines(conversation_ref: &str, text: &str, error: Option<&str>) -> ReplyLines {
    let Some(target) = irc_target_for(conversation_ref) else {
        return ReplyLines {
            lines: Vec::new(),
            skipped: 0,
        };
    };
    let body: &str = match error {
        Some(_) => IRC_ERROR_TEXT,
        None => text,
    };

    let mut lines = Vec::new();
    let mut skipped = 0;
    for chunk in split_for_irc(body, target) {
        let candidate = line("PRIVMSG", &[target, &chunk]);
        match serialize_line(&candidate) {
            Ok(_) => lines.push(candidate),
            Err(_) => skipped += 1,
        }
    }
    ReplyLines { lines, skipped }
}

#[cfg(test)]
mod reply_routing_tests {
    use super::*;

    fn privmsg(tags: &[(&str, &str)], prefix: &str, target: &str, text: &str) -> IrcLine {
        IrcLine {
            tags: tags
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            prefix: Some(prefix.to_string()),
            command: "PRIVMSG".to_string(),
            params: vec![target.to_string(), text.to_string()],
        }
    }

    // ---- inbound_from_privmsg ----

    #[test]
    fn an_addressed_channel_message_is_inbound_with_the_address_stripped_control_unaddressed_is_none(
    ) {
        let addressed = privmsg(&[], "alice!a@host", "#kubeclaw", "kubeclaw: hello there");
        let inbound = inbound_from_privmsg(&addressed, "kubeclaw", "inst-1", 1).unwrap();
        assert_eq!(inbound.text, "hello there");
        assert_eq!(inbound.conversation_ref, "chan:#kubeclaw");

        // Positive control: identical message, minus the address, is None.
        let unaddressed = privmsg(&[], "alice!a@host", "#kubeclaw", "hello there");
        assert_eq!(
            inbound_from_privmsg(&unaddressed, "kubeclaw", "inst-1", 1),
            None
        );
    }

    #[test]
    fn a_dm_needs_no_mention() {
        let dm = privmsg(&[], "alice!a@host", "kubeclaw", "hello there");
        let inbound = inbound_from_privmsg(&dm, "kubeclaw", "inst-1", 1).unwrap();
        assert_eq!(inbound.text, "hello there");
    }

    #[test]
    fn an_account_tag_becomes_native_identity_control_no_tag_or_star_gives_none() {
        let tagged = privmsg(&[("account", "alice")], "alice!a@host", "kubeclaw", "hi");
        assert_eq!(
            inbound_from_privmsg(&tagged, "kubeclaw", "inst-1", 1)
                .unwrap()
                .native_identity,
            "alice"
        );

        // Positive control: no tag at all.
        let untagged = privmsg(&[], "alice!a@host", "kubeclaw", "hi");
        assert_eq!(
            inbound_from_privmsg(&untagged, "kubeclaw", "inst-1", 1)
                .unwrap()
                .native_identity,
            ""
        );

        // Positive control: the literal "*" IRCv3 uses for "no account".
        let starred = privmsg(&[("account", "*")], "alice!a@host", "kubeclaw", "hi");
        assert_eq!(
            inbound_from_privmsg(&starred, "kubeclaw", "inst-1", 1)
                .unwrap()
                .native_identity,
            ""
        );
    }

    #[test]
    fn msgid_becomes_the_idempotency_key_control_absence_falls_back_to_the_sequence() {
        let with_id = privmsg(&[("msgid", "m-1")], "alice!a@host", "kubeclaw", "hi");
        assert_eq!(
            inbound_from_privmsg(&with_id, "kubeclaw", "inst-1", 42)
                .unwrap()
                .idempotency_key,
            "m-1"
        );

        // Positive control: no msgid tag falls back to instance+seq, and
        // two different seqs never collide.
        let without_id = privmsg(&[], "alice!a@host", "kubeclaw", "hi");
        let first = inbound_from_privmsg(&without_id, "kubeclaw", "inst-1", 1)
            .unwrap()
            .idempotency_key;
        let second = inbound_from_privmsg(&without_id, "kubeclaw", "inst-1", 2)
            .unwrap()
            .idempotency_key;
        assert_ne!(first, second);
    }

    #[test]
    fn the_bots_own_message_is_never_forwarded() {
        let from_bot = privmsg(&[], "kubeclaw!b@host", "#kubeclaw", "kubeclaw: hi");
        assert_eq!(
            inbound_from_privmsg(&from_bot, "kubeclaw", "inst-1", 1),
            None
        );
    }

    #[test]
    fn a_non_privmsg_line_is_never_forwarded() {
        let notice = IrcLine {
            tags: Default::default(),
            prefix: Some("alice!a@host".to_string()),
            command: "NOTICE".to_string(),
            params: vec!["kubeclaw".to_string(), "hi".to_string()],
        };
        assert_eq!(inbound_from_privmsg(&notice, "kubeclaw", "inst-1", 1), None);
    }

    #[test]
    fn a_channel_ref_and_a_dm_ref_from_the_same_name_never_collide() {
        // A user whose nick happens to equal the channel's bare name
        // (minus sigil) -- an adversarial-ish but legal case: the two
        // refs must not collide despite sharing that name.
        let from_matching_nick = privmsg(&[], "chan!b@host", "kubeclaw", "hi");
        let dm_inbound =
            inbound_from_privmsg(&from_matching_nick, "kubeclaw", "inst-1", 1).unwrap();
        assert_eq!(dm_inbound.conversation_ref, "dm:chan");

        let channel_msg = privmsg(&[], "chan!b@host", "#chan", "kubeclaw: hi");
        let chan_inbound = inbound_from_privmsg(&channel_msg, "kubeclaw", "inst-1", 1).unwrap();
        assert_eq!(chan_inbound.conversation_ref, "chan:#chan");
        assert_ne!(dm_inbound.conversation_ref, chan_inbound.conversation_ref);
    }

    // ---- reply_lines ----

    #[test]
    fn a_successful_reply_goes_to_the_channel_target_control_a_dm_goes_to_the_peer_nick() {
        let in_channel = reply_lines("chan:#kubeclaw", "hi there", None);
        assert_eq!(in_channel.lines.len(), 1);
        assert_eq!(in_channel.lines[0].params[0], "#kubeclaw");
        assert_eq!(in_channel.lines[0].params[1], "hi there");
        assert_eq!(in_channel.skipped, 0);

        let in_dm = reply_lines("dm:alice", "hi there", None);
        assert_eq!(in_dm.lines.len(), 1);
        assert_eq!(in_dm.lines[0].params[0], "alice");
        assert_eq!(in_dm.lines[0].params[1], "hi there");
    }

    #[test]
    fn an_error_in_a_channel_is_posted_not_suppressed() {
        // The explicit trim of I6: a channel turn error is POSTED, same as
        // a DM's, never suppressed.
        let posted = reply_lines("chan:#kubeclaw", "irrelevant", Some("boom"));
        assert_eq!(posted.lines.len(), 1);
        assert_eq!(posted.lines[0].command, "PRIVMSG");
        assert_eq!(posted.lines[0].params[0], "#kubeclaw");

        // Positive control: the identical error, in a DM, is also posted.
        let dm_posted = reply_lines("dm:alice", "irrelevant", Some("boom"));
        assert_eq!(dm_posted.lines.len(), 1);
    }

    #[test]
    fn the_error_detail_never_leaks_into_the_reply_text_channel_or_dm() {
        let secret = "stack trace or secret";
        let in_channel = reply_lines("chan:#kubeclaw", "irrelevant", Some(secret));
        assert!(!in_channel.lines[0].params[1].contains("stack trace"));

        let in_dm = reply_lines("dm:alice", "irrelevant", Some(secret));
        assert!(!in_dm.lines[0].params[1].contains("stack trace"));
    }

    #[test]
    fn a_multi_line_reply_becomes_several_privmsgs() {
        let multi = reply_lines("chan:#kubeclaw", "line one\nline two\nline three", None);
        assert_eq!(multi.lines.len(), 3);
        assert_eq!(multi.lines[0].params[1], "line one");
        assert_eq!(multi.lines[1].params[1], "line two");
        assert_eq!(multi.lines[2].params[1], "line three");
        for l in &multi.lines {
            assert!(serialize_line(l).is_ok());
        }
        assert_eq!(multi.skipped, 0);
    }

    #[test]
    fn an_unrecognised_conversation_ref_produces_no_lines() {
        let none = reply_lines("not-a-real-ref", "hi", None);
        assert_eq!(none.lines, Vec::new());
        assert_eq!(none.skipped, 0);
    }

    #[test]
    fn a_malformed_chan_or_dm_tail_produces_no_lines_control_a_well_formed_ref_does() {
        // Quality-review fix: irc_target_for used to strip the namespace
        // prefix without validating what was left, so a ref like
        // "chan:eve" (no sigil) would strip to "eve" and silently route
        // an intended channel reply to a DM with a stranger.
        for bad in [
            "chan:eve", // no #/& sigil at all
            "chan:",    // nothing after the namespace
            "chan:#",   // sigil with nothing after it
            "dm:",      // nothing after the namespace
            "dm:#chan", // '#' is not a legal nick character
        ] {
            let result = reply_lines(bad, "hi", None);
            assert_eq!(result.lines, Vec::new(), "expected no lines for {bad:?}");
            assert_eq!(result.skipped, 0, "expected no skips for {bad:?}");
        }

        // Positive controls: the well-formed equivalents of the first and
        // last bad cases above both do produce a line.
        assert_eq!(reply_lines("chan:#kubeclaw", "hi", None).lines.len(), 1);
        assert_eq!(reply_lines("dm:alice", "hi", None).lines.len(), 1);
    }

    #[test]
    fn every_reply_lines_output_serialises_split_for_irc_guarantee_held() {
        // Pins split_for_irc's own guarantee (its doc comment) from this
        // call site: skipped must be 0 for arbitrary, adversarial text.
        let long = "x".repeat(2000);
        let texts = [
            "hello",
            "has : colons , commas and\ttabs",
            long.as_str(),
            "line one\nline two\r\nline three\rline four",
        ];
        for text in texts {
            let result = reply_lines("chan:#kubeclaw", text, None);
            assert_eq!(result.skipped, 0, "unexpected skip for {text:?}");
            for l in &result.lines {
                assert!(serialize_line(l).is_ok());
            }
        }
    }
}

// ---------------------------------------------------------------------
// Task 3: the CONNECT handshake to the broker + TLS-over-tunnel connector
// (I3, I5, I15). Transport-only -- no dependency on this file's codec,
// state-machine, or line-splitting logic above.
// ---------------------------------------------------------------------

/// The broker's capability-token header
/// (`crates/broker/src/connect.rs`'s `kubeclaw_proto::TOKEN_HEADER`,
/// copied as a local literal rather than imported -- this crate is a
/// reference vehicle standing in for an independent adapter author, who
/// only has the published wire contract, not our internal crates; same
/// reason `reference/channel-local` keeps its own copy).
const TUNNEL_TOKEN_HEADER: &str = "x-kubeclaw-token";

/// I3: the raw CONNECT request this adapter sends the broker, copied in
/// shape from `reference/channel-local::connect_request` (that crate is
/// bin-only, no library to depend on).
fn connect_request_line(authority: &str, token: &str) -> String {
    format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{TUNNEL_TOKEN_HEADER}: {token}\r\n\r\n"
    )
}

enum StatusClass {
    Denied(u16),
    Error(String),
}

/// I15: a 401/403 is the ONE denial class that means "the token itself is
/// bad" -- everything else (404 unknown entry, 5xx operational) is a
/// different failure this function does not special-case. The one public
/// name for this check -- no `_pub` twin.
pub fn is_auth_rejection(status: u16) -> bool {
    matches!(status, 401 | 403)
}

/// Classifies a non-200, non-auth-rejection CONNECT status as an explicit
/// refusal (`4xx`, `Denied`) or an operational failure (everything else --
/// `5xx`, or any other range) that a caller must not treat as a denial.
/// `connect_through_tunnel` intercepts 401/403 via [`is_auth_rejection`]
/// before this function ever sees them (see [`ConnectOutcome::TokenRejected`]).
fn classify_status(code: u16) -> StatusClass {
    if (400..500).contains(&code) {
        StatusClass::Denied(code)
    } else {
        StatusClass::Error(format!("unexpected CONNECT status {code}"))
    }
}

fn parse_status_line(resp: &str) -> Option<u16> {
    resp.lines().next()?.split_whitespace().nth(1)?.parse().ok()
}

/// A CONNECT response's header block (status line + any other headers)
/// must arrive within this many bytes of a `\r\n\r\n` terminator or the
/// handshake gives up -- bounds how much of a pathological or malicious
/// response `connect_through_tunnel` will ever buffer while hunting for
/// the terminator.
const MAX_HEADER_BYTES: usize = 8192;

/// The bound on every network step of the handshake: dialing the broker,
/// and reading its CONNECT response header, byte by byte.
const HANDSHAKE_STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// I5/I15: reads the capability token fresh on EVERY connect attempt --
/// never cached -- so an operator re-minting the token file (e.g. after
/// `kubeclaw-admin channel-token mint`) takes effect on the adapter's next
/// reconnect with no restart required. Never logs the value.
// ponytail: the `String` this returns isn't zeroised on drop (its heap
// buffer can linger in freed memory until reused) -- a real hardening
// concern for a production credential path, but this crate is a
// reference vehicle, not that; add `zeroize`/`secrecy` if this code is
// ever lifted into a production adapter.
pub fn read_token(path: &str) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| anyhow::anyhow!("reading capability token at {path}: {e}"))
}

/// I15: the sole broker-CONNECT outcome meaning "the token itself is bad"
/// (401/403) -- distinct from an ordinary [`ConnectOutcome::Denied`] (e.g.
/// a 404 unknown catalog entry) or [`ConnectOutcome::Error`] (a 5xx
/// operational failure), so Task 5's reconnect loop can log the one
/// actionable message below and back off at [`TOKEN_REJECTED_BACKOFF`]
/// instead of retrying tightly. Carries no fields -- in particular, never
/// the token or the numeric status -- so neither its `Display` nor its
/// `Debug` can ever leak anything secret.
#[derive(Debug)]
pub struct TunnelTokenRejected;

impl std::fmt::Display for TunnelTokenRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tunnel token rejected — re-mint with kubeclaw-admin channel-token mint"
        )
    }
}

impl std::error::Error for TunnelTokenRejected {}

/// I15: the capped, slow rate Task 5's reconnect loop backs off to after a
/// [`ConnectOutcome::TokenRejected`] -- deliberately much looser than an
/// ordinary transient-failure retry, since nothing about a rejected token
/// resolves itself without an operator re-minting it.
pub const TOKEN_REJECTED_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The three-way outcome of [`connect_through_tunnel`], consumed by
/// Task 5's reconnect loop.
pub enum ConnectOutcome {
    /// The CONNECT upgraded (status 200); the tunnel stream follows.
    Ok(tokio::net::TcpStream),
    /// An explicit, non-token refusal (e.g. 404 unknown catalog entry).
    Denied(u16),
    /// I15: the token itself was refused (401/403) -- see
    /// [`TunnelTokenRejected`].
    TokenRejected(TunnelTokenRejected),
    /// Anything else: a 5xx, a malformed response, or a transport
    /// failure. Never logs the token.
    Error(String),
}

/// The CONNECT handshake (I3), copied in shape from
/// `reference/channel-local`'s `run_probe`/`read_connect_response` (that
/// crate is bin-only, no library to depend on) but returning the raw,
/// upgraded `TcpStream` on success instead of echoing a test payload --
/// this adapter continues past the upgrade into `wrap_tls`, it does not
/// prove the tunnel and stop.
///
/// Unlike `reference/channel-local`'s chunked read (which must capture
/// and replay any tunnel bytes it over-reads past the header terminator),
/// this reads the header ONE BYTE at a time: the read never consumes
/// anything past the final byte of `\r\n\r\n`, so whatever the peer sends
/// next (the start of the TLS handshake `wrap_tls` performs) stays
/// buffered in the socket for the next reader rather than needing to be
/// captured here and handed back out-of-band. The header block is a few
/// dozen bytes, so the extra syscalls cost nothing that matters -- this
/// runs once per (re)connect, never on a hot path.
pub async fn connect_through_tunnel(
    broker_addr: &str,
    tunnel_target: &str,
    token: &str,
) -> ConnectOutcome {
    connect_through_tunnel_with_timeout(broker_addr, tunnel_target, token, HANDSHAKE_STEP_TIMEOUT)
        .await
}

/// The same CONNECT handshake `connect_through_tunnel` performs, but with
/// an injectable timeout -- exists so tests can prove the header-read
/// deadline holds against a peer that drips bytes one at a time, without
/// waiting out `HANDSHAKE_STEP_TIMEOUT`'s real 10 seconds (same seam
/// `wrap_tls_with_timeout` and `reference/channel-local`'s own
/// `run_probe`/`run_probe_with_timeout` use).
async fn connect_through_tunnel_with_timeout(
    broker_addr: &str,
    tunnel_target: &str,
    token: &str,
    timeout: std::time::Duration,
) -> ConnectOutcome {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut sock =
        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(broker_addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return ConnectOutcome::Error(format!("connecting to broker: {e}")),
            Err(_) => return ConnectOutcome::Error("timed out connecting to broker".to_string()),
        };

    let req = connect_request_line(tunnel_target, token);
    // A broker that accepts the connection but never drains its receive
    // buffer could otherwise hang this write forever; bounded like every
    // other step in this handshake. A deterministic test specifically for
    // this case is impractical -- the kernel's own send buffer absorbs a
    // request this small long before the write future would ever block
    // on a slow/stalled peer -- so this relies on the structural wrap
    // (and this comment) rather than a test.
    match tokio::time::timeout(timeout, sock.write_all(req.as_bytes())).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return ConnectOutcome::Error(format!("sending CONNECT request: {e}")),
        Err(_) => return ConnectOutcome::Error("timed out sending CONNECT request".to_string()),
    }

    // ONE total deadline across the whole header read, not one timeout
    // window restarted on every byte -- a peer that drips a single byte
    // just under `timeout` on every read would otherwise reset the clock
    // each time and could hold this open for up to MAX_HEADER_BYTES ×
    // `timeout` instead of `timeout`.
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    let status = loop {
        match tokio::time::timeout_at(deadline, sock.read(&mut byte)).await {
            Ok(Ok(0)) => {
                return ConnectOutcome::Error(
                    "broker closed the connection with no response".to_string(),
                )
            }
            Ok(Ok(_)) => buf.push(byte[0]),
            Ok(Err(e)) => return ConnectOutcome::Error(format!("reading CONNECT response: {e}")),
            Err(_) => {
                return ConnectOutcome::Error("timed out reading CONNECT response".to_string())
            }
        }
        if buf.len() > MAX_HEADER_BYTES {
            return ConnectOutcome::Error(format!(
                "CONNECT response header exceeded {MAX_HEADER_BYTES} bytes without a blank line"
            ));
        }
        if buf.ends_with(b"\r\n\r\n") {
            let header_text = String::from_utf8_lossy(&buf).to_string();
            break match parse_status_line(&header_text) {
                Some(s) => s,
                None => {
                    return ConnectOutcome::Error(format!(
                        "unparseable CONNECT response: {header_text:?}"
                    ))
                }
            };
        }
    };

    match status {
        200 => ConnectOutcome::Ok(sock),
        code if is_auth_rejection(code) => ConnectOutcome::TokenRejected(TunnelTokenRejected),
        code => match classify_status(code) {
            StatusClass::Denied(c) => ConnectOutcome::Denied(c),
            StatusClass::Error(detail) => ConnectOutcome::Error(detail),
        },
    }
}

/// rustls 0.23 links both the `ring` and `aws-lc-rs` crypto backends if
/// this crate's own `Cargo.toml` ever asks for `aws_lc_rs` (rustls's
/// default feature) while a sibling crate elsewhere in the workspace
/// requests `ring` -- `cargo build --workspace` / `cargo test
/// --workspace` unify features across every crate that depends on the
/// same `rustls` version. With two backends compiled in, rustls can no
/// longer auto-select a default provider, and every unguarded
/// `ClientConfig::builder()` / `ServerConfig::builder()` call panics
/// (`CryptoProvider::get_default_or_install_from_crate_features`'s
/// documented behavior) -- the D3/gate-6 regression
/// (crates/coordinator/tests/rustls_crypto_provider_unification.rs).
/// This crate's `Cargo.toml` is pinned to `default-features = false` +
/// `ring` only (matching crates/broker/Cargo.toml's choice), so `ring` is
/// the one provider feature ever compiled in, whether this crate is
/// built standalone (`-p kubeclaw-channel-irc`) or as part of the
/// workspace. Installing it explicitly, once, before the first builder
/// call removes any reliance on rustls's own crate-feature
/// auto-selection (which only fires when exactly one provider feature is
/// compiled in, and would otherwise silently break if that ever
/// changed).
fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// I3: TLS inside the tunnel, verifying certificates always -- there is no
/// code path in this function that reaches `dangerous()`. A custom CA
/// (`ca_file`, `KUBECLAW_IRC_CA_FILE`) is parsed with `rustls-pemfile`
/// into a fresh `RootCertStore`; an unset `ca_file` uses
/// `webpki_roots::TLS_SERVER_ROOTS`.
///
/// `sni_host` is the config-supplied verification name and may be an IP
/// address (the e2e Ergo cert's SAN is the IP `192.168.58.12`, not a DNS
/// name) -- parsed explicitly as one when it is one, rather than relying
/// on `ServerName`'s own string-parsing fallback, so an IP literal always
/// verifies against the cert's IP SAN.
pub async fn wrap_tls(
    stream: tokio::net::TcpStream,
    sni_host: &str,
    ca_file: Option<&str>,
) -> anyhow::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    wrap_tls_with_timeout(stream, sni_host, ca_file, HANDSHAKE_STEP_TIMEOUT).await
}

/// The same TLS handshake `wrap_tls` performs, but with an injectable
/// timeout -- exists so tests can prove a stalled-peer handshake times
/// out without waiting on `HANDSHAKE_STEP_TIMEOUT`'s real 10 seconds (the
/// same seam `reference/channel-local`'s own
/// `run_probe`/`run_probe_with_timeout` uses, for the same reason).
async fn wrap_tls_with_timeout(
    stream: tokio::net::TcpStream,
    sni_host: &str,
    ca_file: Option<&str>,
    timeout: std::time::Duration,
) -> anyhow::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    ensure_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    match ca_file {
        Some(path) => {
            let pem = std::fs::read(path)
                .map_err(|e| anyhow::anyhow!("reading IRC CA file at {path}: {e}"))?;
            let mut reader = pem.as_slice();
            for cert in rustls_pemfile::certs(&mut reader) {
                roots.add(cert.map_err(|e| anyhow::anyhow!("parsing IRC CA file: {e}"))?)?;
            }
            // An empty file and a non-PEM file both parse "successfully"
            // as zero certificates (`rustls_pemfile::certs` just finds no
            // `-----BEGIN CERTIFICATE-----` markers) -- without this
            // check that silently produces an empty trust store, and
            // every subsequent handshake fails with a vague "no root
            // certificates" style error instead of pointing at the
            // actual misconfiguration.
            if roots.roots.is_empty() {
                return Err(anyhow::anyhow!(
                    "KUBECLAW_IRC_CA_FILE contains no certificates"
                ));
            }
        }
        None => {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let server_name: rustls::pki_types::ServerName<'static> =
        match sni_host.parse::<std::net::IpAddr>() {
            Ok(ip) => ip.into(),
            Err(_) => rustls::pki_types::ServerName::try_from(sni_host.to_string())
                .map_err(|e| anyhow::anyhow!("invalid TLS server name {sni_host:?}: {e}"))?,
        };
    // A peer that accepts the TCP connection but stalls mid-handshake
    // (never completes its side of the TLS negotiation) must not hang
    // this adapter forever -- bounded the same way every CONNECT step
    // above already is.
    match tokio::time::timeout(timeout, connector.connect(server_name, stream)).await {
        Ok(Ok(tls)) => Ok(tls),
        Ok(Err(e)) => Err(anyhow::anyhow!("TLS handshake with {sni_host} failed: {e}")),
        Err(_) => Err(anyhow::anyhow!(
            "timed out performing TLS handshake with {sni_host}"
        )),
    }
}

#[cfg(test)]
mod tunnel_unit_tests {
    use super::*;

    #[test]
    fn connect_request_line_carries_the_authority_and_token_header() {
        let req = connect_request_line("192.168.58.12:6697", "tok.abc");
        assert!(req.starts_with("CONNECT 192.168.58.12:6697 HTTP/1.1\r\n"));
        assert!(req.contains("x-kubeclaw-token: tok.abc\r\n"));
        assert!(req.ends_with("\r\n\r\n"));
    }

    #[test]
    fn classify_status_maps_4xx_to_denied_and_5xx_to_error() {
        assert!(matches!(classify_status(401), StatusClass::Denied(401)));
        assert!(matches!(classify_status(403), StatusClass::Denied(403)));
        // Positive control: 200 is neither -- callers check for it before
        // ever calling classify_status.
        assert!(matches!(classify_status(502), StatusClass::Error(_)));
        assert!(matches!(classify_status(503), StatusClass::Error(_)));
    }

    #[test]
    fn is_auth_rejection_is_true_only_for_401_and_403() {
        // I15: distinguishes the "re-mint the token" case from every
        // other denial.
        assert!(is_auth_rejection(401));
        assert!(is_auth_rejection(403));
        assert!(!is_auth_rejection(404));
        assert!(!is_auth_rejection(400));
    }

    #[test]
    fn token_rejected_display_is_the_exact_actionable_message() {
        let err = TunnelTokenRejected;
        assert_eq!(
            err.to_string(),
            "tunnel token rejected — re-mint with kubeclaw-admin channel-token mint"
        );
    }

    #[test]
    fn read_token_re_reads_the_file_each_call_not_a_cached_copy() {
        // I5/I15 regression test: `read_token` must never memoise --
        // this is what lets an operator re-mint the token file and have
        // it picked up on the very next connect attempt with no restart.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "first\n").unwrap();
        assert_eq!(read_token(path.to_str().unwrap()).unwrap(), "first");
        std::fs::write(&path, "second\n").unwrap();
        assert_eq!(read_token(path.to_str().unwrap()).unwrap(), "second");
    }
}

#[cfg(test)]
mod tunnel_integration_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A bare TCP listener that answers every CONNECT with a fixed
    /// status, then (only for 200) becomes a byte-echo -- exactly the
    /// shape `reference/channel-local`'s own unit tests fake the broker
    /// with.
    async fn fake_broker_answering(
        status_line: &'static str,
        echo_after_upgrade: bool,
    ) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(status_line.as_bytes()).await.unwrap();
            if echo_after_upgrade {
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if sock.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        addr
    }

    #[tokio::test]
    async fn a_200_response_yields_an_ok_stream_that_carries_bytes() {
        // Positive control for the 401/403 test below.
        let addr = fake_broker_answering("HTTP/1.1 200 OK\r\n\r\n", true).await;
        match connect_through_tunnel(&addr.to_string(), "192.168.58.12:6697", "tok").await {
            ConnectOutcome::Ok(mut stream) => {
                stream.write_all(b"ping").await.unwrap();
                let mut buf = [0u8; 4];
                stream.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
            }
            _ => panic!("expected Ok, got a different outcome"),
        }
    }

    #[tokio::test]
    async fn a_401_and_a_403_both_yield_the_distinct_token_rejected_outcome() {
        // I15: the fake broker returns exactly what a real broker's
        // `crates/broker/src/connect.rs` returns for a bad/expired
        // token. See the test above for the 200 positive control.
        let addr = fake_broker_answering("HTTP/1.1 401 Unauthorized\r\n\r\n", false).await;
        match connect_through_tunnel(&addr.to_string(), "192.168.58.12:6697", "tok").await {
            ConnectOutcome::TokenRejected(_) => {}
            _ => panic!("expected TokenRejected for a 401"),
        }

        let addr2 = fake_broker_answering("HTTP/1.1 403 Forbidden\r\n\r\n", false).await;
        match connect_through_tunnel(&addr2.to_string(), "192.168.58.12:6697", "tok").await {
            ConnectOutcome::TokenRejected(_) => {}
            _ => panic!("expected TokenRejected for a 403"),
        }
    }

    #[tokio::test]
    async fn the_token_rejected_outcome_never_carries_the_token_in_display_or_debug() {
        // I5/security: the bearer token must never appear in logs, Debug
        // output, or error text -- proven here against the exact value
        // this connect attempt was made with.
        let addr = fake_broker_answering("HTTP/1.1 403 Forbidden\r\n\r\n", false).await;
        let secret_token = "tok.super.secret.value.12345";
        match connect_through_tunnel(&addr.to_string(), "192.168.58.12:6697", secret_token).await {
            ConnectOutcome::TokenRejected(err) => {
                let display = err.to_string();
                let debug = format!("{err:?}");
                assert!(!display.contains(secret_token));
                assert!(!debug.contains(secret_token));
                assert_eq!(
                    display,
                    "tunnel token rejected — re-mint with kubeclaw-admin channel-token mint"
                );
            }
            _ => panic!("expected TokenRejected"),
        }
    }

    #[tokio::test]
    async fn a_404_yields_denied_not_token_rejected() {
        // Distinguishes an ordinary denial (unknown catalog entry) from
        // I15's token-specific rejection -- both are 4xx, but only
        // 401/403 mean "the token is bad".
        let addr = fake_broker_answering("HTTP/1.1 404 Not Found\r\n\r\n", false).await;
        match connect_through_tunnel(&addr.to_string(), "192.168.58.12:6697", "tok").await {
            ConnectOutcome::Denied(404) => {}
            _ => panic!("expected Denied(404)"),
        }
    }

    #[tokio::test]
    async fn a_503_yields_error_not_denied() {
        // An operational failure, never a policy refusal -- same
        // distinction reference/channel-local's own classify_non_200
        // test pins.
        let addr = fake_broker_answering("HTTP/1.1 503 Service Unavailable\r\n\r\n", false).await;
        match connect_through_tunnel(&addr.to_string(), "192.168.58.12:6697", "tok").await {
            ConnectOutcome::Error(detail) => assert!(detail.contains("503")),
            _ => panic!("expected Error, got a different outcome"),
        }
    }

    // -- TLS-over-tunnel (I3) --------------------------------------------

    fn write_temp_pem(dir: &tempfile::TempDir, name: &str, pem: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, pem).unwrap();
        path
    }

    fn build_server_config(
        cert: &rcgen::Certificate,
        key_pair: &rcgen::KeyPair,
    ) -> rustls::ServerConfig {
        // Same ambiguous-provider concern `wrap_tls` guards against
        // applies to the in-process TLS test server: under a
        // workspace-unified build this call is the FIRST rustls builder
        // this test invokes (it runs before `connect_through_tunnel`/
        // `wrap_tls`), so it needs its own guarded install rather than
        // relying on `wrap_tls` to have already run.
        ensure_crypto_provider();
        let cert_der = cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der()),
        );
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap()
    }

    /// A real (in-process) TLS server, generated fresh per test with an
    /// IP SAN of `127.0.0.1` -- the loopback address every fake broker in
    /// this module binds to. Echoes whatever it receives post-handshake.
    async fn spawn_tls_echo_server(server_config: rustls::ServerConfig) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_config));
        tokio::spawn(async move {
            let (sock, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let mut tls = match acceptor.accept(sock).await {
                Ok(tls) => tls,
                // The two negative tests never get this far on the
                // client side (the client's own verification fails
                // first); a failed server-side accept is a no-op here.
                Err(_) => return,
            };
            let mut buf = [0u8; 1024];
            loop {
                match tls.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if tls.write_all(&buf[..n]).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        addr
    }

    /// A fake broker that answers 200, then becomes a raw byte pipe to
    /// `backend_addr` -- modeling the real broker's byte-opaque tunnel
    /// passthrough (T9: "the broker sees an opaque TLS session it cannot
    /// inspect") in front of the TLS server above.
    async fn fake_broker_forwarding_to(
        status_line: &'static str,
        backend_addr: std::net::SocketAddr,
    ) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut client_sock, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let mut buf = [0u8; 1024];
            if client_sock.read(&mut buf).await.is_err() {
                return;
            }
            if client_sock.write_all(status_line.as_bytes()).await.is_err() {
                return;
            }
            let mut backend = match tokio::net::TcpStream::connect(backend_addr).await {
                Ok(s) => s,
                Err(_) => return,
            };
            let _ = tokio::io::copy_bidirectional(&mut client_sock, &mut backend).await;
        });
        addr
    }

    #[tokio::test]
    async fn tls_over_the_tunnel_succeeds_with_the_matching_ca_and_round_trips_bytes() {
        // Positive control for both negative tests below.
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let backend_addr = spawn_tls_echo_server(build_server_config(&cert, &key_pair)).await;
        let broker_addr = fake_broker_forwarding_to("HTTP/1.1 200 OK\r\n\r\n", backend_addr).await;

        let dir = tempfile::tempdir().unwrap();
        let ca_path = write_temp_pem(&dir, "ca.pem", &cert.pem());

        let stream = match connect_through_tunnel(
            &broker_addr.to_string(),
            "irc.internal:6697",
            "tok",
        )
        .await
        {
            ConnectOutcome::Ok(stream) => stream,
            _ => panic!("expected Ok"),
        };
        let mut tls = wrap_tls(stream, "127.0.0.1", Some(ca_path.to_str().unwrap()))
            .await
            .expect("handshake with the matching CA and correct name must succeed");
        tls.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
    }

    #[tokio::test]
    async fn tls_over_the_tunnel_fails_with_the_wrong_ca() {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let backend_addr = spawn_tls_echo_server(build_server_config(&cert, &key_pair)).await;
        let broker_addr = fake_broker_forwarding_to("HTTP/1.1 200 OK\r\n\r\n", backend_addr).await;

        // A different self-signed cert as the trusted root -- not the
        // one the server actually presents.
        let wrong = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ca_path = write_temp_pem(&dir, "wrong-ca.pem", &wrong.cert.pem());

        let stream = match connect_through_tunnel(
            &broker_addr.to_string(),
            "irc.internal:6697",
            "tok",
        )
        .await
        {
            ConnectOutcome::Ok(stream) => stream,
            _ => panic!("expected Ok"),
        };
        let result = wrap_tls(stream, "127.0.0.1", Some(ca_path.to_str().unwrap())).await;
        assert!(
            result.is_err(),
            "expected the handshake to fail against a CA that never signed the server's cert"
        );
    }

    #[tokio::test]
    async fn tls_over_the_tunnel_fails_with_the_wrong_server_name() {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let backend_addr = spawn_tls_echo_server(build_server_config(&cert, &key_pair)).await;
        let broker_addr = fake_broker_forwarding_to("HTTP/1.1 200 OK\r\n\r\n", backend_addr).await;

        let dir = tempfile::tempdir().unwrap();
        let ca_path = write_temp_pem(&dir, "ca.pem", &cert.pem());

        let stream = match connect_through_tunnel(
            &broker_addr.to_string(),
            "irc.internal:6697",
            "tok",
        )
        .await
        {
            ConnectOutcome::Ok(stream) => stream,
            _ => panic!("expected Ok"),
        };
        // The cert's only SAN is 127.0.0.1; 127.0.0.2 must not verify
        // against it even though it's signed by the very CA we trust.
        let result = wrap_tls(stream, "127.0.0.2", Some(ca_path.to_str().unwrap())).await;
        assert!(
            result.is_err(),
            "expected the handshake to fail for a server name outside the cert's SAN list"
        );
    }

    #[tokio::test]
    async fn wrap_tls_times_out_when_the_peer_never_speaks_tls() {
        // A fake broker that completes CONNECT with 200 and then never
        // speaks TLS at all -- just holds the raw TCP connection open --
        // proves the TLS handshake step itself is bounded, not only the
        // CONNECT handshake before it. Uses `wrap_tls_with_timeout`
        // directly (rather than the fixed-10s `wrap_tls`) so this test
        // doesn't have to wait out the real timeout to prove the mapping.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let mut buf = [0u8; 1024];
            if sock.read(&mut buf).await.is_err() {
                return;
            }
            if sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.is_err() {
                return;
            }
            // Hold the connection open well past the test's own short
            // injected timeout instead of dropping it immediately, which
            // would let the handshake fail fast for the wrong reason
            // (connection reset, not a stall).
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });

        let stream =
            match connect_through_tunnel(&addr.to_string(), "192.168.58.12:6697", "tok").await {
                ConnectOutcome::Ok(stream) => stream,
                _ => panic!("expected Ok"),
            };

        let result = wrap_tls_with_timeout(
            stream,
            "127.0.0.1",
            None,
            std::time::Duration::from_millis(100),
        )
        .await;
        assert!(
            result.is_err(),
            "expected the TLS handshake to time out against a peer that never speaks TLS"
        );
    }

    #[tokio::test]
    async fn connect_through_tunnel_applies_one_total_deadline_not_a_per_byte_one() {
        // A fake broker that drips response bytes one at a time, slowly,
        // and never sends the closing "\r\n\r\n" -- a per-byte timeout
        // (the bug this test regresses) would keep resetting on every
        // arriving byte and never fire; only a single deadline spanning
        // the whole read can end this.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let mut buf = [0u8; 1024];
            if sock.read(&mut buf).await.is_err() {
                return;
            }
            for &b in b"HTTP/1.1 200 OK\r\n".iter().cycle().take(50) {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                if sock.write_all(&[b]).await.is_err() {
                    return;
                }
            }
        });

        let start = tokio::time::Instant::now();
        let outcome = connect_through_tunnel_with_timeout(
            &addr.to_string(),
            "192.168.58.12:6697",
            "tok",
            std::time::Duration::from_millis(200),
        )
        .await;
        let elapsed = start.elapsed();
        assert!(
            matches!(outcome, ConnectOutcome::Error(_)),
            "expected a timeout Error against a peer that never completes the header"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "expected the single total deadline to fire well under 1s, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn connect_through_tunnel_succeeds_when_the_drip_finishes_within_the_deadline() {
        // Positive control for the test above: the same drip-feed style,
        // but completing the header comfortably inside the deadline,
        // must still succeed.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let mut buf = [0u8; 1024];
            if sock.read(&mut buf).await.is_err() {
                return;
            }
            for &b in b"HTTP/1.1 200 OK\r\n\r\n" {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                if sock.write_all(&[b]).await.is_err() {
                    return;
                }
            }
        });

        let outcome = connect_through_tunnel_with_timeout(
            &addr.to_string(),
            "192.168.58.12:6697",
            "tok",
            std::time::Duration::from_millis(200),
        )
        .await;
        assert!(
            matches!(outcome, ConnectOutcome::Ok(_)),
            "expected Ok when the drip completes inside the deadline"
        );
    }

    async fn connected_loopback_stream() -> tokio::net::TcpStream {
        // wrap_tls's CA-file checks below fail before `stream` is ever
        // touched -- any live TcpStream will do.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        tokio::net::TcpStream::connect(addr).await.unwrap()
    }

    #[tokio::test]
    async fn wrap_tls_rejects_an_empty_ca_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty-ca.pem");
        std::fs::write(&path, "").unwrap();

        let stream = connected_loopback_stream().await;
        let err = wrap_tls(stream, "127.0.0.1", Some(path.to_str().unwrap()))
            .await
            .expect_err(
                "an empty CA file must be rejected, not silently produce an empty trust store",
            );
        assert!(
            err.to_string()
                .contains("KUBECLAW_IRC_CA_FILE contains no certificates"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn wrap_tls_rejects_a_non_pem_ca_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-pem.txt");
        std::fs::write(
            &path,
            "this is not a PEM file at all\njust some plain text\n",
        )
        .unwrap();

        let stream = connected_loopback_stream().await;
        let err = wrap_tls(stream, "127.0.0.1", Some(path.to_str().unwrap()))
            .await
            .expect_err("a non-PEM CA file must be rejected");
        assert!(
            err.to_string()
                .contains("KUBECLAW_IRC_CA_FILE contains no certificates"),
            "got: {err}"
        );
    }
    // Positive control for both tests above: the existing
    // `tls_over_the_tunnel_succeeds_with_the_matching_ca_and_round_trips_bytes`
    // already proves a valid, non-empty CA file is accepted and used.
}
