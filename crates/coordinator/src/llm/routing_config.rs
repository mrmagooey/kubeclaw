//! `KUBECLAW_LLM_PROVIDERS` and `KUBECLAW_MODEL_ROUTES` (docs/specs/2026-12-02-v2-multi-llm.md section 4): pure parsing, no I/O.
//!
//! The built-in provider `anthropic` (kind `anthropic`, catalog entry `anthropic`) always exists unless an explicit entry of the same name
//! replaces it. A model without a route goes to the provider named `anthropic`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

const PROVIDERS_VAR: &str = "KUBECLAW_LLM_PROVIDERS";
const ROUTES_VAR: &str = "KUBECLAW_MODEL_ROUTES";
/// The name of the built-in provider, and of the default route target.
pub const DEFAULT_PROVIDER: &str = "anthropic";

/// The wire dialect a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAiChat,
}

impl ProviderKind {
    fn default_path(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "/v1/messages",
            ProviderKind::OpenAiChat => "/v1/chat/completions",
        }
    }
}

/// One parsed `name=kind:entry[:path][:option]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSpec {
    pub name: String,
    pub kind: ProviderKind,
    /// The broker catalog entry id; also the credential id the coordinator's token names.
    pub entry: String,
    pub path: String,
    pub noimages: bool,
    pub max_completion_tokens: bool,
}

/// Both variables, parsed. `Default` is the built-in `anthropic` provider only and no routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmRouting {
    pub providers: BTreeMap<String, ProviderSpec>,
    pub routes: BTreeMap<String, String>,
}

fn builtin() -> ProviderSpec {
    ProviderSpec {
        name: DEFAULT_PROVIDER.to_string(),
        kind: ProviderKind::Anthropic,
        entry: DEFAULT_PROVIDER.to_string(),
        path: ProviderKind::Anthropic.default_path().to_string(),
        noimages: false,
        max_completion_tokens: false,
    }
}

impl Default for LlmRouting {
    fn default() -> Self {
        let b = builtin();
        Self {
            providers: BTreeMap::from([(b.name.clone(), b)]),
            routes: BTreeMap::new(),
        }
    }
}

