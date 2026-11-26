//! Output capture and result shaping. Pure; no process handling.

use serde_json::{json, Value};

pub const TAIL_BYTES: usize = 16 * 1024;
pub const LINE_MAX: usize = 4 * 1024 * 1024;
const LOSSY_NOTE: &str = "(output contained bytes that are not UTF-8; they were replaced)";

/// Bounded capture: the first `head_cap` bytes, the last `tail_cap` bytes, and a count of the rest.
pub struct Capture {
    head_cap: usize,
    tail_cap: usize,
    pub parts: Parts,
}

#[derive(Default, Clone)]
pub struct Parts {
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
    pub omitted: u64,
}

impl Capture {
    /// Keep at most `max` bytes in total (head + tail), the tail being at most `TAIL_BYTES`.
    pub fn new(max: u64) -> Capture {
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        let tail_cap = max.min(TAIL_BYTES);
        Capture {
            head_cap: max - tail_cap,
            tail_cap,
            parts: Parts::default(),
        }
    }

    /// Tail-only capture (stderr).
    pub fn tail_only(n: usize) -> Capture {
        Capture {
            head_cap: 0,
            tail_cap: n,
            parts: Parts::default(),
        }
    }

    pub fn push(&mut self, mut data: &[u8]) {
        let p = &mut self.parts;
        if p.head.len() < self.head_cap {
            let n = (self.head_cap - p.head.len()).min(data.len());
            p.head.extend_from_slice(&data[..n]);
            data = &data[n..];
        }
        if data.is_empty() {
            return;
        }
        if data.len() > self.tail_cap {
            let skip = data.len() - self.tail_cap;
            p.omitted += (skip + p.tail.len()) as u64;
            p.tail.clear();
            data = &data[skip..];
        }
        p.tail.extend_from_slice(data);
        if p.tail.len() > self.tail_cap {
            let excess = p.tail.len() - self.tail_cap;
            p.tail.drain(..excess);
            p.omitted += excess as u64;
        }
    }
}

impl Parts {
    /// Drop `cut` bytes from the end of the head (making a head/tail split first if all output is in the head).
    fn shrink_head(&mut self, cut: usize) {
        if self.omitted == 0 && self.tail.is_empty() && self.head.len() > TAIL_BYTES {
            self.tail = self.head.split_off(self.head.len() - TAIL_BYTES);
        }
        if self.head.is_empty() {
            let n = cut.min(self.tail.len());
            self.tail.drain(..n);
            self.omitted += n as u64;
            return;
        }
        let n = cut.min(self.head.len());
        self.head.truncate(self.head.len() - n);
        self.omitted += n as u64;
    }

    /// Lossy UTF-8 text with a marker where the middle was dropped. Second value: replacement happened.
    fn text(&self) -> (String, bool) {
        if self.omitted == 0 {
            let mut all = self.head.clone();
            all.extend_from_slice(&self.tail);
            let s = String::from_utf8_lossy(&all);
            return (s.to_string(), matches!(s, std::borrow::Cow::Owned(_)));
        }
        // Cut points must not split a character: back the head off, skip the tail's continuation bytes.
        let mut head: &[u8] = &self.head;
        if let Err(e) = std::str::from_utf8(head) {
            if e.error_len().is_none() {
                head = &head[..e.valid_up_to()];
            }
        }
        let skip = self
            .tail
            .iter()
            .take(3)
            .take_while(|b| (**b & 0xC0) == 0x80)
            .count();
        let tail = &self.tail[skip..];
        let omitted = self.omitted + (self.head.len() - head.len()) as u64 + skip as u64;
        let (h, hl) = lossy(head);
        let (t, tl) = lossy(tail);
        (
            format!(
                "{h}{}... [{omitted} bytes omitted] ...\n{t}",
                if h.is_empty() { "" } else { "\n" }
            ),
            hl || tl,
        )
    }
}

fn lossy(b: &[u8]) -> (String, bool) {
    let s = String::from_utf8_lossy(b);
    let owned = matches!(s, std::borrow::Cow::Owned(_));
    (s.into_owned(), owned)
}

pub struct Outcome {
    pub exit_code: Option<i32>,
    pub signal: Option<&'static str>,
    pub timed_out: bool,
    pub timeout_ms: u64,
    pub duration_ms: u64,
}

fn finish(text: String, is_error: bool, meta: Option<Value>) -> String {
    let mut v = json!({"content":[{"type":"text","text":text}],"isError":is_error});
    if let Some(m) = meta {
        v["_meta"] = json!({"kubeclaw/exec": m});
    }
    v.to_string()
}

/// An `isError` result for a spec this executor cannot run.
pub fn version_mismatch(v: &str) -> String {
    error_result(format!(
        "the executor in the install image does not understand spec v{v} (coordinator and install image versions differ)"
    ))
}

/// A termination signal arrived before anything was started.
pub fn cancelled() -> String {
    error_result("cancelled before start".into())
}

