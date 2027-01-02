//! Operator egress profiles (docs/specs/2026-10-26-v2-egress-profiles.md): the operator binds tool images, by exact
//! `{name, image}` (or `{name, images}` to overlap a rollout), to a named profile in a ConfigMap-mounted JSON file. A bound Job gains a label the operator's own
//! NetworkPolicy selects, and optionally cluster DNS, ICMP echo, `NET_RAW` and a forced approval. KubeClaw never writes
//! a NetworkPolicy for a profile; the per-task `kc-task-*` policies of a scoped task are separate and gated
//! (docs/specs/2026-12-24-v2-task-target-scope.md section 6.9). The file is validated at startup (an invalid file aborts
//! startup) and reloaded on change by `crate::egress_reload`; every holder shares one `EgressProfilesHandle`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

use anyhow::Context;
use kubeclaw_proto::{validate, SchemaKind};
use serde::Deserialize;

/// Which resolver a bound pod uses. `Restricted` is today's pinned `restricted-dns`; `Cluster` is
/// `ClusterFirst`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DnsMode {
    #[default]
    Restricted,
    Cluster,
}

impl DnsMode {
    fn as_str(self) -> &'static str {
        match self {
            DnsMode::Restricted => "restricted",
            DnsMode::Cluster => "cluster",
        }
    }
}

/// The only capability a profile can add.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Capability {
    #[serde(rename = "NET_RAW")]
    NetRaw,
}

impl Capability {
    fn as_str(self) -> &'static str {
        match self {
            Capability::NetRaw => "NET_RAW",
        }
    }
}

/// One binding: the registered manifest's `name` AND one of the exact image strings. The file writes either `{name, image}` or
/// `{name, images: [..]}` (1 to 8 unique entries, so old and new image overlap during a rollout); both become `images`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "RawBinding")]
pub struct Binding {
    pub name: String,
    pub images: Vec<String>,
}

impl Binding {
    /// True when `image` is exactly one of the listed images.
    pub fn binds(&self, image: &str) -> bool {
        self.images.iter().any(|i| i == image)
    }

    /// `image 'i'` or `images 'a', 'b'`, for operator-facing messages.
    pub fn describe(&self) -> String {
        match self.images.as_slice() {
            [one] => format!("image '{one}'"),
            many => format!("images '{}'", many.join("', '")),
        }
    }
}

/// The file's form of a binding. The schema allows exactly one of the two keys (`parse` names "both" itself).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBinding {
    name: String,
    image: Option<String>,
    images: Option<Vec<String>>,
}

impl From<RawBinding> for Binding {
    fn from(raw: RawBinding) -> Self {
        let images = raw.image.into_iter().chain(raw.images.unwrap_or_default()).collect();
        Binding { name: raw.name, images }
    }
}

/// One named profile. Defaults: `dns` restricted, no capabilities, no ping, no forced approval.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    pub tools: Vec<Binding>,
    #[serde(default)]
    pub dns: DnsMode,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub ping: bool,
    #[serde(default)]
    pub requires_approval: bool,
}

impl Profile {
    /// 16 hex characters of SHA-256 over what a bound call's pod and approval depend on: the name, `dns`, `capabilities`, `ping`
    /// and `requires_approval` (never the bindings). Content-derived, so every replica computes the same value for the same file.
    pub fn posture(&self) -> String {
        use sha2::{Digest, Sha256};
        let caps: Vec<&str> = self.capabilities.iter().map(|c| c.as_str()).collect();
        let text = format!("{}|{}|{}|{}|{}", self.name, self.dns.as_str(), caps.join(","), self.ping, self.requires_approval);
        hex::encode(&Sha256::digest(text.as_bytes())[..8])
    }

    /// True when the profile lists `NET_RAW`: the only case that sets `allowPrivilegeEscalation: true`.
    pub fn net_raw(&self) -> bool {
        self.capabilities.contains(&Capability::NetRaw)
    }
}

