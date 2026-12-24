//! Incremental decoding of a streamable-HTTP response body (`text/event-stream`).
//!
//! `SseDecoder` is fed the body chunk by chunk, so progress notifications can be seen while the call is still
//! running; `ResponseBody` wraps it with the response-size cap and the SSE-or-plain decision that
//! `HttpMcpClient::send_with_id` makes. The field rules are those of the one-shot `decode_sse_response`: lines end
//! at CRLF, CR or LF (a CRLF may be split across chunks); events end at a blank line; the `data` lines of one
//! event join with `\n`; a field line without a colon is a field with an empty value; comments and fields other than
//! `data` are ignored; an event with empty data dispatches nothing; a final event without a blank line is flushed
//! by `finish`. A `data` payload that is not JSON is an error, never skipped.
//!
//! Size accounting (docs/specs/2026-12-24-v2-long-running-tools.md LT15): the bytes of a `notifications/progress` event, well formed or
//! not, do not count against `MAX_RESPONSE_BYTES`; they have a budget of their own, `MAX_PROGRESS_BYTES`, past which further progress is
//! ignored (and counted dropped) without failing the call. Nothing of a progress event is retained.

use super::mcp::{id_matches, null_id_error};
use super::{CapabilityError, ErrorClass, MAX_RESPONSE_BYTES};

/// One decoded message of an event-stream body.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SseMessage {
    /// The JSON-RPC response (or error) that answers the request.
    Answer(serde_json::Value),
    /// A `notifications/progress` whose token is the request id.
    Progress {
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
        /// The size of the event on the wire.
        bytes: usize,
    },
    /// A `notifications/progress` that is not usable (another token, malformed, or past the progress budget): counted dropped.
    IgnoredProgress { bytes: usize },
}

/// What a call's progress notifications may add up to on the wire before further ones are ignored.
pub(crate) const MAX_PROGRESS_BYTES: usize = 4 * 1024 * 1024;

/// The body was not valid UTF-8 (carried as the source of an `anyhow` error so the caller can name the endpoint).
#[derive(Debug)]
pub(crate) struct InvalidUtf8(pub String);

impl std::fmt::Display for InvalidUtf8 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for InvalidUtf8 {}

pub(crate) struct SseDecoder {
    id: u64,
    /// Bytes of an incomplete UTF-8 character at the end of the last chunk.
    carry: Vec<u8>,
    /// The current, unterminated line.
    line: String,
    /// The previous character ended a line with CR: a following LF belongs to it.
    after_cr: bool,
    data: String,
    has_data: bool,
    answer: Option<serde_json::Value>,
    /// The bytes of the current event so far (lines, blank line included).
    event_bytes: usize,
}

impl SseDecoder {
    pub fn new(request_id: u64) -> Self {
        Self {
            id: request_id,
            carry: Vec::new(),
            line: String::new(),
            after_cr: false,
            data: String::new(),
            has_data: false,
            answer: None,
            event_bytes: 0,
        }
    }

    /// Whether the answer has been decoded: nothing after it is read.
    pub fn answered(&self) -> bool {
        self.answer.is_some()
    }

