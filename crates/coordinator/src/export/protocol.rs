//! The coordinator side of the `kubeclaw-exec out` wire protocol: the spec lines it writes and the answers it reads.
//! Nothing here trusts the pod. The executor already refuses bad names, but the files are written by untrusted code in a
//! sandbox that could run a different binary, so every path in an answer is checked again before it is used.

use serde_json::Value;
use std::time::Duration;

/// The most bytes of a JSON answer (`list`, `clear`, `remove`) the coordinator reads. The executor lists at most 1000
/// entries of at most 1024 bytes each; a name that JSON-escapes every byte, or whose invalid bytes are shown as U+FFFD,
/// is at most three times its length, so a worst-case list is about 3.2 MiB.
pub const OUT_JSON_CAP: usize = 4 * 1024 * 1024;
/// The deadline of one JSON operation.
pub const OUT_OP_DEADLINE: Duration = Duration::from_secs(30);
/// How long a file read may go without a byte before it is abandoned.
pub const OUT_READ_IDLE: Duration = Duration::from_secs(30);

const MAX_ENTRIES: usize = 1000;
const MAX_PATH: usize = 1024;

/// One regular file the executor listed, with the identity `read` and `remove` must still find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub path: String,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    pub mtime_ns: i128,
}

/// Why the executor (or the coordinator's re-check) will not export an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    NotRegular,
    BadName,
    TooDeep,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::NotRegular => "not_regular",
            Why::BadName => "bad_name",
            Why::TooDeep => "too_deep",
        }
    }
}

/// The answer of `list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub files: Vec<Listed>,
    pub refused: Vec<(String, Why)>,
    pub more: bool,
}

/// A failed out operation, as the executor reports it or as its answer failed to parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutError {
    /// `/work/out` is a symlink or not a directory.
    NotDirectory,
    /// An entry is on another mount.
    CrossMount,
    /// An entry could not be removed.
    ClearFailed,
    /// The kernel or its seccomp profile does not allow `openat2`; the executor refuses rather than fall back to path strings.
    Unsupported,
    /// Not an answer of the protocol.
    Malformed,
}

impl std::fmt::Display for OutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OutError::NotDirectory => "/work/out is not a directory",
            OutError::CrossMount => "an entry of /work/out is on another mount",
            OutError::ClearFailed => "an entry of /work/out could not be removed",
            OutError::Unsupported => "the sandbox does not allow openat2",
            OutError::Malformed => "the executor's answer is malformed",
        })
    }
}

impl std::error::Error for OutError {}

fn line(v: Value) -> Vec<u8> {
    serde_json::to_vec(&v).expect("a JSON value serialises")
}

/// `{"v":1,"op":"clear"}`.
pub fn clear_spec() -> Vec<u8> {
    line(serde_json::json!({"v":1,"op":"clear"}))
}

/// `{"v":1,"op":"list"}`.
pub fn list_spec() -> Vec<u8> {
    line(serde_json::json!({"v":1,"op":"list"}))
}

/// The `read` spec: the path and the identity the executor must find again.
pub fn read_spec(f: &Listed) -> Vec<u8> {
    line(serde_json::json!({"v":1,"op":"read","path":f.path,"size":f.size,"dev":f.dev,"ino":f.ino}))
}

/// The `remove` spec: the identity includes the modification time, so a rewritten file is kept.
pub fn remove_spec(f: &Listed) -> Vec<u8> {
    // `serde_json::Value` has no 128-bit integers, so the number is written by hand; the path is a JSON string.
    let path = serde_json::to_string(&f.path).expect("a string serialises");
    format!(
        r#"{{"v":1,"op":"remove","path":{path},"size":{},"dev":{},"ino":{},"mtime_ns":{}}}"#,
        f.size, f.dev, f.ino, f.mtime_ns
    )
    .into_bytes()
}

fn parse(bytes: &[u8]) -> Result<Value, OutError> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| OutError::Malformed)?;
    if v["v"] != 1 {
        return Err(OutError::Malformed);
    }
    match v["error"].as_str() {
        None if v.get("error").is_none() => Ok(v),
        Some("out_not_directory") => Err(OutError::NotDirectory),
        Some("out_cross_mount") => Err(OutError::CrossMount),
        Some("clear_failed") => Err(OutError::ClearFailed),
        Some("unsupported") => Err(OutError::Unsupported),
        _ => Err(OutError::Malformed),
    }
}

