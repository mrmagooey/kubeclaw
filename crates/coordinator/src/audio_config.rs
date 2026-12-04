//! Configuration of the built-in speech features: speech-to-text for inbound voice notes no capability covered, and the
//! `kubeclaw/speak` tool. Six environment variables, all optional; an install that sets none behaves exactly as before.
//!
//! Read by the wiring helper rather than `CoordinatorConfig` (whose `from_lookup` is at its fn-length baseline), the way
//! `SecretsConfig` is.

use crate::llm::routing_config::{routable_entry, valid_entry};
use std::ffi::OsString;

pub const STT_UPSTREAM_VAR: &str = "KUBECLAW_STT_UPSTREAM";
pub const STT_MODEL_VAR: &str = "KUBECLAW_STT_MODEL";
pub const TTS_UPSTREAM_VAR: &str = "KUBECLAW_TTS_UPSTREAM";
pub const TTS_MODEL_VAR: &str = "KUBECLAW_TTS_MODEL";
pub const TTS_VOICE_VAR: &str = "KUBECLAW_TTS_VOICE";
pub const STT_TIMEOUT_VAR: &str = "KUBECLAW_STT_TIMEOUT_SECS";

pub const DEFAULT_STT_MODEL: &str = "whisper-1";
/// Overall wall-clock bound on one turn's transcriptions, and on each upstream attempt.
pub const DEFAULT_STT_TIMEOUT_SECS: u64 = 180;
/// The largest accepted `KUBECLAW_STT_TIMEOUT_SECS` (one hour).
pub const MAX_STT_TIMEOUT_SECS: u64 = 3600;
pub const DEFAULT_TTS_MODEL: &str = "tts-1";
pub const DEFAULT_TTS_VOICE: &str = "alloy";
/// The OpenAI-compatible transcription path (appended to `{broker}/{entry}`).
pub const STT_PATH: &str = "/v1/audio/transcriptions";
/// The OpenAI-compatible speech path.
pub const TTS_PATH: &str = "/v1/audio/speech";

/// The speech-to-text upstream: a broker catalog entry and the `model` form field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SttSpec {
    pub entry: String,
    pub model: String,
    pub timeout_secs: u64,
}

/// The text-to-speech upstream: a broker catalog entry, the `model` and the fixed `voice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtsSpec {
    pub entry: String,
    pub model: String,
    pub voice: String,
}

/// Which speech features are on. `None` is off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioConfig {
    pub stt: Option<SttSpec>,
    pub tts: Option<TtsSpec>,
}