    /// Consumes the next chunk. Returns the messages it completed. After the answer, later bytes are still
    /// UTF-8 checked but nothing more is parsed.
    pub fn feed(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<SseMessage>> {
        let text = self.take_valid_text(chunk)?;
        let mut out = Vec::new();
        if self.answer.is_some() {
            return Ok(out);
        }
        for ch in text.chars() {
            self.event_bytes += ch.len_utf8();
            match ch {
                '\n' if self.after_cr => self.after_cr = false,
                '\n' | '\r' => {
                    self.after_cr = ch == '\r';
                    let line = std::mem::take(&mut self.line);
                    self.process_line(&line, &mut out)?;
                    if self.answer.is_some() {
                        return Ok(out);
                    }
                }
                _ => {
                    self.after_cr = false;
                    self.line.push(ch);
                }
            }
        }
        Ok(out)
    }

    /// The answer, or the "no matching message" error. Flushes a final unterminated event.
    pub fn finish(mut self) -> anyhow::Result<serde_json::Value> {
        if !self.carry.is_empty() {
            return Err(
                InvalidUtf8("incomplete UTF-8 sequence at the end of the body".into()).into(),
            );
        }
        if self.answer.is_none() {
            let mut sink = Vec::new();
            let line = std::mem::take(&mut self.line);
            if !line.is_empty() {
                self.process_line(&line, &mut sink)?;
            }
            if self.answer.is_none() {
                self.process_line("", &mut sink)?;
            }
        }
        self.answer.ok_or_else(|| {
            anyhow::anyhow!(
                "SSE stream ended without a JSON-RPC response object for request {}",
                self.id
            )
        })
    }

    /// Appends `chunk` to the carried bytes and returns the longest valid text; keeps an incomplete tail.
    fn take_valid_text(&mut self, chunk: &[u8]) -> anyhow::Result<String> {
        let joined: Vec<u8>;
        let bytes: &[u8] = if self.carry.is_empty() {
            chunk
        } else {
            joined = [self.carry.as_slice(), chunk].concat();
            &joined
        };
        let (text, tail) = match std::str::from_utf8(bytes) {
            Ok(s) => (s.to_string(), Vec::new()),
            Err(e) if e.error_len().is_none() => {
                let (ok, rest) = bytes.split_at(e.valid_up_to());
                (
                    std::str::from_utf8(ok)
                        .expect("prefix is valid")
                        .to_string(),
                    rest.to_vec(),
                )
            }
            Err(e) => return Err(InvalidUtf8(e.to_string()).into()),
        };
        self.carry = tail;
        Ok(text)
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<SseMessage>) -> anyhow::Result<()> {
        if line.is_empty() {
            let (data, has_data) = (
                std::mem::take(&mut self.data),
                std::mem::take(&mut self.has_data),
            );
            let bytes = std::mem::take(&mut self.event_bytes);
            if has_data && !data.trim().is_empty() {
                let msg: serde_json::Value = serde_json::from_str(data.trim())
                    .map_err(|e| anyhow::anyhow!("malformed SSE data line {data:?}: {e}"))?;
                self.dispatch(msg, bytes, out);
            }
            return Ok(());
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        if field == "data" {
            if self.has_data {
                self.data.push('\n');
            }
            self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
            self.has_data = true;
        }
        Ok(())
    }

    fn dispatch(&mut self, msg: serde_json::Value, bytes: usize, out: &mut Vec<SseMessage>) {
        if let Some(method) = msg.get("method") {
            if method.as_str() == Some("notifications/progress") {
                out.push(
                    progress_message(&msg, self.id, bytes)
                        .unwrap_or(SseMessage::IgnoredProgress { bytes }),
                );
            }
            return;
        }
        let answers = (id_matches(&msg, self.id) || null_id_error(&msg))
            && (msg.get("result").is_some() || msg.get("error").is_some());
        if answers {
            out.push(SseMessage::Answer(msg.clone()));
            self.answer = Some(msg);
        }
    }
}

/// A well-formed `notifications/progress` for this request's token; anything else is `None` (ignored). A `message` of `null` is an
/// absent one.
fn progress_message(msg: &serde_json::Value, id: u64, bytes: usize) -> Option<SseMessage> {
    let params = msg.get("params")?;
    let token = params.get("progressToken")?.as_number()?;
    if !(token.as_u64() == Some(id) || token.as_f64() == Some(id as f64)) {
        return None;
    }
    let progress = params.get("progress")?.as_f64()?;
    let total = params.get("total").and_then(|t| t.as_f64());
    let message = match params.get("message") {
        None | Some(serde_json::Value::Null) => None,
        Some(m) => Some(m.as_str()?.to_string()),
    };
    Some(SseMessage::Progress {
        progress,
        total,
        message,
        bytes,
    })
}

/// The decoded body of a successful (or 4xx) response.
pub(crate) enum Body {
    Sse(serde_json::Value),
    Plain(String),
}

enum Mode {
    /// Only blank bytes (or a prefix of `data:` / `event:`) so far; the bytes are held.
    Undecided(Vec<u8>),
    Plain(Vec<u8>),
    Sse(SseDecoder),
}

/// Reads a response body chunk by chunk: counts every byte except those of progress notifications against
/// `MAX_RESPONSE_BYTES` (those have `MAX_PROGRESS_BYTES` of their own), decides between an event stream and a plain body, and feeds
/// the former to an `SseDecoder`.
pub(crate) struct ResponseBody {
    endpoint: String,
    id: u64,
    /// Bytes counted against `MAX_RESPONSE_BYTES`: everything received less the progress events seen so far.
    seen: usize,
    /// Bytes of progress events seen so far.
    progress_bytes: usize,
    mode: Mode,
}

impl ResponseBody {
    /// `declared_sse`: the content type says `text/event-stream`. `force_plain`: buffer whatever arrives (a 4xx).
    pub fn new(endpoint: &str, id: u64, declared_sse: bool, force_plain: bool) -> Self {
        let mode = if force_plain {
            Mode::Plain(Vec::new())
        } else if declared_sse {
            Mode::Sse(SseDecoder::new(id))
        } else {
            Mode::Undecided(Vec::new())
        };
        Self {
            endpoint: endpoint.to_string(),
            id,
            seen: 0,
            progress_bytes: 0,
            mode,
        }
    }

    /// Whether the answer of an event stream has been decoded (the rest of the body need not be read).
    pub fn answered(&self) -> bool {
        matches!(&self.mode, Mode::Sse(d) if d.answered())
    }

    /// Counts and consumes one chunk; returns the stream messages it completed (empty for a plain body). The bytes of the progress
    /// events it completed are taken back off the count, so the cap is checked after an event stream chunk is decoded (a chunk is
    /// already in memory; the decoder keeps at most the one event it is reading).
    pub fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<SseMessage>> {
        if !matches!(self.mode, Mode::Sse(_)) {
            self.check_cap(self.seen + chunk.len())?;
        }
        self.seen += chunk.len();
        let messages = match &mut self.mode {
            Mode::Plain(buf) => {
                buf.extend_from_slice(chunk);
                Vec::new()
            }
            Mode::Sse(decoder) => decoder.feed(chunk).map_err(|e| self.wrap(e))?,
            Mode::Undecided(buf) => {
                buf.extend_from_slice(chunk);
                match looks_like_sse(buf) {
                    Some(sse) => self.decide(sse)?,
                    None => Vec::new(),
                }
            }
        };
        let messages = self.account_progress(messages);
        self.check_cap(self.seen)?;
        Ok(messages)
    }

    /// Takes the bytes of the progress events off the response count and onto the progress budget; past the budget a progress message
    /// becomes an ignored one.
    fn account_progress(&mut self, messages: Vec<SseMessage>) -> Vec<SseMessage> {
        messages
            .into_iter()
            .map(|m| match m {
                SseMessage::Progress { bytes, .. } | SseMessage::IgnoredProgress { bytes } => {
                    self.seen = self.seen.saturating_sub(bytes);
                    self.progress_bytes = self.progress_bytes.saturating_add(bytes);
                    match m {
                        SseMessage::Progress { .. } if self.progress_bytes > MAX_PROGRESS_BYTES => {
                            SseMessage::IgnoredProgress { bytes }
                        }
                        other => other,
                    }
                }
                other => other,
            })
            .collect()
    }

    fn check_cap(&self, total: usize) -> anyhow::Result<()> {
        if total > MAX_RESPONSE_BYTES {
            return Err(self.invalid(format!(
                "capability response from {} exceeded {MAX_RESPONSE_BYTES} bytes; aborting to bound memory \
                 (the limit is {MAX_RESPONSE_BYTES} bytes: request less or paginate)",
                self.endpoint
            )));
        }
        Ok(())
    }

    /// The end of the body: the answer of an event stream, or the buffered text of a plain body.
    pub fn finish(mut self) -> anyhow::Result<Body> {
        if let Mode::Undecided(buf) = &self.mode {
            let sse = looks_like_sse(buf).unwrap_or(false);
            self.decide(sse)?;
        }
        match self.mode {
            Mode::Sse(decoder) => decoder
                .finish()
                .map(Body::Sse)
                .map_err(|e| wrap_error(&self.endpoint, e)),
            Mode::Plain(buf) => String::from_utf8(buf).map(Body::Plain).map_err(|e| {
                super::mcp::invalid(format!(
                    "capability response from {} was not valid UTF-8: {e}",
                    self.endpoint
                ))
            }),
            Mode::Undecided(_) => unreachable!("decided above"),
        }
    }

    fn decide(&mut self, sse: bool) -> anyhow::Result<Vec<SseMessage>> {
        let Mode::Undecided(held) = std::mem::replace(&mut self.mode, Mode::Plain(Vec::new()))
        else {
            return Ok(Vec::new());
        };
        if sse {
            let mut decoder = SseDecoder::new(self.id);
            let out = decoder
                .feed(&held)
                .map_err(|e| wrap_error(&self.endpoint, e));
            self.mode = Mode::Sse(decoder);
            out
        } else {
            self.mode = Mode::Plain(held);
            Ok(Vec::new())
        }
    }

    fn invalid(&self, message: String) -> anyhow::Error {
        CapabilityError::err(ErrorClass::InvalidResponse, None, message)
    }

    fn wrap(&self, e: anyhow::Error) -> anyhow::Error {
        wrap_error(&self.endpoint, e)
    }
}

fn wrap_error(endpoint: &str, e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<InvalidUtf8>() {
        Some(u) => super::mcp::invalid(format!(
            "capability response from {endpoint} was not valid UTF-8: {u}"
        )),
        None => super::mcp::invalid(e.to_string()),
    }
}

/// `Some(true)` when the first non-blank text starts with `data:` or `event:`, `Some(false)` when it cannot,
/// `None` while the bytes so far are blank or a proper prefix of one of those.
fn looks_like_sse(buf: &[u8]) -> Option<bool> {
    let (valid, incomplete) = match std::str::from_utf8(buf) {
        Ok(s) => (s, false),
        Err(e) => (
            std::str::from_utf8(&buf[..e.valid_up_to()]).expect("prefix is valid"),
            e.error_len().is_none(),
        ),
    };
    let trimmed = valid.trim_start();
    if trimmed.starts_with("data:") || trimmed.starts_with("event:") {
        return Some(true);
    }
    let could_grow = valid.len() == buf.len() || incomplete;
    let is_prefix =
        trimmed.is_empty() || "data:".starts_with(trimmed) || "event:".starts_with(trimmed);
    if is_prefix && could_grow {
        None
    } else {
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESP_7: &str = r#"data: {"jsonrpc":"2.0","id":7,"result":{"tools":[]}}"#;

    fn sse(events: &[&str]) -> String {
        events.iter().map(|e| format!("{e}\n\n")).collect()
    }

    /// Decodes `body` fed as the given chunks.
    fn run(chunks: &[&[u8]], id: u64) -> anyhow::Result<serde_json::Value> {
        let mut d = SseDecoder::new(id);
        for c in chunks {
            d.feed(c)?;
        }
        d.finish()
    }

    fn outcomes(body: &str, id: u64) -> Vec<String> {
        let bytes = body.as_bytes();
        let show = |r: anyhow::Result<serde_json::Value>| match r {
            Ok(v) => format!("ok {v}"),
            Err(e) => format!("err {e}"),
        };
        let mut all = vec![show(run(&[bytes], id))];
        let singles: Vec<&[u8]> = bytes.chunks(1).collect();
        all.push(show(run(&singles, id)));
        for at in 0..=bytes.len() {
            all.push(show(run(&[&bytes[..at], &bytes[at..]], id)));
        }
        all
    }

    #[test]
    fn decoder_matches_the_buffered_decoder_on_every_existing_case() {
        let progress = r#"data: {"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":7,"progress":1}}"#;
        let ping = r#"data: {"jsonrpc":"2.0","id":7,"method":"ping"}"#;
        let other = r#"data: {"jsonrpc":"2.0","id":3,"result":{}}"#;
        let err = r#"data: {"jsonrpc":"2.0","id":7,"error":{"code":-1,"message":"bad"}}"#;
        let null_err =
            r#"data: {"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#;
        let null_ok = r#"data: {"jsonrpc":"2.0","id":null,"result":{}}"#;
        let cases: Vec<(String, u64, Option<&str>)> = vec![
            (sse(&[RESP_7]), 7, None),
            (sse(&[progress, RESP_7]), 7, None),
            (sse(&[ping, RESP_7]), 7, None),
            (sse(&[other, RESP_7]), 7, None),
            (sse(&[other, RESP_7]), 3, None),
            (sse(&[RESP_7]), 8, Some("ended without a JSON-RPC response")),
            (sse(&[err]), 7, None),
            ("data: {\"jsonrpc\":\"2.0\",\ndata: \"id\":7,\"result\":{\"a\":1}}\n\n".into(), 7, None),
            ("data: {\"jsonrpc\":\"2.0\",\r\ndata: \"id\":7,\"result\":{\"a\":1}}\r\n\r\n".into(), 7, None),
            (RESP_7.to_string(), 7, None),
            ("event: ping\n\n".into(), 1, Some("ended without a JSON-RPC response")),
            ("data: not-json-at-all\n\n".into(), 1, Some("malformed SSE data line")),
            (format!("id: 0\ndata:\n\n{RESP_7}\n\n"), 7, None),
            (format!("id: 0\ndata: \n\n{RESP_7}\n\n"), 7, None),
            (format!("id: 0\ndata\n\n{RESP_7}\n\n"), 7, None),
            (format!("{RESP_7}\r\r"), 7, None),
            ("data\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n".into(), 7, None),
            (
                "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\r\rdata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"x\":1}}\r\r".into(),
                7,
                None,
            ),
            (sse(&[null_err]), 7, None),
            (sse(&[null_ok]), 7, Some("ended without a JSON-RPC response")),
        ];
        for (body, id, want_err) in cases {
            let all = outcomes(&body, id);
            for o in &all {
                assert_eq!(o, &all[0], "split dependence on {body:?}");
            }
            match want_err {
                Some(text) => assert!(
                    all[0].starts_with("err ") && all[0].contains(text),
                    "{body:?}: {}",
                    all[0]
                ),
                None => assert!(all[0].starts_with("ok "), "{body:?}: {}", all[0]),
            }
        }
    }

    #[test]
    fn decoder_handles_crlf_split_across_chunks() {
        let body = format!("{RESP_7}\r\n\r\n");
        let at = body.find("\r\n").unwrap() + 1; // between CR and LF
        let mut d = SseDecoder::new(7);
        assert!(d.feed(&body.as_bytes()[..at]).unwrap().is_empty());
        assert!(
            d.feed(&body.as_bytes()[at..at + 3]).unwrap().len() == 1,
            "event ends at the CRLF CRLF"
        );
        assert_eq!(d.finish().unwrap()["id"], 7);
        // A lone CR then a data line is not swallowed with the next character.
        let two = "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\r\r";
        let mut d = SseDecoder::new(7);
        d.feed(two.as_bytes()).unwrap();
        let rest = format!("{RESP_7}\n\n");
        let msgs = d.feed(rest.as_bytes()).unwrap();
        assert!(matches!(msgs.as_slice(), [SseMessage::Answer(v)] if v["id"] == 7));
    }

    /// A `notifications/progress` for token 7 whose message is `pad` bytes long.
    fn progress_event(pad: usize) -> String {
        format!(
            "data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"progressToken\":7,\"progress\":1,\"message\":\"{}\"}}}}\n\n",
            "x".repeat(pad)
        )
    }

    #[test]
    fn decoder_counts_other_notification_bytes_against_the_cap() {
        let note = format!(
            "data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{{\"data\":\"{}\"}}}}\n\n",
            "x".repeat(900)
        );
        let mut body = ResponseBody::new("cap", 7, true, false);
        let mut sent = 0usize;
        let err = loop {
            match body.push(note.as_bytes()) {
                Ok(msgs) => {
                    assert!(msgs.is_empty());
                    sent += note.len();
                    assert!(sent <= MAX_RESPONSE_BYTES, "cap not enforced");
                }
                Err(e) => break e,
            }
        };
        assert!(
            err.to_string()
                .contains(&format!("exceeded {MAX_RESPONSE_BYTES} bytes")),
            "{err}"
        );
        // Exactly the cap is fine, one byte more is not.
        let mut body = ResponseBody::new("cap", 7, true, false);
        body.push(&vec![b':'; MAX_RESPONSE_BYTES])
            .expect("exactly the cap");
        assert!(body.push(b":").is_err());
    }

    #[test]
    fn progress_notifications_do_not_count_against_the_response_cap() {
        let note = progress_event(900);
        let mut body = ResponseBody::new("cap", 7, true, false);
        let mut fed = 0usize;
        while fed <= MAX_RESPONSE_BYTES + 200_000 {
            body.push(note.as_bytes())
                .expect("progress is not counted against the cap");
            fed += note.len();
        }
        body.push(format!("{RESP_7}\n\n").as_bytes()).unwrap();
        assert!(matches!(body.finish().unwrap(), Body::Sse(v) if v["id"] == 7));
    }

    #[test]
    fn progress_beyond_its_own_budget_is_ignored_and_never_fails_the_call() {
        let note = progress_event(900);
        let mut body = ResponseBody::new("cap", 7, true, false);
        let mut fed = 0usize;
        let mut late = Vec::new();
        while fed <= 4 * 1024 * 1024 + 100_000 {
            let msgs = body.push(note.as_bytes()).expect("never fails the call");
            if fed > 4 * 1024 * 1024 {
                late.extend(msgs);
            }
            fed += note.len();
        }
        assert!(!late.is_empty());
        assert!(
            late.iter()
                .all(|m| !matches!(m, SseMessage::Progress { .. })),
            "past the budget no progress is relayed"
        );
        body.push(format!("{RESP_7}\n\n").as_bytes()).unwrap();
        assert!(body.finish().is_ok());
    }

    #[test]
    fn ignored_progress_has_the_progress_budget_too_and_the_decoder_stops_at_the_answer() {
        // A malformed notification is progress bytes, not response bytes.
        let bad = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n";
        let mut body = ResponseBody::new("cap", 7, true, false);
        for _ in 0..(MAX_RESPONSE_BYTES / bad.len() + 10) {
            let msgs = body
                .push(bad.as_bytes())
                .expect("not counted against the cap");
            assert!(matches!(
                msgs.as_slice(),
                [SseMessage::IgnoredProgress { .. }]
            ));
        }
        assert!(!body.answered());
        let msgs = body.push(format!("{RESP_7}\n\n").as_bytes()).unwrap();
        assert!(matches!(msgs.as_slice(), [SseMessage::Answer(_)]));
        assert!(body.answered());
    }

    #[test]
    fn a_null_progress_message_is_an_absent_one() {
        let ev = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":7,\"progress\":2,\"message\":null}}\n\n";
        let mut d = SseDecoder::new(7);
        let msgs = d.feed(ev.as_bytes()).unwrap();
        assert!(
            matches!(msgs.as_slice(), [SseMessage::Progress { progress, message: None, .. }] if *progress == 2.0),
            "{msgs:?}"
        );
    }

    #[test]
    fn decoder_ignores_other_tokens_and_malformed_progress() {
        let note = |params: &str| {
            format!("data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{params}}}\n\n")
        };
        for params in [
            r#"{"progressToken":8,"progress":1}"#,
            r#"{"progressToken":"7","progress":1}"#,
            r#"{"progressToken":7,"progress":"1"}"#,
            r#"{"progressToken":7}"#,
            r#"{"progressToken":7,"progress":1,"message":5}"#,
            r#"{"progress":1}"#,
            r#"7"#,
        ] {
            let mut d = SseDecoder::new(7);
            let text = note(params);
            assert_eq!(
                d.feed(text.as_bytes()).unwrap(),
                vec![SseMessage::IgnoredProgress { bytes: text.len() }],
                "{params}: ignored, never failing, and reported so it is counted"
            );
        }
        let mut d = SseDecoder::new(7);
        let text = note(r#"{"progressToken":7,"progress":2,"total":4,"message":"half"}"#);
        let msgs = d.feed(text.as_bytes()).unwrap();
        assert_eq!(
            msgs,
            vec![SseMessage::Progress {
                progress: 2.0,
                total: Some(4.0),
                message: Some("half".into()),
                bytes: text.len()
            }]
        );
    }

    #[test]
    fn decoder_fails_on_a_non_json_data_line_as_before() {
        let mut d = SseDecoder::new(7);
        let err = d.feed(b"data: nope\n\n").expect_err("not JSON");
        assert!(err.to_string().contains("malformed SSE data line"));
        let mut body = ResponseBody::new("cap", 7, true, false);
        let err = body.push(b"data: nope\n\n").expect_err("not JSON");
        assert!(err.to_string().contains("malformed SSE data line"), "{err}");
    }

    #[test]
    fn decoder_rejects_invalid_utf8_split_across_chunks() {
        let body =
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"t\":\"h\u{e9}llo \u{1f600}\"}}\n\n"
                .as_bytes();
        let at = body.iter().position(|b| *b == 0xc3).unwrap() + 1; // inside the two-byte character
        let v = run(&[&body[..at], &body[at..]], 7).expect("split character accepted");
        assert_eq!(v["result"]["t"], "h\u{e9}llo \u{1f600}");
        let singles: Vec<&[u8]> = body.chunks(1).collect();
        assert!(run(&singles, 7).is_ok());
        // Truly invalid bytes fail, with the buffered path's text.
        let mut r = ResponseBody::new("cap", 7, true, false);
        let err = r.push(b"data: \xff\n\n").expect_err("invalid");
        assert!(
            err.to_string()
                .contains("capability response from cap was not valid UTF-8"),
            "{err}"
        );
        // A body ending inside a character fails too.
        let mut r = ResponseBody::new("cap", 7, true, false);
        r.push(&body[..at]).unwrap();
        assert!(r
            .finish()
            .err()
            .unwrap()
            .to_string()
            .contains("not valid UTF-8"));
        // Same text as a plain body.
        let mut p = ResponseBody::new("cap", 7, false, true);
        p.push(b"\xff").unwrap();
        assert!(p
            .finish()
            .err()
            .unwrap()
            .to_string()
            .contains("capability response from cap was not valid UTF-8"));
    }

    #[test]
    fn answer_ends_the_parse_but_later_bytes_still_count() {
        let mut body = ResponseBody::new("cap", 7, true, false);
        let first = format!("{RESP_7}\n\n");
        let msgs = body.push(first.as_bytes()).unwrap();
        assert!(matches!(msgs.as_slice(), [SseMessage::Answer(_)]));
        // Garbage after the answer is not parsed...
        assert!(body.push(b"data: not-json\n\n").unwrap().is_empty());
        // ...but is counted against the cap,
        let err = body
            .push(&vec![b'x'; MAX_RESPONSE_BYTES])
            .expect_err("counted");
        assert!(err.to_string().contains("exceeded"));
        // ...and is UTF-8 checked.
        let mut body = ResponseBody::new("cap", 7, true, false);
        body.push(first.as_bytes()).unwrap();
        assert!(body
            .push(b"\xff")
            .unwrap_err()
            .to_string()
            .contains("not valid UTF-8"));
        // A later answer does not replace the first.
        let mut d = SseDecoder::new(7);
        d.feed(first.as_bytes()).unwrap();
        d.feed(b"data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"late\":1}}\n\n")
            .unwrap();
        assert_eq!(
            d.finish().unwrap()["result"]["tools"],
            serde_json::json!([])
        );
    }

    #[test]
    fn mode_is_decided_on_the_first_non_blank_bytes() {
        // A body whose first bytes are blank or a partial `data:` is held until it can be decided.
        let whole = format!("\n \n{RESP_7}\n\n");
        let mut r = ResponseBody::new("cap", 7, false, false);
        assert!(r.push(b"\n  da").unwrap().is_empty());
        let mut r = ResponseBody::new("cap", 7, false, false);
        let sse_body = whole.as_bytes();
        let mut msgs = Vec::new();
        for c in sse_body.chunks(2) {
            msgs.extend(r.push(c).unwrap());
        }
        assert!(matches!(msgs.as_slice(), [SseMessage::Answer(_)]));
        assert!(matches!(r.finish().unwrap(), Body::Sse(_)));
        // A plain JSON body stays plain.
        let mut r = ResponseBody::new("cap", 7, false, false);
        r.push(b"  {\"id\":7,\"result\":{}}").unwrap();
        assert!(matches!(r.finish().unwrap(), Body::Plain(t) if t.contains("result")));
    }
}