/// `{"v":1,"cleared":N}`.
pub fn parse_cleared(bytes: &[u8]) -> Result<u64, OutError> {
    parse(bytes)?["cleared"].as_u64().ok_or(OutError::Malformed)
}

/// `{"v":1,"removed":true|false}`.
pub fn parse_removed(bytes: &[u8]) -> Result<bool, OutError> {
    parse(bytes)?["removed"]
        .as_bool()
        .ok_or(OutError::Malformed)
}

/// Characters that can make a name read differently from what it is: control characters plus the Unicode format (Cf) and
/// line/paragraph separator (Zl, Zp) characters. At least as strict as the executor's table (`crates/exec/src/out.rs`); a test
/// pins every codepoint of that table. U+0890 and U+0891 are Cf characters the executor's table lacks.
fn spoofing(c: char) -> bool {
    c.is_control()
        || matches!(c as u32,
            0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2 | 0x180e
            | 0x200b..=0x200f | 0x2028..=0x202e | 0x2060..=0x206f | 0xfeff
            | 0xfff9..=0xfffb | 0x110bd | 0x110cd | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f)
}

const MAX_COMPONENT: usize = 255;
const MAX_DEPTH: usize = 8;

/// A path the executor's walk could have produced and the coordinator is willing to pass back to it: no empty, `.` or `..`
/// component, not absolute, no spoofing character or NUL, components at most 255 bytes, at most 8 of them, at most 1024 bytes.
fn path_check(path: &str) -> Result<(), Why> {
    if path.is_empty() || path.len() > MAX_PATH || path.chars().any(spoofing) {
        return Err(Why::BadName);
    }
    let mut depth = 0;
    for c in path.split('/') {
        if c.is_empty() || c == "." || c == ".." || c.len() > MAX_COMPONENT {
            return Err(Why::BadName);
        }
        depth += 1;
    }
    if depth > MAX_DEPTH {
        return Err(Why::TooDeep);
    }
    Ok(())
}

/// A refused entry's path as it may be shown: spoofing characters replaced.
fn shown(path: &str) -> String {
    path.chars()
        .map(|c| if spoofing(c) { '\u{fffd}' } else { c })
        .collect()
}

fn listed_of(f: &Value) -> Option<Listed> {
    Some(Listed {
        path: f["path"].as_str()?.to_string(),
        size: f["size"].as_u64()?,
        dev: f["dev"].as_u64()?,
        ino: f["ino"].as_u64()?,
        mtime_ns: i128::from(f["mtime_ns"].as_i64()?),
    })
}