/// True when the image ends in `@sha256:` plus exactly 64 hex characters.
fn digest_pinned(image: &str) -> bool {
    image
        .rsplit_once("@sha256:")
        .is_some_and(|(_, d)| d.len() == 64 && d.bytes().all(|c| c.is_ascii_hexdigit()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    profiles: Vec<Profile>,
}

/// The outcome of binding a registered tool to the operator's file.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolution<'a> {
    /// Not bound: the Job spec is unchanged.
    None,
    /// Name and image both match.
    Bound(&'a Profile),
    /// The name is bound but the registered image differs: fail closed.
    ImageMismatch(&'a Profile),
}

/// The owned form of a resolution, for the `JobRunner` trait and the tool-call path (no lifetime into the runner). `Unbound` is a row
/// that no binding names and that does not need one; `Missing` is a row that needs one (a tool declaring `network: "profile"`, a
/// `network: profile` sandbox) and has none, which is refused everywhere. `EgressProfiles::gate` alone never yields `Missing`: the
/// row's requirement is added by `jobs::k8s::egress_gate_of`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EgressGate {
    #[default]
    Unbound,
    /// `posture` is `Profile::posture` of the profile: it changes whenever the pod a call would get changes.
    Bound { profile: String, requires_approval: bool, posture: String },
    ImageMismatch { profile: String },
    /// The row requires a binding under its key and no binding names it: every call is refused.
    Missing,
}

impl EgressGate {
    /// The posture of a bound profile.
    pub fn posture(&self) -> Option<&str> {
        match self {
            EgressGate::Bound { posture, .. } => Some(posture),
            _ => None,
        }
    }
}

/// The model-visible refusal of a call whose profile changed (a reload) between its admission and its spawn. No image in the text.
pub fn changed_message(key: &str) -> String {
    format!("the operator's egress profile for '{key}' changed while this call was being started; call the tool again")
}

const UNBOUND_SUFFIX: &str =
    "' has network: profile but no egress profile binds it; the operator must bind it before the tool can run";

/// The model-visible refusal of a call to a tool that declares `network: "profile"` while no egress profile binds it. The name is the
/// tool's own; no image in the text.
pub fn unbound_message(tool: &str) -> String {
    format!("tool '{tool}{UNBOUND_SUFFIX}")
}

/// Whether `tail` is exactly an `unbound_message` (so the failure is the platform's, `tool_unavailable`, not the tool's own error).
pub fn is_unbound_message(tail: &str) -> bool {
    tail.strip_prefix("tool '")
        .and_then(|rest| rest.strip_suffix(UNBOUND_SUFFIX))
        .is_some_and(|name| !name.is_empty() && !name.contains('\''))
}

/// The model-visible refusal for a bound name whose registered image differs from the operator's binding.
pub fn mismatch_message(tool: &str, profile: &str) -> String {
    format!(
        "tool '{tool}' is bound to egress profile '{profile}' but its registered image differs from the operator's binding"
    )
}

/// The INFO text logged for every Job spawned under a profile.
pub fn spawn_line(profile: &str, tool: &str, image: &str, job: &str) -> String {
    format!("egress_profile={profile} tool={tool} image={image} job={job}")
}

/// A binding with both `image` and `images`: the schema's own message for that is a generic "does not satisfy the schema".
fn check_image_keys(value: &serde_json::Value) -> anyhow::Result<()> {
    let profiles = value.get("profiles").and_then(|p| p.as_array()).into_iter().flatten();
    for p in profiles {
        for b in p.get("tools").and_then(|t| t.as_array()).into_iter().flatten() {
            if b.get("image").is_some() && b.get("images").is_some() {
                let name = |v: &serde_json::Value| v.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                anyhow::bail!(
                    "egress profile '{}' binding for tool '{}' sets both image and images; use one",
                    name(p),
                    name(b)
                );
            }
        }
    }
    Ok(())
}

/// The cross-profile rules: a profile name once; a tool name in one binding of one profile.
fn check_bindings(profiles: &[Profile]) -> anyhow::Result<()> {
    let mut names = BTreeSet::new();
    // tool name -> (profile, binding) of its first binding.
    let mut bound: BTreeMap<&str, (&str, &Binding)> = BTreeMap::new();
    for p in profiles {
        if !names.insert(p.name.as_str()) {
            anyhow::bail!("egress profile name '{}' is listed twice", p.name);
        }
        for b in &p.tools {
            let Some((other, first)) = bound.insert(b.name.as_str(), (p.name.as_str(), b)) else { continue };
            if other != p.name {
                anyhow::bail!(
                    "tool '{}' is bound by two egress profiles ('{other}' with {} and '{}' with {})",
                    b.name,
                    first.describe(),
                    p.name,
                    b.describe()
                );
            }
            match (first.images.as_slice(), b.images.as_slice()) {
                ([i], [j]) if i == j => {
                    anyhow::bail!("egress profile '{}' lists the binding {{name: '{}', image: '{i}'}} twice", p.name, b.name)
                }
                ([i], [j]) => anyhow::bail!(
                    "egress profile '{}' binds tool '{}' to two images ('{i}' and '{j}'); list both in one binding's images \
                     to overlap a rollout",
                    p.name,
                    b.name
                ),
                _ => anyhow::bail!(
                    "egress profile '{}' binds tool '{}' in two bindings; list every image in one binding's images",
                    p.name,
                    b.name
                ),
            }
        }
    }
    Ok(())
}

/// The loaded, validated file. `Default` is "no profiles" (the variable unset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressProfiles {
    profiles: Vec<Profile>,
}

impl EgressProfiles {
    /// Parses and validates the file text: JSON, the schema, then the cross-profile rules. Every refusal names the
    /// problem; the caller aborts startup.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let value: serde_json::Value =
            serde_json::from_str(raw).context("the egress profiles file is not valid JSON")?;
        check_image_keys(&value)?;
        validate(SchemaKind::EgressProfiles, &value)
            .map_err(|e| anyhow::anyhow!("egress profiles file failed validation: {e}"))?;
        let file: File = serde_json::from_value(value).context("egress profiles file failed validation")?;
        check_bindings(&file.profiles)?;
        Ok(EgressProfiles { profiles: file.profiles })
    }

    /// Reads and parses the file at `path`; an error names the path.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading the egress profiles file {}", path.display()))?;
        Self::parse(&raw).with_context(|| format!("loading the egress profiles file {}", path.display()))
    }

    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    /// The number of profiles.
    pub fn len(&self) -> usize {
        self.profiles.len()
    }

    /// The binding of tool `name`, whatever image it names (used by the registry PUT warning and `resolve`).
    pub fn binding_for(&self, tool: &str) -> Option<(&Profile, &Binding)> {
        self.profiles
            .iter()
            .find_map(|p| p.tools.iter().find(|b| b.name == tool).map(|b| (p, b)))
    }

    /// The profile a tool call runs under. Binding is by name first; the image string must then be equal.
    pub fn resolve(&self, name: &str, image: &str) -> Resolution<'_> {
        match self.binding_for(name) {
            None => Resolution::None,
            Some((p, b)) if b.binds(image) => Resolution::Bound(p),
            Some((p, _)) => Resolution::ImageMismatch(p),
        }
    }

    /// `resolve`, in the owned form the tool-call path carries.
    pub fn gate(&self, name: &str, image: &str) -> EgressGate {
        match self.resolve(name, image) {
            Resolution::None => EgressGate::Unbound,
            Resolution::Bound(p) => EgressGate::Bound {
                profile: p.name.clone(),
                requires_approval: p.requires_approval,
                posture: p.posture(),
            },
            Resolution::ImageMismatch(p) => EgressGate::ImageMismatch { profile: p.name.clone() },
        }
    }

    /// One WARN text per bound image that has no `@sha256:` digest, in file order.
    pub fn digest_warnings(&self) -> Vec<String> {
        self.profiles
            .iter()
            .flat_map(|p| p.tools.iter().flat_map(move |b| b.images.iter().map(move |i| (p, b, i))))
            .filter(|(_, _, i)| !digest_pinned(i))
            .map(|(p, b, i)| {
                format!(
                    "egress profile '{}' binds tool '{}' to image '{i}' which is not digest-pinned (no @sha256:): a \
                     mutable tag can be repointed, and the binding then follows the new image",
                    p.name, b.name
                )
            })
            .collect()
    }

    /// One INFO text per binding that lists more than one image: a reminder that every listed image gets the profile.
    pub fn multi_image_lines(&self) -> Vec<String> {
        self.profiles
            .iter()
            .flat_map(|p| p.tools.iter().map(move |b| (p, b)))
            .filter(|(_, b)| b.images.len() > 1)
            .map(|(p, b)| {
                format!(
                    "egress profile '{}' binds tool '{}' to {} images; remove the old one once the rollout is done",
                    p.name,
                    b.name,
                    b.images.len()
                )
            })
            .collect()
    }

    /// One startup INFO line per profile, in file order.
    pub fn summary_lines(&self) -> Vec<String> {
        self.profiles
            .iter()
            .map(|p| {
                let tools: Vec<String> = p.tools.iter().map(|b| format!("{}={}", b.name, b.images.join("|"))).collect();
                let caps: Vec<&str> = p.capabilities.iter().map(|c| c.as_str()).collect();
                format!(
                    "egress profile name={} tools=[{}] dns={} capabilities=[{}] ping={} requires_approval={}",
                    p.name,
                    tools.join(","),
                    p.dns.as_str(),
                    caps.join(","),
                    p.ping,
                    p.requires_approval
                )
            })
            .collect()
    }
}