fn error_result(text: String) -> String {
    let meta = json!({"exit_code":null,"signal":null,"timed_out":false,"stdout_truncated":false,"duration_ms":0});
    finish(text, true, Some(meta))
}

pub fn spawn_failure(argv0: &str, err: &str, duration_ms: u64) -> String {
    let meta = json!({"exit_code":null,"signal":null,"timed_out":false,"stdout_truncated":false,"duration_ms":duration_ms});
    finish(format!("could not start {argv0}: {err}"), true, Some(meta))
}

fn stderr_tail(p: &Parts) -> String {
    let mut all = p.head.clone();
    all.extend_from_slice(&p.tail);
    let mut s: &[u8] = &all;
    if p.omitted > 0 {
        // The start is a cut: drop the partial line (if there is a later line) or partial character.
        if let Some(i) = s.iter().position(|&b| b == b'\n') {
            if i + 1 < s.len() {
                s = &s[i + 1..];
            }
        } else {
            let skip = s
                .iter()
                .take(3)
                .take_while(|b| (**b & 0xC0) == 0x80)
                .count();
            s = &s[skip..];
        }
    }
    String::from_utf8_lossy(s).into_owned()
}

/// The result line. Measured; shrinks the stdout head until the encoded line is at most `LINE_MAX`.
pub fn result_line(o: &Outcome, mut out: Parts, err: &Parts) -> String {
    let stderr = stderr_tail(err);
    let ok = o.exit_code == Some(0) && !o.timed_out;
    // The encoded line is never shorter than the raw text, so keeping more raw bytes than the line bound
    // is pointless (and the shrink loop would copy megabytes per round).
    let kept = out.head.len() + out.tail.len();
    if kept > LINE_MAX {
        out.shrink_head(kept - LINE_MAX);
    }
    loop {
        let (stdout, lossy) = out.text();
        let mut text = String::new();
        if !ok {
            text.push_str(&if o.timed_out {
                format!("timed out after {} s", o.timeout_ms as f64 / 1000.0)
            } else if let Some(s) = o.signal {
                format!("killed by signal {s}")
            } else {
                match o.exit_code {
                    Some(c) => format!("exit {c}"),
                    None => "exited with unknown status".to_string(),
                }
            });
            if !stdout.is_empty() || lossy {
                text.push('\n');
            }
        }
        text.push_str(&stdout);
        if lossy {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(LOSSY_NOTE);
        }
        if !ok && !stderr.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("--- stderr (last lines) ---\n");
            text.push_str(&stderr);
        }
        let meta = json!({
            "exit_code": o.exit_code, "signal": o.signal, "timed_out": o.timed_out,
            "stdout_truncated": out.omitted > 0, "duration_ms": o.duration_ms,
        });
        let line = finish(text, !ok, Some(meta));
        if line.len() <= LINE_MAX || (out.head.is_empty() && out.tail.is_empty()) {
            return line;
        }
        // Cut the whole excess in encoded terms, converted to raw bytes with this text's own expansion
        // ratio (control characters encode as 6 bytes), then measure again.
        let raw = (out.head.len() + out.tail.len()).max(1);
        let excess = line.len() - LINE_MAX;
        out.shrink_head((excess as u128 * raw as u128 / line.len() as u128) as usize + 16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(code: Option<i32>) -> Outcome {
        Outcome {
            exit_code: code,
            signal: None,
            timed_out: false,
            timeout_ms: 1000,
            duration_ms: 7,
        }
    }
    fn cap(max: u64, data: &[u8]) -> Parts {
        let mut c = Capture::new(max);
        for ch in data.chunks(1000) {
            c.push(ch);
        }
        c.parts
    }
    fn parse(line: &str) -> Value {
        serde_json::from_str(line).unwrap()
    }
    fn text(v: &Value) -> &str {
        v["content"][0]["text"].as_str().unwrap()
    }

    #[test]
    fn success_is_stdout() {
        let v = parse(&result_line(
            &outcome(Some(0)),
            cap(100, b"hello\n"),
            &Parts::default(),
        ));
        assert_eq!(text(&v), "hello\n");
        assert_eq!(v["isError"], false);
        let m = &v["_meta"]["kubeclaw/exec"];
        assert_eq!(m["exit_code"], 0);
        assert!(m["signal"].is_null());
        assert_eq!(m["duration_ms"], 7);
        assert_eq!(m["stdout_truncated"], false);
    }

    #[test]
    fn failure_shapes() {
        let mut e = Capture::tail_only(TAIL_BYTES);
        e.push(b"boom\n");
        let v = parse(&result_line(&outcome(Some(3)), cap(100, b"out"), &e.parts));
        assert_eq!(text(&v), "exit 3\nout\n--- stderr (last lines) ---\nboom\n");
        assert_eq!(v["isError"], true);

        let mut o = outcome(None);
        o.signal = Some("SIGKILL");
        assert_eq!(
            text(&parse(&result_line(
                &o,
                Parts::default(),
                &Parts::default()
            ))),
            "killed by signal SIGKILL"
        );

        let mut o = outcome(None);
        o.timed_out = true;
        o.timeout_ms = 1500;
        let v = parse(&result_line(&o, Parts::default(), &Parts::default()));
        assert_eq!(text(&v), "timed out after 1.5 s");
        assert_eq!(v["_meta"]["kubeclaw/exec"]["timed_out"], true);
    }

    #[test]
    fn truncation_keeps_head_and_tail() {
        let data: Vec<u8> = (0..200_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let p = cap(20_000, &data);
        assert_eq!(p.head.len() + p.tail.len(), 20_000);
        assert_eq!(p.tail.len(), TAIL_BYTES);
        assert_eq!(p.omitted, 180_000);
        let v = parse(&result_line(&outcome(Some(0)), p, &Parts::default()));
        let t = text(&v);
        assert!(t.contains("\n... [180000 bytes omitted] ...\n"));
        assert!(t.starts_with("abc"));
        assert!(t.ends_with(std::str::from_utf8(&data[data.len() - 50..]).unwrap()));
        assert_eq!(v["_meta"]["kubeclaw/exec"]["stdout_truncated"], true);
    }

    #[test]
    fn small_max_and_zero_max() {
        let p = cap(10, b"0123456789abcdef");
        assert_eq!(p.head.len() + p.tail.len(), 10);
        assert_eq!(p.omitted, 6);
        let p = cap(0, b"abc");
        assert_eq!((p.head.len(), p.tail.len(), p.omitted), (0, 0, 3));
    }

    #[test]
    fn lossy_utf8_note() {
        let v = parse(&result_line(
            &outcome(Some(0)),
            cap(100, b"a\xffb"),
            &Parts::default(),
        ));
        assert_eq!(
            text(&v),
            "a\u{fffd}b\n(output contained bytes that are not UTF-8; they were replaced)"
        );
        let v = parse(&result_line(
            &outcome(Some(0)),
            cap(100, "héllo".as_bytes()),
            &Parts::default(),
        ));
        assert_eq!(text(&v), "héllo");
    }

    #[test]
    fn truncation_does_not_split_characters() {
        let data = "é".repeat(30_000);
        let p = cap(20_001, data.as_bytes());
        let v = parse(&result_line(&outcome(Some(0)), p, &Parts::default()));
        assert!(!text(&v).contains('\u{fffd}'));
        assert!(!text(&v).contains("not UTF-8"));
    }

    #[test]
    fn stderr_tail_cut_at_line() {
        let mut e = Capture::tail_only(20);
        e.push(b"first line\nsecond\nthird\n");
        let v = parse(&result_line(&outcome(Some(1)), Parts::default(), &e.parts));
        assert_eq!(
            text(&v),
            "exit 1\n--- stderr (last lines) ---\nsecond\nthird\n"
        );
    }

    #[test]
    fn encoded_line_is_bounded_with_control_characters() {
        // 8 MiB of control bytes encode as \u00XX (6x) or \n (2x); keep far more than fits.
        let data = vec![0x01u8; 8 * 1024 * 1024];
        let p = cap(8 * 1024 * 1024, &data);
        let line = result_line(&outcome(Some(0)), p, &Parts::default());
        assert!(line.len() <= LINE_MAX, "{}", line.len());
        assert!(
            line.len() > LINE_MAX - 64 * 1024,
            "shrunk too far: {}",
            line.len()
        );
        let v = parse(&line);
        assert_eq!(v["_meta"]["kubeclaw/exec"]["stdout_truncated"], true);
        assert!(text(&v).contains("bytes omitted"));
    }

    #[test]
    fn untruncated_but_too_big_still_bounded() {
        let data = vec![0x02u8; 1_000_000];
        let line = result_line(&outcome(Some(0)), cap(2_000_000, &data), &Parts::default());
        assert!(line.len() <= LINE_MAX);
        assert_eq!(
            parse(&line)["_meta"]["kubeclaw/exec"]["stdout_truncated"],
            true
        );
    }

    #[test]
    fn version_mismatch_message() {
        let v = parse(&version_mismatch("7"));
        assert_eq!(v["isError"], true);
        assert_eq!(v["_meta"]["kubeclaw/exec"]["timed_out"], false);
        assert!(v["_meta"]["kubeclaw/exec"]["exit_code"].is_null());
        assert_eq!(
            text(&v),
            "the executor in the install image does not understand spec v7 (coordinator and install image versions differ)"
        );
    }

    #[test]
    fn spawn_failure_message() {
        let v = parse(&spawn_failure("/nope", "No such file or directory", 1));
        assert_eq!(text(&v), "could not start /nope: No such file or directory");
        assert_eq!(v["isError"], true);
    }
}