/// The answer of `list`. A file whose path fails the re-check moves to `refused` as `BadName`.
pub fn parse_listing(bytes: &[u8]) -> Result<Listing, OutError> {
    let v = parse(bytes)?;
    let (files, refused) = (v["files"].as_array(), v["refused"].as_array());
    let (Some(files), Some(refused), Some(more)) = (files, refused, v["more"].as_bool()) else {
        return Err(OutError::Malformed);
    };
    if files.len() + refused.len() > MAX_ENTRIES {
        return Err(OutError::Malformed);
    }
    let mut out = Listing {
        files: Vec::new(),
        refused: Vec::new(),
        more,
    };
    for f in files {
        let l = listed_of(f).ok_or(OutError::Malformed)?;
        match path_check(&l.path) {
            Ok(()) => out.files.push(l),
            Err(why) => out.refused.push((shown(&l.path), why)),
        }
    }
    for r in refused {
        let path = r["path"].as_str().ok_or(OutError::Malformed)?;
        let why = match r["why"].as_str() {
            Some("not_regular") => Why::NotRegular,
            Some("bad_name") => Why::BadName,
            Some("too_deep") => Why::TooDeep,
            _ => return Err(OutError::Malformed),
        };
        out.refused.push((shown(path), why));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::ops::Add;

    fn file() -> Listed {
        Listed {
            path: "a b/\u{e9}\"%.bin".into(),
            size: 12,
            dev: 3,
            ino: 99,
            mtime_ns: 1_700_000_000_123_456_789,
        }
    }

    #[test]
    fn specs_are_one_line_and_carry_identity() {
        let f = file();
        for s in [clear_spec(), list_spec(), read_spec(&f), remove_spec(&f)] {
            assert!(!s.contains(&b'\n'));
            assert!(serde_json::from_slice::<Value>(&s).is_ok());
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&clear_spec()).unwrap(),
            json!({"v":1,"op":"clear"})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&list_spec()).unwrap(),
            json!({"v":1,"op":"list"})
        );
        let r: Value = serde_json::from_slice(&read_spec(&f)).unwrap();
        assert_eq!(
            r,
            json!({"v":1,"op":"read","path":f.path,"size":12,"dev":3,"ino":99})
        );
        let m: Value = serde_json::from_slice(&remove_spec(&f)).unwrap();
        assert_eq!(
            m,
            json!({"v":1,"op":"remove","path":f.path,"size":12,"dev":3,"ino":99,"mtime_ns":1_700_000_000_123_456_789i64})
        );
        // A newline in a name cannot break the line: it is escaped.
        let nl = Listed {
            path: "a\nb".into(),
            ..file()
        };
        assert!(!read_spec(&nl).contains(&b'\n') && !remove_spec(&nl).contains(&b'\n'));
    }

    #[test]
    fn parse_listing_accepts_the_executor_shape_and_rechecks_paths() {
        let answer = json!({"v":1,"files":[
            {"path":"a/b.bin","size":5,"dev":1,"ino":2,"mtime_ns":-7},
            {"path":"../x","size":1,"dev":1,"ino":3,"mtime_ns":1},
            {"path":"/x","size":1,"dev":1,"ino":4,"mtime_ns":1},
            {"path":"a\u{7}","size":1,"dev":1,"ino":5,"mtime_ns":1},
            {"path":"a//b","size":1,"dev":1,"ino":6,"mtime_ns":1}
        ],"refused":[{"path":"l","why":"not_regular"},{"path":"deep/x","why":"too_deep"},{"path":"b\u{1}","why":"bad_name"}],"more":true});
        let l = parse_listing(answer.to_string().as_bytes()).unwrap();
        assert_eq!(
            l.files,
            vec![Listed {
                path: "a/b.bin".into(),
                size: 5,
                dev: 1,
                ino: 2,
                mtime_ns: -7
            }]
        );
        assert!(l.more);
        assert_eq!(l.refused.len(), 7);
        assert_eq!(l.refused[0], ("../x".to_string(), Why::BadName));
        assert_eq!(l.refused[2], ("a\u{fffd}".to_string(), Why::BadName));
        assert_eq!(l.refused[4], ("l".to_string(), Why::NotRegular));
        assert_eq!(l.refused[5], ("deep/x".to_string(), Why::TooDeep));
        assert_eq!(l.refused[6], ("b\u{fffd}".to_string(), Why::BadName));
        let empty = parse_listing(br#"{"v":1,"files":[],"refused":[],"more":false}"#).unwrap();
        assert_eq!(
            empty,
            Listing {
                files: vec![],
                refused: vec![],
                more: false
            }
        );
        // Shape errors.
        for bad in [
            &br#"{"v":1,"files":[{"path":"a"}],"refused":[],"more":false}"#[..],
            br#"{"v":2,"files":[],"refused":[],"more":false}"#,
            br#"{"v":1,"files":[],"refused":[{"path":"a","why":"odd"}],"more":false}"#,
            b"\xff\xfe",
            br#"{"v":1,"files":[]}"#,
        ] {
            assert_eq!(
                parse_listing(bad),
                Err(OutError::Malformed),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        // More entries than the executor ever prints.
        let many: Vec<Value> = (0..1001)
            .map(|i| json!({"path":format!("f{i}"),"size":1,"dev":1,"ino":i,"mtime_ns":1}))
            .collect();
        assert_eq!(
            parse_listing(
                json!({"v":1,"files":many,"refused":[],"more":false})
                    .to_string()
                    .as_bytes()
            ),
            Err(OutError::Malformed)
        );
    }

    #[test]
    fn the_recheck_is_as_strict_as_the_executor() {
        // Every codepoint the executor refuses is refused here (the executor source is the other table).
        let src =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../exec/src/out.rs"))
                .unwrap();
        let start = src.find("fn spoofing(c: char) -> bool {").unwrap();
        let body = &src[start..src[start..].find("\n}\n").unwrap() + start];
        let mut checked = 0;
        for tok in body
            .split(|c: char| !(c.is_ascii_hexdigit() || matches!(c, 'x' | '.' | '=')))
            .filter(|t| t.starts_with("0x"))
        {
            let (lo, hi) = tok.split_once("..=").unwrap_or((tok, tok));
            let n = |t: &str| u32::from_str_radix(t.trim_start_matches("0x"), 16).unwrap();
            for cp in n(lo)..=n(hi) {
                let c = char::from_u32(cp).unwrap();
                assert!(spoofing(c), "U+{cp:04X}");
                assert_eq!(
                    path_check(&format!("a{c}b")),
                    Err(Why::BadName),
                    "U+{cp:04X}"
                );
                checked += 1;
            }
        }
        assert!(checked > 100, "the executor table was read ({checked})");
        for cp in [0x890, 0x891, 0x202e, 0x7f, 0] {
            assert!(spoofing(char::from_u32(cp).unwrap()), "U+{cp:04X}");
        }
        assert!(!spoofing('a') && !spoofing('\u{e9}') && !spoofing(' '));
    }

    #[test]
    fn the_recheck_bounds_components_and_depth() {
        assert_eq!(path_check(&"a/".repeat(7).add("a")), Ok(()));
        assert_eq!(path_check(&"a/".repeat(8).add("a")), Err(Why::TooDeep));
        assert_eq!(path_check(&"x".repeat(255)), Ok(()));
        assert_eq!(path_check(&"x".repeat(256)), Err(Why::BadName));
        assert_eq!(path_check(&"é".repeat(128)), Err(Why::BadName), "256 bytes");
        assert_eq!(
            path_check(&"x/".repeat(600)),
            Err(Why::BadName),
            "over 1024 bytes"
        );
        let l = parse_listing(
            json!({"v":1,"files":[
            {"path":"a\u{202e}txt.exe","size":1,"dev":1,"ino":1,"mtime_ns":1},
            {"path":"a/b/c/d/e/f/g/h/i","size":1,"dev":1,"ino":2,"mtime_ns":1}
        ],"refused":[],"more":false})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        assert!(l.files.is_empty());
        assert_eq!(
            l.refused,
            vec![
                ("a\u{fffd}txt.exe".to_string(), Why::BadName),
                ("a/b/c/d/e/f/g/h/i".to_string(), Why::TooDeep)
            ]
        );
    }

    #[test]
    fn every_error_code_maps() {
        for (code, want) in [
            ("out_not_directory", OutError::NotDirectory),
            ("out_cross_mount", OutError::CrossMount),
            ("clear_failed", OutError::ClearFailed),
            ("unsupported", OutError::Unsupported),
            ("bad_spec", OutError::Malformed),
            ("who_knows", OutError::Malformed),
        ] {
            let a = format!(r#"{{"v":1,"error":"{code}"}}"#);
            assert_eq!(parse_cleared(a.as_bytes()), Err(want), "{code}");
            assert_eq!(parse_listing(a.as_bytes()), Err(want), "{code}");
            assert_eq!(parse_removed(a.as_bytes()), Err(want), "{code}");
        }
        assert_eq!(parse_cleared(b"garbage"), Err(OutError::Malformed));
        assert_eq!(parse_cleared(br#"{"v":1,"cleared":3}"#), Ok(3));
        assert_eq!(parse_cleared(br#"{"v":1,"cleared":3}"#.as_slice()), Ok(3));
        assert_eq!(parse_removed(b"{\"v\":1,\"removed\":false}\n"), Ok(false));
        assert_eq!(
            parse_removed(br#"{"v":1,"removed":"yes"}"#),
            Err(OutError::Malformed)
        );
        assert_eq!(
            parse_cleared(br#"{"v":1,"error":null}"#),
            Err(OutError::Malformed)
        );
    }

    #[test]
    fn a_worst_case_listing_fits_the_cap() {
        // 1000 names of 1000 bytes that are all escaped quotes: the answer doubles them.
        let name = "\"".repeat(1000);
        let files: Vec<Value> = (0..1000).map(|i| json!({"path":name,"size":u64::MAX,"dev":u64::MAX,"ino":u64::MAX - i,"mtime_ns":i64::MIN})).collect();
        let n = json!({"v":1,"files":files,"refused":[],"more":true})
            .to_string()
            .len();
        assert!(n < OUT_JSON_CAP, "{n}");
    }
}
