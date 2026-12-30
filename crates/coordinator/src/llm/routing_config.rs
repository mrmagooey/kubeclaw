//! `KUBECLAW_LLM_PROVIDERS`, `KUBECLAW_MODEL_ROUTES` and `KUBECLAW_MODEL_FALLBACKS` (docs/specs/2026-12-02-v2-multi-llm.md section 4): pure parsing, no I/O.
//!
//! The built-in provider `anthropic` (kind `anthropic`, catalog entry `anthropic`) always exists unless an explicit entry of the same name
//! replaces it. A model without a route goes to the provider named `anthropic`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

const PROVIDERS_VAR: &str = "KUBECLAW_LLM_PROVIDERS";
const ROUTES_VAR: &str = "KUBECLAW_MODEL_ROUTES";
const FALLBACKS_VAR: &str = "KUBECLAW_MODEL_FALLBACKS";
const HEAD_TIMEOUT_VAR: &str = "KUBECLAW_LLM_HEAD_TIMEOUT_SECS";
const COOLDOWN_VAR: &str = "KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS";
/// The longest fallback chain of one model.
pub const MAX_FALLBACKS: usize = 3;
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

/// The variables, parsed. `Default` is the built-in `anthropic` provider only, no routes and no fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmRouting {
    pub providers: BTreeMap<String, ProviderSpec>,
    pub routes: BTreeMap<String, String>,
    /// Primary model to its fallback models, in order. Chains are not followed transitively.
    pub fallbacks: BTreeMap<String, Vec<String>>,
    /// `KUBECLAW_LLM_HEAD_TIMEOUT_SECS`: the wait for the HTTP status and headers of a call whose model has a fallback chain.
    pub head_timeout_secs: u64,
    /// `KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS`: how long a model that failed eligibly is skipped (0 = off).
    pub fallback_cooldown_secs: u64,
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
            fallbacks: BTreeMap::new(),
            head_timeout_secs: super::common::DEFAULT_HEAD_TIMEOUT_SECS,
            fallback_cooldown_secs: super::common::DEFAULT_FALLBACK_COOLDOWN_SECS,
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

pub(crate) fn valid_entry(s: &str) -> bool {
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
        // one charset for routes and fallbacks: a model routed with a `,` could never be named in a fallback chain
        if !valid_model_id(model) {
            return Err(bad(&format!(
                "has the model name {model:?}, which is empty or holds whitespace, a control character or `=`, `;` or `,`"
            )));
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

fn valid_model_id(m: &str) -> bool {
    !m.is_empty()
        && !m
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '=' | ';' | ','))
}

/// `model=fb1,fb2;...`: unset or empty means none. A chain has 1 to `MAX_FALLBACKS` models, none equal to its primary or repeated.
fn parse_fallbacks(raw: Option<&OsStr>) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    let mut out = BTreeMap::new();
    let Some(raw) = raw else { return Ok(out) };
    let s = raw
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{FALLBACKS_VAR} must be UTF-8"))?;
    if s.is_empty() {
        return Ok(out);
    }
    for entry in s.split(';') {
        let bad = |why: &str| {
            anyhow::anyhow!(
                "{FALLBACKS_VAR}: entry {entry:?} {why} (expected model=fallback1,fallback2)"
            )
        };
        let (model, targets) = entry.split_once('=').ok_or_else(|| bad("has no `=`"))?;
        if !valid_model_id(model) {
            return Err(bad("has an empty or malformed model name"));
        }
        let mut chain: Vec<String> = Vec::new();
        for target in targets.split(',') {
            if !valid_model_id(target) {
                return Err(bad("has an empty or malformed fallback model name"));
            }
            if target == model {
                return Err(bad("falls back to itself"));
            }
            if chain.iter().any(|t| t == target) {
                return Err(bad("repeats a fallback model"));
            }
            chain.push(target.to_string());
        }
        if chain.len() > MAX_FALLBACKS {
            return Err(bad(&format!("has more than {MAX_FALLBACKS} fallbacks")));
        }
        if out.insert(model.to_string(), chain).is_some() {
            return Err(bad("repeats a model"));
        }
    }
    Ok(out)
}