fn valid_name(s: &str) -> bool {
    let mut it = s.bytes();
    s.len() <= 32
        && it
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && it.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_entry(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn parse_one(entry: &str) -> anyhow::Result<ProviderSpec> {
    let bad = |why: &str| {
        anyhow::anyhow!(
            "{PROVIDERS_VAR}: entry {entry:?} {why} (expected name=kind:entry[:path][:option])"
        )
    };
    let (name, rest) = entry.split_once('=').ok_or_else(|| bad("has no `=`"))?;
    if !valid_name(name) {
        return Err(bad(
            "has a malformed provider name (lowercase letters, digits, `_` and `-`, at most 32)",
        ));
    }
    let mut tokens = rest.split(':');
    let kind = match tokens.next().unwrap_or("") {
        "anthropic" => ProviderKind::Anthropic,
        "openai_chat" => ProviderKind::OpenAiChat,
        _ => return Err(bad("has an unknown kind (anthropic or openai_chat)")),
    };
    let catalog_entry = tokens.next().ok_or_else(|| bad("has no catalog entry"))?;
    if !valid_entry(catalog_entry) {
        return Err(bad(
            "has a malformed catalog entry (lowercase letters, digits and `-`)",
        ));
    }
    let mut spec = ProviderSpec {
        name: name.to_string(),
        kind,
        entry: catalog_entry.to_string(),
        path: kind.default_path().to_string(),
        noimages: false,
        max_completion_tokens: false,
    };
    let mut path_seen = false;
    for tok in tokens {
        if tok.starts_with('/') {
            if path_seen {
                return Err(bad("has more than one path"));
            }
            if tok
                .chars()
                .any(|c| !c.is_ascii_graphic() || matches!(c, ';' | '#' | '%' | '\\'))
            {
                return Err(bad("has a path with whitespace, `;`, `#`, `%` or `\\`"));
            }
            // Only the part before the (Azure style) query is a path: its segments are plain, never empty, `.` or `..`.
            let path_part = tok.split_once('?').map_or(tok, |(p, _)| p);
            if path_part.contains("//") || path_part.split('/').any(|seg| seg == "." || seg == "..")
            {
                return Err(bad("has a path with an empty, `.` or `..` segment"));
            }
            path_seen = true;
            spec.path = tok.to_string();
            continue;
        }
        let (flag, only_chat) = match tok {
            "noimages" => (&mut spec.noimages, false),
            "max_completion_tokens" => (&mut spec.max_completion_tokens, true),
            "" => return Err(bad("has an empty segment")),
            _ => {
                return Err(bad(
                    "has an unknown option or a path that does not start with `/`",
                ))
            }
        };
        if only_chat && kind != ProviderKind::OpenAiChat {
            return Err(bad("has an option that only applies to openai_chat"));
        }
        if std::mem::replace(flag, true) {
            return Err(bad("repeats an option"));
        }
    }
    Ok(spec)
}

fn parse_providers(raw: Option<&OsStr>) -> anyhow::Result<BTreeMap<String, ProviderSpec>> {
    let mut out = LlmRouting::default().providers;
    let Some(raw) = raw else { return Ok(out) };
    let s = raw
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{PROVIDERS_VAR} must be UTF-8"))?;
    if s.is_empty() {
        return Ok(out);
    }
    let mut seen = std::collections::BTreeSet::new();
    for entry in s.split(';') {
        let spec = parse_one(entry)?;
        if !seen.insert(spec.name.clone()) {
            return Err(anyhow::anyhow!(
                "{PROVIDERS_VAR}: entry {entry:?} repeats a provider name (expected name=kind:entry[:path][:option])"
            ));
        }
        out.insert(spec.name.clone(), spec);
    }
    Ok(out)
}

fn parse_routes(
    raw: Option<&OsStr>,
    providers: &BTreeMap<String, ProviderSpec>,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let Some(raw) = raw else { return Ok(out) };
    let s = raw
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{ROUTES_VAR} must be UTF-8"))?;
    if s.is_empty() {
        return Ok(out);
    }
    for entry in s.split(';') {
        let bad = |why: &str| {
            anyhow::anyhow!("{ROUTES_VAR}: entry {entry:?} {why} (expected model=provider)")
        };
        let (model, provider) = entry.split_once('=').ok_or_else(|| bad("has no `=`"))?;
        if model.is_empty()
            || model
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '=')
        {
            return Err(bad("has an empty or malformed model name"));
        }
        if !providers.contains_key(provider) {
            return Err(bad(
                "names a provider that is not defined in KUBECLAW_LLM_PROVIDERS",
            ));
        }
        if out
            .insert(model.to_string(), provider.to_string())
            .is_some()
        {
            return Err(bad("repeats a model"));
        }
    }
    Ok(out)
}

impl LlmRouting {
    /// Parses both variables (unset or empty means none); every violation is a startup error naming the variable and the entry.
    pub fn parse(providers: Option<&OsStr>, routes: Option<&OsStr>) -> anyhow::Result<Self> {
        let providers = parse_providers(providers)?;
        let routes = parse_routes(routes, &providers)?;
        Ok(Self { providers, routes })
    }

    /// Reads both variables through `lookup` and parses them.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<Self> {
        Self::parse(
            lookup(PROVIDERS_VAR).as_deref(),
            lookup(ROUTES_VAR).as_deref(),
        )
    }

    /// The routed model ids, sorted.
    pub fn models(&self) -> Vec<String> {
        self.routes.keys().cloned().collect()
    }

    /// Every provider's catalog entry id, deduplicated, the built-in `anthropic` first.
    pub fn entry_ids(&self) -> Vec<String> {
        let mut out = vec![DEFAULT_PROVIDER.to_string()];
        for spec in self.providers.values() {
            if !out.contains(&spec.entry) {
                out.push(spec.entry.clone());
            }
        }
        out
    }

    /// The provider that answers `model`: its route, else `anthropic`.
    pub fn provider_name_for(&self, model: &str) -> &str {
        self.routes
            .get(model)
            .map(String::as_str)
            .unwrap_or(DEFAULT_PROVIDER)
    }

    /// Startup check: every provider's catalog entry exists in the broker catalog the coordinator loaded.
    pub fn check_catalog(&self, catalog: &kubeclaw_broker::Catalog) -> anyhow::Result<()> {
        for spec in self.providers.values() {
            // An untouched or identical built-in is not checked: a deployment that sets neither variable starts exactly as before (a catalog with no
            // `anthropic` entry, e.g. one serving only tools, stays valid).
            if *spec == builtin() {
                continue;
            }
            // The same lookup `Catalog::route` does (the method itself is private): a `Tcp` entry is CONNECT-only and answers like an unknown id.
            let routable = catalog.entries.iter().any(|e| {
                e.id == spec.entry
                    && !matches!(e.destination, kubeclaw_broker::Destination::Tcp { .. })
            });
            if !routable {
                anyhow::bail!(
                    "{PROVIDERS_VAR}: provider {:?} names catalog entry {:?}, which the broker catalog does not define",
                    spec.name,
                    spec.entry
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> Option<&OsStr> {
        Some(OsStr::new(s))
    }

    #[test]
    fn defaults_and_empty_mean_the_builtin_only() {
        for r in [
            LlmRouting::parse(None, None).unwrap(),
            LlmRouting::parse(os(""), os("")).unwrap(),
        ] {
            assert_eq!(r, LlmRouting::default());
            assert_eq!(r.providers["anthropic"].path, "/v1/messages");
            assert!(r.models().is_empty());
            assert_eq!(r.entry_ids(), vec!["anthropic"]);
            assert_eq!(r.provider_name_for("anything"), "anthropic");
        }
        assert!(
            LlmRouting::parse(os(" "), None).is_err(),
            "whitespace is garbage"
        );
    }

    #[test]
    fn options_and_path_parse_in_any_order() {
        let r = LlmRouting::parse(
            os("openai=openai_chat:chat:/x/y?api-version=1:noimages:max_completion_tokens"),
            None,
        )
        .unwrap();
        let p = &r.providers["openai"];
        assert_eq!(
            (p.kind, p.entry.as_str(), p.path.as_str()),
            (ProviderKind::OpenAiChat, "chat", "/x/y?api-version=1")
        );
        assert!(p.noimages && p.max_completion_tokens);
        let r = LlmRouting::parse(os("o=openai_chat:chat:noimages"), None).unwrap();
        assert_eq!(r.providers["o"].path, "/v1/chat/completions");
        assert!(r.providers["o"].noimages && !r.providers["o"].max_completion_tokens);
        assert_eq!(r.providers.len(), 2, "the built-in stays");
        assert_eq!(r.entry_ids(), vec!["anthropic", "chat"]);
    }

    #[test]
    fn the_builtin_can_be_redefined() {
        let r = LlmRouting::parse(os("anthropic=openai_chat:other"), os("m=anthropic")).unwrap();
        assert_eq!(r.providers["anthropic"].kind, ProviderKind::OpenAiChat);
        assert_eq!(r.providers.len(), 1);
        assert_eq!(
            r.entry_ids(),
            vec!["anthropic", "other"],
            "the credential `anthropic` stays first"
        );
    }

    #[test]
    fn bad_providers_name_the_variable_and_the_entry() {
        for bad in [
            "a=openai_chat:chat;",
            ";a=openai_chat:chat",
            "a",
            "a=nope:chat",
            "A=openai_chat:chat",
            "=openai_chat:chat",
            "a=openai_chat:Chat",
            "a=openai_chat:",
            "a=openai_chat",
            "a=openai_chat:chat:/x:/y",
            "a=openai_chat:chat:x",
            "a=openai_chat:chat:/x y",
            "a=openai_chat:chat:/x;y",
            "a=openai_chat:chat:/x#y",
            "a=openai_chat:chat:/x%2fy",
            "a=openai_chat:chat:/x\\y",
            "a=openai_chat:chat:/x\u{e9}y",
            "a=openai_chat:chat:/x\ty",
            "a=openai_chat:chat:/x\u{a0}y",
            "a=openai_chat:chat:/x//y",
            "a=openai_chat:chat:/x/./y",
            "a=openai_chat:chat:/x/..",
            "a=openai_chat:chat:/../x",
            "a=openai_chat:chat:/x/../y?api-version=1",
            "a=openai_chat:chat:bogus",
            "a=anthropic:anthropic:max_completion_tokens",
            "a=openai_chat:chat:noimages:noimages",
            "a=openai_chat:chat:",
            "a=openai_chat:chat;a=openai_chat:other",
        ] {
            let e = LlmRouting::parse(os(bad), None).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_LLM_PROVIDERS"), "{bad}: {e}");
            assert!(e.contains("entry"), "{bad}: {e}");
        }
        let long = format!("{}=openai_chat:chat", "b".repeat(33));
        assert!(
            LlmRouting::parse(os(&long), None).is_err(),
            "a name is at most 32 bytes"
        );
        let ok = format!("{}=openai_chat:chat", "b".repeat(32));
        assert!(LlmRouting::parse(os(&ok), None).is_ok());
    }

    #[test]
    fn routes_parse_and_refuse_garbage() {
        let p = os("openai=openai_chat:chat");
        let r = LlmRouting::parse(p, os("m1=openai;m/2:x=anthropic")).unwrap();
        assert_eq!(r.models(), vec!["m/2:x", "m1"]);
        assert_eq!(r.provider_name_for("m1"), "openai");
        assert_eq!(r.provider_name_for("m/2:x"), "anthropic");
        assert_eq!(r.provider_name_for("other"), "anthropic");
        for bad in [
            "m=nope",
            "m=openai;m=openai",
            "m=openai;",
            "=openai",
            "m",
            "a b=openai",
            "m=openai;;n=openai",
            "a=b=openai",
        ] {
            let e = LlmRouting::parse(p, os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_MODEL_ROUTES"), "{bad}: {e}");
        }
    }

    #[test]
    fn check_catalog_needs_every_entry() {
        let catalog = kubeclaw_broker::Catalog::from_json(&serde_json::json!({"entries": [
            {"id": "anthropic", "host": "h.example", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {}}
        ]}))
        .unwrap();
        assert!(LlmRouting::default().check_catalog(&catalog).is_ok());
        let empty =
            kubeclaw_broker::Catalog::from_json(&serde_json::json!({"entries": []})).unwrap();
        assert!(
            LlmRouting::default().check_catalog(&empty).is_ok(),
            "the untouched built-in needs no catalog entry"
        );
        let e = LlmRouting::parse(os("anthropic=openai_chat:other"), None)
            .unwrap()
            .check_catalog(&catalog)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains(r#"provider "anthropic" names catalog entry "other""#),
            "{e}"
        );
        let r = LlmRouting::parse(os("o=openai_chat:chat"), None).unwrap();
        let e = r.check_catalog(&catalog).unwrap_err().to_string();
        assert!(e.contains(r#"provider "o" names catalog entry "chat", which the broker catalog does not define"#), "{e}");
    }
}