/// Logs a loaded or reloaded file: one WARN per unpinned image, one INFO per profile, one INFO per binding of several images.
pub fn log_loaded(profiles: &EgressProfiles) {
    for w in profiles.digest_warnings() {
        tracing::warn!("{w}");
    }
    for line in profiles.summary_lines().into_iter().chain(profiles.multi_image_lines()) {
        tracing::info!("{line}");
    }
}

/// One WARN text per row that requires a binding and that no binding names: `tools` are the registry tools that declare
/// `network: "profile"` (key: the name), `sandboxes` the `network: profile` sandboxes (key: `sandbox:<name>`). Callers pass only
/// declaring rows, in name order; tools first. A name bound to another image is not named here (its calls fail the image check,
/// which the PUT warning and the refusal already say).
pub fn unbound_declared_lines(profiles: &EgressProfiles, tools: &[&str], sandboxes: &[&str]) -> Vec<String> {
    let tools = tools.iter().filter(|t| profiles.binding_for(t).is_none()).map(|t| {
        format!("tool '{t}' declares network: profile but no egress profile binds it; its calls are refused until one does")
    });
    let sandboxes = sandboxes
        .iter()
        .filter(|s| profiles.binding_for(&format!("sandbox:{s}")).is_none())
        .map(|s| {
            format!(
                "sandbox '{s}' has network: profile but no egress profile binds 'sandbox:{s}'; its calls are refused until one does"
            )
        });
    tools.chain(sandboxes).collect()
}