impl LlmRouting {
    /// The workload gateway's `/v1/messages` upstream: the entry and path of the provider named `anthropic` when its kind is
    /// `anthropic`, otherwise the built-in route. Read once at startup.
    pub fn gateway_messages_route(&self) -> crate::llm::upstream::UpstreamRoute {
        let fallback = builtin();
        let spec = self
            .providers
            .get(DEFAULT_PROVIDER)
            .filter(|p| p.kind == ProviderKind::Anthropic)
            .unwrap_or(&fallback);
        crate::llm::upstream::UpstreamRoute::new(&spec.entry, &spec.path)
    }

    /// Parses the two provider variables (unset or empty means none); every violation is a startup error naming the variable and
    /// the entry. Fallbacks are applied separately by [`with_fallbacks`](Self::with_fallbacks).
    pub fn parse(providers: Option<&OsStr>, routes: Option<&OsStr>) -> anyhow::Result<Self> {
        let providers = parse_providers(providers)?;
        let routes = parse_routes(routes, &providers)?;
        Ok(Self {
            providers,
            routes,
            fallbacks: BTreeMap::new(),
            ..Self::default()
        })
    }

    /// Sets the fallback chains from `KUBECLAW_MODEL_FALLBACKS` (unset or empty means none).
    pub fn with_fallbacks(mut self, raw: Option<&OsStr>) -> anyhow::Result<Self> {
        self.fallbacks = parse_fallbacks(raw)?;
        Ok(self)
    }