/// `^[A-Za-z0-9._:/-]{1,128}$`
fn valid_model(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

/// `^[A-Za-z0-9._-]{1,64}$`
fn valid_voice(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The value of `var`: unset or empty is `None`; a value that is not UTF-8 is an error naming the variable.
fn read(lookup: &dyn Fn(&str) -> Option<OsString>, var: &str) -> anyhow::Result<Option<String>> {
    match lookup(var) {
        None => Ok(None),
        Some(v) if v.is_empty() => Ok(None),
        Some(v) => v
            .into_string()
            .map(Some)
            .map_err(|_| anyhow::anyhow!("{var} is not valid UTF-8")),
    }
}

/// `read` plus a charset check; the error names the variable and what is allowed.
fn read_checked(
    lookup: &dyn Fn(&str) -> Option<OsString>,
    var: &str,
    ok: fn(&str) -> bool,
    allowed: &str,
) -> anyhow::Result<Option<String>> {
    let v = read(lookup, var)?;
    if let Some(s) = &v {
        if !ok(s) {
            anyhow::bail!("{var} {s:?} is malformed ({allowed})");
        }
    }
    Ok(v)
}

const ENTRY_RULE: &str = "a catalog entry id: lowercase letters, digits and `-`";
const MODEL_RULE: &str = "letters, digits and . _ : / -, at most 128";
const VOICE_RULE: &str = "letters, digits and . _ -, at most 64";

/// A setting given without the upstream it configures aborts startup: a typo must not silently disable the feature.
fn orphan(upstream: &Option<String>, var: &str, value: &Option<String>) -> anyhow::Result<()> {
    if upstream.is_none() && value.is_some() {
        anyhow::bail!("{var} is set but its upstream variable is not");
    }
    Ok(())
}

impl AudioConfig {
    /// Reads the six variables through `lookup`.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<Self> {
        Ok(Self {
            stt: Self::stt_from(lookup)?,
            tts: Self::tts_from(lookup)?,
        })
    }

    /// Reads the process environment.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(&|k| std::env::var_os(k))
    }

    fn stt_from(lookup: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<Option<SttSpec>> {
        let entry = read_checked(lookup, STT_UPSTREAM_VAR, valid_entry, ENTRY_RULE)?;
        let model = read_checked(lookup, STT_MODEL_VAR, valid_model, MODEL_RULE)?;
        let timeout = read(lookup, STT_TIMEOUT_VAR)?;
        orphan(&entry, STT_MODEL_VAR, &model)?;
        orphan(&entry, STT_TIMEOUT_VAR, &timeout)?;
        let timeout_secs = match timeout {
            None => DEFAULT_STT_TIMEOUT_SECS,
            Some(t) => match t.parse::<u64>() {
                Ok(n) if (1..=MAX_STT_TIMEOUT_SECS).contains(&n) => n,
                _ => anyhow::bail!(
                    "{STT_TIMEOUT_VAR} {t:?} is malformed (whole seconds, 1 to {MAX_STT_TIMEOUT_SECS})"
                ),
            },
        };
        Ok(entry.map(|entry| SttSpec {
            entry,
            model: model.unwrap_or_else(|| DEFAULT_STT_MODEL.to_string()),
            timeout_secs,
        }))
    }

    fn tts_from(lookup: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<Option<TtsSpec>> {
        let entry = read_checked(lookup, TTS_UPSTREAM_VAR, valid_entry, ENTRY_RULE)?;
        let model = read_checked(lookup, TTS_MODEL_VAR, valid_model, MODEL_RULE)?;
        let voice = read_checked(lookup, TTS_VOICE_VAR, valid_voice, VOICE_RULE)?;
        orphan(&entry, TTS_MODEL_VAR, &model)?;
        orphan(&entry, TTS_VOICE_VAR, &voice)?;
        Ok(entry.map(|entry| TtsSpec {
            entry,
            model: model.unwrap_or_else(|| DEFAULT_TTS_MODEL.to_string()),
            voice: voice.unwrap_or_else(|| DEFAULT_TTS_VOICE.to_string()),
        }))
    }

    /// Startup check: each configured upstream names a routable broker catalog entry (it exists and is not a `Tcp` entry).
    pub fn check_catalog(&self, catalog: &kubeclaw_broker::Catalog) -> anyhow::Result<()> {
        let upstreams = [
            (STT_UPSTREAM_VAR, self.stt.as_ref().map(|s| &s.entry)),
            (TTS_UPSTREAM_VAR, self.tts.as_ref().map(|t| &t.entry)),
        ];
        for (var, entry) in upstreams {
            if let Some(entry) = entry.filter(|e| !routable_entry(catalog, e)) {
                anyhow::bail!(
                    "{var} names catalog entry {entry:?}, which the broker catalog does not define"
                );
            }
        }
        Ok(())
    }

    /// The configured entry ids (speech-to-text first), deduplicated: the coordinator itself spends these credentials, so the
    /// registration warning "bypasses accounting" must know them.
    pub fn credential_ids(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for entry in self
            .stt
            .iter()
            .map(|s| &s.entry)
            .chain(self.tts.iter().map(|t| &t.entry))
        {
            if !out.contains(entry) {
                out.push(entry.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> anyhow::Result<AudioConfig> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        AudioConfig::from_lookup(&|k| m.get(k).map(OsString::from))
    }

    fn err(pairs: &[(&str, &str)]) -> String {
        cfg(pairs).unwrap_err().to_string()
    }

    #[test]
    fn unset_and_empty_are_off() {
        assert_eq!(cfg(&[]).unwrap(), AudioConfig::default());
        let c = cfg(&[(STT_UPSTREAM_VAR, ""), (TTS_UPSTREAM_VAR, "")]).unwrap();
        assert_eq!(c, AudioConfig::default());
        // An empty model without an upstream is unset too, not an orphan.
        assert_eq!(cfg(&[(STT_MODEL_VAR, "")]).unwrap(), AudioConfig::default());
    }

    #[test]
    fn stt_alone_takes_the_default_model() {
        let c = cfg(&[(STT_UPSTREAM_VAR, "speech")]).unwrap();
        assert_eq!(
            c.stt,
            Some(SttSpec {
                entry: "speech".into(),
                model: "whisper-1".into(),
                timeout_secs: 180
            })
        );
        assert_eq!(c.tts, None);
    }

    #[test]
    fn tts_alone_takes_the_default_model_and_voice() {
        let c = cfg(&[(TTS_UPSTREAM_VAR, "voice-1")]).unwrap();
        assert_eq!(c.stt, None);
        assert_eq!(
            c.tts,
            Some(TtsSpec {
                entry: "voice-1".into(),
                model: "tts-1".into(),
                voice: "alloy".into()
            })
        );
    }

    #[test]
    fn every_variable_is_read_when_both_features_are_on() {
        let c = cfg(&[
            (STT_UPSTREAM_VAR, "a"),
            (STT_MODEL_VAR, "org/stt:v2.1"),
            (TTS_UPSTREAM_VAR, "b"),
            (TTS_MODEL_VAR, "tts-hd"),
            (TTS_VOICE_VAR, "nova_2.0"),
        ])
        .unwrap();
        assert_eq!(c.stt.unwrap().model, "org/stt:v2.1");
        let t = c.tts.unwrap();
        assert_eq!((t.model.as_str(), t.voice.as_str()), ("tts-hd", "nova_2.0"));
    }

    #[test]
    fn a_setting_without_its_upstream_aborts_naming_the_variable() {
        assert!(err(&[(STT_MODEL_VAR, "m")]).contains(STT_MODEL_VAR));
        assert!(err(&[(TTS_MODEL_VAR, "m")]).contains(TTS_MODEL_VAR));
        assert!(err(&[(TTS_VOICE_VAR, "v")]).contains(TTS_VOICE_VAR));
        // The other feature's upstream does not satisfy it.
        assert!(err(&[(TTS_UPSTREAM_VAR, "b"), (STT_MODEL_VAR, "m")]).contains(STT_MODEL_VAR));
    }

    #[test]
    fn the_stt_timeout_is_read_validated_and_needs_its_upstream() {
        let c = cfg(&[(STT_UPSTREAM_VAR, "a"), (STT_TIMEOUT_VAR, "600")]).unwrap();
        assert_eq!(c.stt.unwrap().timeout_secs, 600);
        for bad in ["0", "-1", "abc", "1.5", "3601", " 5"] {
            assert!(
                err(&[(STT_UPSTREAM_VAR, "a"), (STT_TIMEOUT_VAR, bad)]).contains(STT_TIMEOUT_VAR),
                "{bad}"
            );
        }
        assert!(err(&[(STT_TIMEOUT_VAR, "60")]).contains(STT_TIMEOUT_VAR));
        assert_eq!(
            cfg(&[(STT_UPSTREAM_VAR, "a"), (STT_TIMEOUT_VAR, "")])
                .unwrap()
                .stt
                .unwrap()
                .timeout_secs,
            180
        );
    }

    #[test]
    fn entry_syntax_is_checked() {
        for bad in ["Speech", "a_b", "a b", "a/b", "é"] {
            assert!(
                err(&[(STT_UPSTREAM_VAR, bad)]).contains(STT_UPSTREAM_VAR),
                "{bad}"
            );
            assert!(
                err(&[(TTS_UPSTREAM_VAR, bad)]).contains(TTS_UPSTREAM_VAR),
                "{bad}"
            );
        }
    }

    #[test]
    fn model_charset_and_length_are_checked() {
        let long = "m".repeat(129);
        for bad in ["a b", "a;b", "a\"b", "é", long.as_str()] {
            assert!(
                err(&[(STT_UPSTREAM_VAR, "a"), (STT_MODEL_VAR, bad)]).contains(STT_MODEL_VAR),
                "{bad}"
            );
            assert!(
                err(&[(TTS_UPSTREAM_VAR, "a"), (TTS_MODEL_VAR, bad)]).contains(TTS_MODEL_VAR),
                "{bad}"
            );
        }
        let max = "m".repeat(128);
        assert!(cfg(&[(STT_UPSTREAM_VAR, "a"), (STT_MODEL_VAR, &max)]).is_ok());
    }

    #[test]
    fn voice_charset_and_length_are_checked() {
        let long = "v".repeat(65);
        for bad in ["a b", "a/b", "a:b", "é", long.as_str()] {
            assert!(
                err(&[(TTS_UPSTREAM_VAR, "a"), (TTS_VOICE_VAR, bad)]).contains(TTS_VOICE_VAR),
                "{bad}"
            );
        }
        let max = "v".repeat(64);
        assert!(cfg(&[(TTS_UPSTREAM_VAR, "a"), (TTS_VOICE_VAR, &max)]).is_ok());
    }

    #[test]
    fn a_non_utf8_value_aborts_naming_the_variable() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![0x66, 0xff, 0x6f]);
        let e = AudioConfig::from_lookup(&|k| (k == TTS_VOICE_VAR).then(|| bad.clone()))
            .unwrap_err()
            .to_string();
        assert!(e.contains(TTS_VOICE_VAR) && e.contains("UTF-8"), "{e}");
    }

    fn catalog() -> kubeclaw_broker::Catalog {
        kubeclaw_broker::Catalog::from_json(&serde_json::json!({"entries": [
            {"id": "speech", "host": "h.example", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {}},
            {"id": "voice", "host": "h.example", "port": 8081, "scheme": "http", "position": "header", "base_url_envs": {}},
            {"id": "tunnel-echo", "tunnel_host": "tcp-echo", "tunnel_port": 9000},
            {"id": "db-tcp", "tcp": {"hosts": ["db.corp.test"], "ports": [22]}}
        ]}))
        .unwrap()
    }

    #[test]
    fn check_catalog_accepts_defined_entries_and_refuses_others() {
        let ok = cfg(&[(STT_UPSTREAM_VAR, "speech"), (TTS_UPSTREAM_VAR, "voice")]).unwrap();
        assert!(ok.check_catalog(&catalog()).is_ok());
        assert!(AudioConfig::default().check_catalog(&catalog()).is_ok());

        let e = cfg(&[(STT_UPSTREAM_VAR, "missing")])
            .unwrap()
            .check_catalog(&catalog())
            .unwrap_err()
            .to_string();
        assert!(
            e.contains(STT_UPSTREAM_VAR) && e.contains("\"missing\""),
            "{e}"
        );

        let e = cfg(&[(STT_UPSTREAM_VAR, "speech"), (TTS_UPSTREAM_VAR, "nope")])
            .unwrap()
            .check_catalog(&catalog())
            .unwrap_err()
            .to_string();
        assert!(e.contains(TTS_UPSTREAM_VAR), "{e}");
    }

    #[test]
    fn check_catalog_refuses_a_tcp_entry() {
        let e = cfg(&[(TTS_UPSTREAM_VAR, "db-tcp")])
            .unwrap()
            .check_catalog(&catalog())
            .unwrap_err()
            .to_string();
        assert!(e.contains(TTS_UPSTREAM_VAR) && e.contains("db-tcp"), "{e}");
    }

    #[test]
    fn credential_ids_are_ordered_and_deduplicated() {
        assert!(AudioConfig::default().credential_ids().is_empty());
        let both = cfg(&[(STT_UPSTREAM_VAR, "b"), (TTS_UPSTREAM_VAR, "a")]).unwrap();
        assert_eq!(both.credential_ids(), ["b", "a"]);
        let same = cfg(&[(STT_UPSTREAM_VAR, "a"), (TTS_UPSTREAM_VAR, "a")]).unwrap();
        assert_eq!(same.credential_ids(), ["a"]);
        let tts = cfg(&[(TTS_UPSTREAM_VAR, "a")]).unwrap();
        assert_eq!(tts.credential_ids(), ["a"]);
    }
}