/// The one shared, swappable copy of the loaded profiles. Every reader takes a `snapshot` per decision, so one decision never
/// mixes two versions of the file; the reload loop `install`s a new version for every later snapshot.
#[derive(Debug, Clone, Default)]
pub struct EgressProfilesHandle(Arc<RwLock<Arc<EgressProfiles>>>);

impl EgressProfilesHandle {
    /// The profiles in force now. The returned `Arc` stays valid (and unchanged) across a later `install`.
    pub fn snapshot(&self) -> Arc<EgressProfiles> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replaces the profiles every later `snapshot` returns.
    pub fn install(&self, profiles: Arc<EgressProfiles>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = profiles;
    }
}

impl From<Arc<EgressProfiles>> for EgressProfilesHandle {
    fn from(p: Arc<EgressProfiles>) -> Self {
        Self(Arc::new(RwLock::new(p)))
    }
}

impl From<EgressProfiles> for EgressProfilesHandle {
    fn from(p: EgressProfiles) -> Self {
        Arc::new(p).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DIGEST: &str = "ghcr.io/x/nmap@sha256:1111111111111111111111111111111111111111111111111111111111111111";

    fn file(profiles: serde_json::Value) -> String {
        json!({ "profiles": profiles }).to_string()
    }

    fn nmap(profile: &str, tool: &str, image: &str) -> serde_json::Value {
        json!({"name": profile, "tools": [{"name": tool, "image": image}]})
    }

    #[test]
    fn unbound_declared_lines_name_only_declared_rows_without_a_binding() {
        let p = EgressProfiles::parse(&file(json!([
            {"name": "scan", "tools": [{"name": "bound", "image": DIGEST}, {"name": "box", "image": DIGEST},
                                       {"name": "sandbox:boxed", "image": DIGEST}]}
        ])))
        .unwrap();
        assert_eq!(
            unbound_declared_lines(&p, &["a_tool", "bound", "z_tool"], &["box", "boxed"]),
            vec![
                "tool 'a_tool' declares network: profile but no egress profile binds it; its calls are refused until one does",
                "tool 'z_tool' declares network: profile but no egress profile binds it; its calls are refused until one does",
                "sandbox 'box' has network: profile but no egress profile binds 'sandbox:box'; its calls are refused until one does",
            ],
            "a bound tool is not named; a sandbox is looked up under sandbox:<name>, never its bare name; order is kept"
        );
        assert!(unbound_declared_lines(&EgressProfiles::default(), &[], &[]).is_empty());
    }

    #[test]
    fn parse_accepts_the_documented_shape_and_applies_the_defaults() {
        let p = EgressProfiles::parse(&file(json!([nmap("scan", "nmap_scan", DIGEST)]))).unwrap();
        let (profile, binding) = p.binding_for("nmap_scan").expect("bound");
        assert_eq!(profile.name, "scan");
        assert_eq!(binding.images, vec![DIGEST.to_string()], "a single image is a one-entry list");
        assert_eq!(profile.dns, DnsMode::Restricted, "dns defaults to restricted");
        assert!(profile.capabilities.is_empty() && !profile.ping && !profile.requires_approval && !profile.net_raw());
        let full = EgressProfiles::parse(&file(json!([{
            "name": "raw", "tools": [{"name": "nmap_raw", "image": DIGEST}], "dns": "cluster",
            "capabilities": ["NET_RAW"], "ping": true, "requires_approval": true
        }])))
        .unwrap();
        let (profile, _) = full.binding_for("nmap_raw").unwrap();
        assert_eq!(profile.dns, DnsMode::Cluster);
        assert!(profile.net_raw() && profile.ping && profile.requires_approval);
        assert_eq!(full.binding_for("other"), None, "an unbound name has no binding");
        assert!(EgressProfiles::parse(&file(json!([]))).unwrap().is_empty(), "an empty file is valid and empty");
        assert!(!full.is_empty());
    }

    #[test]
    fn parse_refuses_every_invalid_file_with_a_message_naming_the_problem() {
        // (input, a substring the error must contain)
        let two_tools = |a: &str, b: &str| {
            json!([{"name": "p", "tools": [{"name": "t", "image": a}, {"name": "t", "image": b}]}])
        };
        let cases: Vec<(String, &str)> = vec![
            ("not json".to_string(), "not valid JSON"),
            ("{".to_string(), "not valid JSON"),
            ("[]".to_string(), "is not of type"),
            (json!({}).to_string(), "is a required property"),
            (file(json!([nmap("Bad", "t", "i")])), "does not match the pattern"),
            (file(json!([nmap("a".repeat(64).as_str(), "t", "i")])), "is longer than 63 characters"),
            (file(json!([nmap("p", "T", "i")])), "does not match the pattern"),
            (file(json!([nmap("p", "t", "has space")])), "does not match the pattern"),
            (file(json!([{"name": "p", "tools": []}])), "has fewer than 1 items"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "image": "i"}], "capabilities": ["NET_ADMIN"]}])),
             "is not one of"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "image": "i"}],
                          "capabilities": ["NET_RAW", "NET_RAW"]}])),
             "has duplicate items"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "image": "i"}], "dns": "public"}])),
             "is not one of"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "image": "i"}], "hostNetwork": true}])),
             "('hostNetwork' was unexpected)"),
            (file(json!([nmap("p", "t", "i"), nmap("p", "u", "j")])), "egress profile name 'p' is listed twice"),
            (file(json!([nmap("p", "t", "i"), nmap("q", "t", "j")])),
             "tool 't' is bound by two egress profiles ('p' with image 'i' and 'q' with image 'j')"),
            (file(json!([nmap("p", "t", "i"), nmap("q", "t", "i")])),
             "tool 't' is bound by two egress profiles ('p' with image 'i' and 'q' with image 'i')"),
            (file(two_tools("i", "i")), "lists the binding {name: 't', image: 'i'} twice"),
            (file(two_tools("i", "j")), "binds tool 't' to two images ('i' and 'j'); list both in one binding's images"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "image": "i", "images": ["j"]}]}])),
             "egress profile 'p' binding for tool 't' sets both image and images; use one"),
            (file(json!([{"name": "p", "tools": [{"name": "t"}]}])), "is not valid under any of the allowed shapes"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "images": []}]}])), "has fewer than 1 items"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "images": (0..9).map(|n| format!("i{n}")).collect::<Vec<_>>()}]}])),
             "has more than 8 items"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "images": ["i", "i"]}]}])), "has duplicate items"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "images": ["has space"]}]}])), "does not match the pattern"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "images": [3]}]}])), "is not of type"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "images": ["i", "j"]}]},
                         {"name": "q", "tools": [{"name": "t", "images": ["k"]}]}])),
             "tool 't' is bound by two egress profiles ('p' with images 'i', 'j' and 'q' with image 'k')"),
            (file(json!([{"name": "p", "tools": [{"name": "t", "images": ["i", "j"]}, {"name": "t", "image": "k"}]}])),
             "egress profile 'p' binds tool 't' in two bindings; list every image in one binding's images"),
        ];
        for (raw, needle) in cases {
            let err = EgressProfiles::parse(&raw).expect_err(&raw).to_string();
            assert!(err.contains(needle), "{raw}\n  expected {needle:?}\n  got      {err:?}");
        }
        // Control: dropping the duplicate makes the same shape valid.
        assert!(EgressProfiles::parse(&file(json!([nmap("p", "t", "i"), nmap("q", "u", "i")]))).is_ok());
    }

    #[test]
    fn parse_accepts_images_and_resolves_every_listed_image() {
        let p = EgressProfiles::parse(&file(json!([
            {"name": "roll", "tools": [{"name": "t", "images": ["img:a", "img:b"]}]},
            nmap("one", "u", "img:u")
        ])))
        .unwrap();
        let (profile, binding) = p.binding_for("t").unwrap();
        assert_eq!(binding.images, vec!["img:a".to_string(), "img:b".to_string()]);
        assert_eq!(p.resolve("t", "img:a"), Resolution::Bound(profile));
        assert_eq!(p.resolve("t", "img:b"), Resolution::Bound(profile));
        assert_eq!(p.resolve("t", "img:c"), Resolution::ImageMismatch(profile));
        assert_eq!(p.resolve("t", "img:u"), Resolution::ImageMismatch(profile), "another binding's image binds nothing");
        assert_eq!(p.binding_for("u").unwrap().1.images, vec!["img:u".to_string()]);
        assert!(binding.binds("img:b") && !binding.binds("img:") && !binding.binds("img:a "));
        assert_eq!(binding.describe(), "images 'img:a', 'img:b'");
        assert_eq!(p.binding_for("u").unwrap().1.describe(), "image 'img:u'");
        assert_eq!(
            p.multi_image_lines(),
            vec!["egress profile 'roll' binds tool 't' to 2 images; remove the old one once the rollout is done".to_string()]
        );
        // The same binding written with `image` or a one-entry `images` is the same profile.
        assert_eq!(
            EgressProfiles::parse(&file(json!([nmap("one", "u", "img:u")]))).unwrap(),
            EgressProfiles::parse(&file(json!([{"name": "one", "tools": [{"name": "u", "images": ["img:u"]}]}]))).unwrap()
        );
        // Eight images is the most.
        let eight: Vec<String> = (0..8).map(|n| format!("i{n}")).collect();
        assert!(EgressProfiles::parse(&file(json!([{"name": "p", "tools": [{"name": "t", "images": eight}]}]))).is_ok());
    }

    #[test]
    fn load_reads_a_file_and_names_the_path_when_it_is_unreadable_or_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("profiles.json");
        std::fs::write(&ok, file(json!([nmap("scan", "nmap_scan", DIGEST)]))).unwrap();
        assert!(EgressProfiles::load(&ok).unwrap().binding_for("nmap_scan").is_some());
        let missing = dir.path().join("absent.json");
        let err = format!("{:#}", EgressProfiles::load(&missing).unwrap_err());
        assert!(err.contains("absent.json") && err.contains("reading"), "{err}");
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{\"profiles\": 3}").unwrap();
        let err = format!("{:#}", EgressProfiles::load(&bad).unwrap_err());
        assert!(err.contains("bad.json") && err.contains("validation"), "{err}");
    }

    #[test]
    fn digest_warnings_flag_only_unpinned_images() {
        let p = EgressProfiles::parse(&file(json!([
            nmap("pinned", "a", DIGEST),
            nmap("tagged", "b", "ghcr.io/x/nmap:7.95"),
            {"name": "mixed", "tools": [{"name": "c", "image": DIGEST}, {"name": "d", "image": "tool:e2e"}]},
            {"name": "roll", "tools": [{"name": "e", "images": [DIGEST, "tool:next"]}]}
        ])))
        .unwrap();
        assert_eq!(
            p.digest_warnings(),
            vec![
                "egress profile 'tagged' binds tool 'b' to image 'ghcr.io/x/nmap:7.95' which is not digest-pinned \
                 (no @sha256:): a mutable tag can be repointed, and the binding then follows the new image"
                    .to_string(),
                "egress profile 'mixed' binds tool 'd' to image 'tool:e2e' which is not digest-pinned \
                 (no @sha256:): a mutable tag can be repointed, and the binding then follows the new image"
                    .to_string(),
                "egress profile 'roll' binds tool 'e' to image 'tool:next' which is not digest-pinned \
                 (no @sha256:): a mutable tag can be repointed, and the binding then follows the new image"
                    .to_string(),
            ]
        );
        assert!(EgressProfiles::default().digest_warnings().is_empty());
        // An empty or short digest is not a pin.
        for bad in ["x/y@sha256:", "x/y@sha256:abc", &format!("x/y@sha256:{}", "g".repeat(64))] {
            let p = EgressProfiles::parse(&file(json!([nmap("p", "t", bad)]))).unwrap();
            assert_eq!(p.digest_warnings().len(), 1, "{bad}");
        }
    }

    #[test]
    fn summary_lines_name_every_field_of_every_profile() {
        let p = EgressProfiles::parse(&file(json!([
            {"name": "raw", "tools": [{"name": "nmap_raw", "image": "i1"}, {"name": "nmap_udp", "image": "i2"}],
             "dns": "cluster", "capabilities": ["NET_RAW"], "ping": true, "requires_approval": true},
            nmap("plain", "t", "i3"),
            {"name": "roll", "tools": [{"name": "r", "images": ["i4", "i5"]}]}
        ])))
        .unwrap();
        assert_eq!(
            p.summary_lines(),
            vec![
                "egress profile name=raw tools=[nmap_raw=i1,nmap_udp=i2] dns=cluster capabilities=[NET_RAW] \
                 ping=true requires_approval=true"
                    .to_string(),
                "egress profile name=plain tools=[t=i3] dns=restricted capabilities=[] ping=false \
                 requires_approval=false"
                    .to_string(),
                "egress profile name=roll tools=[r=i4|i5] dns=restricted capabilities=[] ping=false \
                 requires_approval=false"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn resolve_table() {
        let p = EgressProfiles::parse(&file(json!([
            nmap("scan", "nmap_scan", "img:1"),
            {"name": "multi", "tools": [{"name": "a", "image": "img:a"}, {"name": "b", "image": "img:b"}]}
        ])))
        .unwrap();
        assert_eq!(p.resolve("nmap_scan", "img:1"), Resolution::Bound(p.binding_for("nmap_scan").unwrap().0));
        assert_eq!(p.resolve("a", "img:a"), Resolution::Bound(p.binding_for("a").unwrap().0));
        assert_eq!(p.resolve("b", "img:b"), Resolution::Bound(p.binding_for("b").unwrap().0));
        // Name matches, image differs by one character, by tag, by digest, by a trailing space and by case.
        for image in ["img:2", "img:1 ", "IMG:1", "img", "img:1@sha256:00", ""] {
            assert_eq!(
                p.resolve("nmap_scan", image),
                Resolution::ImageMismatch(p.binding_for("nmap_scan").unwrap().0),
                "{image:?}"
            );
        }
        // The image of ANOTHER binding does not bind this name; an unbound name never resolves, whatever the image.
        assert_eq!(p.resolve("a", "img:b"), Resolution::ImageMismatch(p.binding_for("a").unwrap().0));
        assert_eq!(p.resolve("other", "img:1"), Resolution::None, "binding is by name first");
        assert_eq!(p.resolve("nmap_scan2", "img:1"), Resolution::None, "no prefix matching");
        assert_eq!(p.binding_for("a").map(|(prof, _)| prof.name.as_str()), Some("multi"));
        assert_eq!(EgressProfiles::default().resolve("nmap_scan", "img:1"), Resolution::None);
    }

    #[test]
    fn gate_maps_resolution_to_the_owned_form() {
        let p = EgressProfiles::parse(&file(json!([
            {"name": "gated", "tools": [{"name": "a", "image": "i"}], "requires_approval": true},
            nmap("open", "b", "j")
        ])))
        .unwrap();
        let posture = |name: &str| p.binding_for(name).unwrap().0.posture();
        assert_eq!(
            p.gate("a", "i"),
            EgressGate::Bound { profile: "gated".into(), requires_approval: true, posture: posture("a") }
        );
        assert_eq!(
            p.gate("b", "j"),
            EgressGate::Bound { profile: "open".into(), requires_approval: false, posture: posture("b") }
        );
        assert_eq!(p.gate("a", "i").posture(), Some(posture("a").as_str()));
        assert_eq!(p.gate("a", "x").posture(), None);
        assert_eq!(posture("a").len(), 16);
        assert_ne!(posture("a"), posture("b"));
        // The posture is content-derived: equal for two parses, changed by every pod-level field, unaffected by the bindings.
        let one = |extra: serde_json::Value, tools: serde_json::Value| {
            let mut prof = json!({"name": "p", "tools": tools});
            for (k, v) in extra.as_object().unwrap() {
                prof[k] = v.clone();
            }
            EgressProfiles::parse(&file(json!([prof]))).unwrap().profiles[0].posture()
        };
        let t1 = json!([{"name": "t", "image": "i"}]);
        let base = one(json!({}), t1.clone());
        assert_eq!(base, one(json!({}), t1.clone()));
        assert_eq!(base, one(json!({}), json!([{"name": "t", "images": ["i", "j"]}, {"name": "u", "image": "k"}])));
        assert_eq!(base, one(json!({"dns": "restricted", "ping": false}), t1.clone()), "explicit defaults");
        for changed in [
            json!({"ping": true}),
            json!({"dns": "cluster"}),
            json!({"capabilities": ["NET_RAW"]}),
            json!({"requires_approval": true}),
        ] {
            assert_ne!(base, one(changed.clone(), t1.clone()), "{changed}");
        }
        assert_eq!(
            changed_message("nmap_scan"),
            "the operator's egress profile for 'nmap_scan' changed while this call was being started; call the tool again"
        );
        assert_eq!(p.gate("a", "x"), EgressGate::ImageMismatch { profile: "gated".into() });
        assert_eq!(p.gate("zzz", "i"), EgressGate::Unbound);
        assert_eq!(EgressGate::default(), EgressGate::Unbound);
        assert_eq!(
            mismatch_message("a", "gated"),
            "tool 'a' is bound to egress profile 'gated' but its registered image differs from the operator's binding"
        );
    }

    #[test]
    fn handle_snapshot_survives_an_install() {
        let h = EgressProfilesHandle::from(EgressProfiles::parse(&file(json!([nmap("scan", "t", "i1")]))).unwrap());
        let shared = h.clone();
        let before = h.snapshot();
        shared.install(Arc::new(EgressProfiles::parse(&file(json!([nmap("scan", "t", "i2")]))).unwrap()));
        assert_eq!(before.resolve("t", "i1"), Resolution::Bound(before.binding_for("t").unwrap().0), "an old snapshot is unchanged");
        let after = h.snapshot();
        assert_eq!(after.resolve("t", "i2"), Resolution::Bound(after.binding_for("t").unwrap().0), "a clone shares the install");
        assert!(matches!(after.resolve("t", "i1"), Resolution::ImageMismatch(_)));
        assert!(EgressProfilesHandle::default().snapshot().is_empty());
    }
}