    /// Reads the three variables and the two timing variables through `lookup` and parses them; a malformed value is a startup error.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<Self> {
        let mut routing = Self::parse(
            lookup(PROVIDERS_VAR).as_deref(),
            lookup(ROUTES_VAR).as_deref(),
        )?
        .with_fallbacks(lookup(FALLBACKS_VAR).as_deref())?;
        routing.head_timeout_secs = crate::config::parse_bounded_seconds(
            HEAD_TIMEOUT_VAR,
            lookup(HEAD_TIMEOUT_VAR).as_deref(),
            super::common::DEFAULT_HEAD_TIMEOUT_SECS,
            1,
            super::common::REQUEST_TIMEOUT.as_secs(),
        )?;
        routing.fallback_cooldown_secs = crate::config::parse_bounded_seconds(
            COOLDOWN_VAR,
            lookup(COOLDOWN_VAR).as_deref(),
            super::common::DEFAULT_FALLBACK_COOLDOWN_SECS,
            0,
            3600,
        )?;
        Ok(routing)
    }

    /// Every model id the configuration names: routed models, fallback primaries and fallback targets, sorted and deduplicated.
    pub fn models(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .routes
            .keys()
            .chain(self.fallbacks.keys())
            .chain(self.fallbacks.values().flatten())
            .cloned()
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// The fallback chain of `model` (empty when none). Only the requested model's own chain is ever used, never a target's.
    pub fn chain_for(&self, model: &str) -> &[String] {
        self.fallbacks.get(model).map_or(&[], Vec::as_slice)
    }

    /// One warning per fallback target whose configured context window is smaller than its primary's effective window (the primary's
    /// entry, else `default_window`). A target without a configured window is not known and is not warned about.
    pub fn fallback_window_warnings(
        &self,
        windows: &std::collections::HashMap<String, u32>,
        default_window: u32,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for (primary, chain) in &self.fallbacks {
            let p = windows.get(primary).copied().unwrap_or(default_window);
            for target in chain {
                if let Some(&w) = windows.get(target).filter(|&&w| w < p) {
                    out.push(format!(
                        "model \"{target}\" is a fallback of \"{primary}\" but its configured context window {w} is smaller than {p} (see \"Multiple providers, routing and fallback\" in docs/INSTALL.md): a request sized for the primary may be rejected"
                    ));
                }
            }
        }
        out
    }

    /// One warning per fallback target whose provider lacks a capability its primary's provider has (images, documents): after a hop the
    /// target receives the same history with those blocks replaced by `[image omitted]` / `[document omitted]`.
    pub fn fallback_capability_warnings(&self) -> Vec<String> {
        let caps = |model: &str| {
            self.providers
                .get(self.provider_name_for(model))
                .map(|p| (!p.noimages, p.kind == ProviderKind::Anthropic))
        };
        let mut out = Vec::new();
        for (primary, chain) in &self.fallbacks {
            let Some((p_img, p_doc)) = caps(primary) else {
                continue;
            };
            for target in chain {
                let Some((t_img, t_doc)) = caps(target) else {
                    continue;
                };
                for (lost, what) in [(p_img && !t_img, "images"), (p_doc && !t_doc, "documents")] {
                    if lost {
                        out.push(format!(
                            "model \"{target}\" is a fallback of \"{primary}\" but its provider cannot take {what} and the primary's can (see \"Multiple providers, routing and fallback\" in docs/INSTALL.md): after a hop the {what} of the request reach it only as an omitted-placeholder text"
                        ));
                    }
                }
            }
        }
        out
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
            if !routable_entry(catalog, &spec.entry) {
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

/// The same lookup `Catalog::route` does (the method itself is private): a `Tcp` entry is CONNECT-only and answers like an unknown id.
pub(crate) fn routable_entry(catalog: &kubeclaw_broker::Catalog, id: &str) -> bool {
    catalog
        .entries
        .iter()
        .any(|e| e.id == id && !matches!(e.destination, kubeclaw_broker::Destination::Tcp { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::upstream::UpstreamRoute;

    fn os(s: &str) -> Option<&OsStr> {
        Some(OsStr::new(s))
    }

    #[test]
    fn gateway_messages_route_defaults_to_the_builtin() {
        for p in [
            None,
            os(""),
            os("anthropic=anthropic:anthropic"),
            os("o=openai_chat:chat"),
        ] {
            let r = LlmRouting::parse(p, None).unwrap();
            assert_eq!(
                r.gateway_messages_route(),
                UpstreamRoute::new("anthropic", "/v1/messages")
            );
        }
    }

    #[test]
    fn gateway_messages_route_follows_the_anthropic_provider() {
        let r = LlmRouting::parse(
            os("anthropic=anthropic:anthropic:/anthropic/v1/messages;o=openai_chat:chat"),
            None,
        )
        .unwrap();
        assert_eq!(
            r.gateway_messages_route(),
            UpstreamRoute::new("anthropic", "/anthropic/v1/messages")
        );
        let r = LlmRouting::parse(os("anthropic=anthropic:compat"), None).unwrap();
        assert_eq!(
            r.gateway_messages_route(),
            UpstreamRoute::new("compat", "/v1/messages")
        );
    }

    #[test]
    fn gateway_messages_route_keeps_the_path_verbatim() {
        let r = LlmRouting::parse(os("anthropic=anthropic:compat:/x/v1/messages/"), None).unwrap();
        assert_eq!(
            r.gateway_messages_route(),
            UpstreamRoute::new("compat", "/x/v1/messages/")
        );
        let r = LlmRouting::parse(os("anthropic=anthropic:compat:/x?v=1"), None).unwrap();
        assert_eq!(
            r.gateway_messages_route(),
            UpstreamRoute::new("compat", "/x?v=1")
        );
    }

    #[test]
    fn gateway_messages_route_follows_only_the_provider_named_anthropic() {
        let r = LlmRouting::parse(
            os("anthropic=anthropic:compat:/p/v1/messages;b=anthropic:other:/x"),
            None,
        )
        .unwrap();
        assert_eq!(
            r.gateway_messages_route(),
            UpstreamRoute::new("compat", "/p/v1/messages")
        );
        let r = LlmRouting::parse(os("b=anthropic:other:/x"), None).unwrap();
        assert_eq!(
            r.gateway_messages_route(),
            UpstreamRoute::new("anthropic", "/v1/messages")
        );
    }

    #[test]
    fn gateway_messages_route_ignores_a_non_anthropic_kind() {
        let r = LlmRouting::parse(os("anthropic=openai_chat:other:/v1/chat/completions"), None)
            .unwrap();
        assert_eq!(
            r.gateway_messages_route(),
            UpstreamRoute::new("anthropic", "/v1/messages")
        );
    }

    fn fb(raw: &str) -> anyhow::Result<LlmRouting> {
        LlmRouting::default().with_fallbacks(os(raw))
    }

    #[test]
    fn the_fallback_grammar_accepts_good_values() {
        assert!(LlmRouting::default()
            .with_fallbacks(None)
            .unwrap()
            .fallbacks
            .is_empty());
        assert!(fb("").unwrap().fallbacks.is_empty());
        assert_eq!(fb("a=b").unwrap().chain_for("a"), ["b"]);
        assert_eq!(fb("a=b,c,d").unwrap().chain_for("a"), ["b", "c", "d"]);
        let two = fb("a=b;c=d,e").unwrap();
        assert_eq!(
            (two.chain_for("a"), two.chain_for("c")),
            (
                &["b".to_string()][..],
                &["d".to_string(), "e".to_string()][..]
            )
        );
        assert!(two.chain_for("zz").is_empty());
    }

    #[test]
    fn the_fallback_grammar_refuses_bad_values_naming_the_variable_and_entry() {
        for bad in [
            "a",
            "=b",
            "a=",
            "a=b,",
            "a=,b",
            "a=a",
            "a=b,b",
            "a=b,c,d,e",
            "a=b;a=c",
            "a b=c",
            "a=b c",
            "a,b=c",
            "a=b;",
            ";a=b",
            "a=b=c",
            "a\t=b",
        ] {
            let e = fb(bad).unwrap_err().to_string();
            assert!(
                e.starts_with("KUBECLAW_MODEL_FALLBACKS: entry \""),
                "{bad:?}: {e}"
            );
            assert!(
                e.ends_with("(expected model=fallback1,fallback2)"),
                "{bad:?}: {e}"
            );
        }
        assert!(fb("a=b,c,d,e")
            .unwrap_err()
            .to_string()
            .contains("has more than 3 fallbacks"));
        assert!(fb("a=a")
            .unwrap_err()
            .to_string()
            .contains("falls back to itself"));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let e = LlmRouting::default()
                .with_fallbacks(Some(OsStr::from_bytes(&[b'a', b'=', 0xff])))
                .unwrap_err()
                .to_string();
            assert!(
                e.starts_with("KUBECLAW_MODEL_FALLBACKS must be UTF-8"),
                "{e}"
            );
        }
    }

    #[test]
    fn from_lookup_reads_the_fallbacks_variable() {
        let get = |v: &'static str| {
            move |k: &str| (k == "KUBECLAW_MODEL_FALLBACKS").then(|| OsString::from(v))
        };
        assert_eq!(
            LlmRouting::from_lookup(&get("a=b")).unwrap().chain_for("a"),
            ["b"]
        );
        assert!(LlmRouting::from_lookup(&get("a=a"))
            .unwrap_err()
            .to_string()
            .contains("KUBECLAW_MODEL_FALLBACKS"));
    }

    #[test]
    fn a_chain_is_not_followed_transitively() {
        let r = fb("a=b;b=c").unwrap();
        assert_eq!(r.chain_for("a"), ["b"]);
        assert_eq!(r.chain_for("b"), ["c"]);
    }

    #[test]
    fn models_lists_routed_primaries_and_targets_once_sorted() {
        let r = LlmRouting::parse(os("o=openai_chat:openai"), os("z=o;m=o"))
            .unwrap()
            .with_fallbacks(os("q=m,x;m=y"))
            .unwrap();
        assert_eq!(r.models(), ["m", "q", "x", "y", "z"]);
        assert!(LlmRouting::default().models().is_empty());
    }

    #[test]
    fn window_warnings_name_only_configured_smaller_targets() {
        let r = fb("p=small,big,unset;q=small").unwrap();
        let w = std::collections::HashMap::from([
            ("p".to_string(), 200_000),
            ("small".to_string(), 8_000),
            ("big".to_string(), 300_000),
        ]);
        let got = r.fallback_window_warnings(&w, 100_000);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(
            got[0].contains("\"small\" is a fallback of \"p\"")
                && got[0].contains("window 8000 is smaller than 200000"),
            "{got:?}"
        );
        // `q` has no entry: its effective window is the default.
        assert!(
            got[1].contains("\"small\" is a fallback of \"q\"")
                && got[1].contains("smaller than 100000"),
            "{got:?}"
        );
        assert!(r
            .fallback_window_warnings(&Default::default(), 100_000)
            .is_empty());
    }

    #[test]
    fn capability_warnings_name_a_target_that_lacks_what_its_primary_has() {
        // the primary is on the built-in Anthropic provider (images and documents); `vision-less` is routed to a noimages chat provider
        let r = LlmRouting::parse(
            os("plain=openai_chat:openai:noimages;full=openai_chat:vision"),
            os("t-plain=plain;t-full=full"),
        )
        .unwrap()
        .with_fallbacks(os("p=t-plain,t-full;t-full=t-plain;q=p"))
        .unwrap();
        let got = r.fallback_capability_warnings();
        let has = |primary: &str, target: &str, what: &str| {
            got.iter().any(|w| {
                w.contains(&format!("\"{target}\" is a fallback of \"{primary}\""))
                    && w.contains(&format!("cannot take {what}"))
            })
        };
        assert!(
            has("p", "t-plain", "images") && has("p", "t-plain", "documents"),
            "{got:?}"
        );
        assert!(
            has("p", "t-full", "documents") && !has("p", "t-full", "images"),
            "{got:?}"
        );
        // a chat primary with images, a noimages chat target: images only (neither takes documents)
        assert!(
            has("t-full", "t-plain", "images") && !has("t-full", "t-plain", "documents"),
            "{got:?}"
        );
        // an Anthropic target after an Anthropic primary loses nothing
        assert!(
            !got.iter().any(|w| w.contains("fallback of \"q\"")),
            "{got:?}"
        );
        assert!(LlmRouting::default()
            .fallback_capability_warnings()
            .is_empty());
    }

    #[test]
    fn the_timing_variables_default_parse_and_refuse_bad_values() {
        let from = |head: Option<&str>, cool: Option<&str>| {
            LlmRouting::from_lookup(&|k: &str| match k {
                "KUBECLAW_LLM_HEAD_TIMEOUT_SECS" => head.map(OsString::from),
                "KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS" => cool.map(OsString::from),
                _ => None,
            })
        };
        let d = from(None, None).unwrap();
        assert_eq!((d.head_timeout_secs, d.fallback_cooldown_secs), (60, 30));
        let r = from(Some("5"), Some("0")).unwrap();
        assert_eq!((r.head_timeout_secs, r.fallback_cooldown_secs), (5, 0));
        for bad in ["0", "301", "x", "", "-1"] {
            let e = from(Some(bad), None).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_LLM_HEAD_TIMEOUT_SECS"), "{bad:?}: {e}");
        }
        for bad in ["3601", "x", "", "1.5"] {
            let e = from(None, Some(bad)).unwrap_err().to_string();
            assert!(
                e.contains("KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS"),
                "{bad:?}: {e}"
            );
        }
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
            "a,b=openai",
        ] {
            let e = LlmRouting::parse(p, os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_MODEL_ROUTES"), "{bad}: {e}");
        }
        let e = LlmRouting::parse(p, os("a,b=openai"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("model name \"a,b\""), "{e}");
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
