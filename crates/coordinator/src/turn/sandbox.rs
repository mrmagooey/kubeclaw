//! `kubeclaw/sandbox_exec` (docs/specs/2026-11-26-v2-sandbox-exec.md): one model-facing tool that runs a
//! model-written argv in an operator-registered sandbox.
//!
//! The listing (`offer`) takes ONE snapshot of every granted sandbox; the `ToolSource::Sandbox` it is carried by holds it for the whole
//! turn. Admission resolves the call's argv against the snapshot entry (`prepare`), the approval gate digests that entry's settings
//! with the call (`canonical`), and dispatch builds the synthetic Job row and the executor spec from the SAME entry (`job_row`,
//! `executor_spec`), after checking that the stored sandbox still matches (`fingerprint`).

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::registry::RunAs;
use serde_json::{json, Value};
use uuid::Uuid;

use super::tools::{authorize_sandbox, ToolArgsCheck, ToolSource, VisibleTool};
use super::TurnContext;
use crate::jobs::exec_template as et;
use crate::jobs::{JobRunner, SandboxJob, SandboxNetwork, ToolManifestRow};

/// The model-facing name of the one tool. Cycle 3 keeps it.
pub const SANDBOX_EXEC_TOOL: &str = "kubeclaw/sandbox_exec";
/// At most this many sandboxes are offered per turn.
pub const MAX_OFFERED: usize = 16;
/// At most this many per-sandbox authorization checks run per listing (name order), whatever is granted.
pub const MAX_AUTHORIZATION_CHECKS: usize = 64;
/// At most this many allowed commands are listed per sandbox in the tool description.
pub const MAX_LISTED_COMMANDS: usize = 20;
/// Refusal texts (model-visible).
pub const NO_SUCH_SANDBOX: &str = "no such sandbox";
/// Why a call to the tool on a turn that was not offered it is refused (`<tool> is not offered on this turn: <reason>`). Computed
/// from the deployment switch and the turn's kind only: the last one covers grants, the channel ceiling, task-scoped hiding, network
/// readiness and listing errors alike, so nothing about a sandbox the principal may not use is revealed.
pub const SANDBOX_SWITCHED_OFF: &str = "sandbox execution is switched off in this deployment";
pub const SANDBOX_NO_USER: &str = "no user is present on this turn to answer an approval";
pub const SANDBOX_NOT_IN_RUN: &str = "it is not offered in this run";
pub const SANDBOX_NONE_AVAILABLE: &str = "no sandbox you may use is available here";
/// A task-scoped sandbox or volume outside a background run (TW4): the whole model-visible text.
pub const BACKGROUND_ONLY: &str = "available only in background runs";
/// A task-scoped sandbox in a context without a conversation.
pub const NEEDS_CONVERSATION: &str = "this sandbox needs a conversation";
pub const SANDBOX_CHANGED: &str = "the sandbox changed; ask again";
pub const GUARD_CHANGED_SANDBOX: &str = "a guard may not change the sandbox";
pub const CALL_TOO_LARGE: &str = "this call is too large to show for approval (raise KUBECLAW_APPROVAL_MAX_ARGS_BYTES or send less stdin)";
pub const POLICY_MISSING: &str = crate::jobs::SANDBOX_POLICY_MISSING;
/// The default working directory.
pub const DEFAULT_CWD: &str = "/work";

/// Which commands a sandbox allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Commands {
    Allowlist(Vec<String>),
    Any,
}

/// The `limits` of a sandbox, as registered (the admin route stores them with every default applied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub timeout_seconds: u32,
    pub cpu: String,
    pub memory: String,
    pub output_max_bytes: u64,
    pub work_mib: u32,
}

/// The registered approval mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Never,
    Always,
    /// Once per resolved argv[0] per warm pod (needs `warm`); `always` whenever warm sandboxes are off.
    FirstUse,
}

impl Approval {
    pub fn as_str(self) -> &'static str {
        match self {
            Approval::Never => "never",
            Approval::Always => "always",
            Approval::FirstUse => "first_use",
        }
    }
}

/// Whose pod a warm sandbox is: one per conversation (the default), or one per background task, shared by its sibling runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmScope {
    Conversation,
    Task,
}

impl WarmScope {
    pub fn as_str(self) -> &'static str {
        match self {
            WarmScope::Conversation => "conversation",
            WarmScope::Task => "task",
        }
    }
}

/// The `warm` block of a sandbox, defaults applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Warm {
    pub idle_seconds: u64,
    pub max_seconds: u64,
    pub scope: WarmScope,
}

/// One offered sandbox, as it was when the turn listed its tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxEntry {
    pub name: String,
    pub description: String,
    pub approval: Approval,
    /// `Some` for a warm sandbox (only while warm sandboxes are switched on: see `with_warm_switch`).
    pub warm: Option<Warm>,
    /// Set by admission on the narrowed per-call copy when the gate was skipped because the call's argv[0] was in the approved list
    /// of this warm row at gate time. Part of neither the fingerprint nor the canonical string.
    pub preapproved_row: Option<uuid::Uuid>,
    pub network: SandboxNetwork,
    pub credentials: Vec<String>,
    pub runtime_class: Option<String>,
    pub image: String,
    pub commands: Commands,
    pub limits: Limits,
    pub run_as: Option<RunAs>,
    /// A bound egress profile (`network: profile`) that requires approval, as of the listing.
    pub profile_requires_approval: bool,
    /// The managed volumes the sandbox mounts (docs/specs/2026-11-26-v2-managed-volumes.md V4); empty = none.
    pub volumes: Vec<kubeclaw_store::volume::VolumeDecl>,
    /// A warm sandbox clears `/work/out` before each command and exports what the command left there (only while exports are
    /// configured: see `with_export_switch`). Not part of the fingerprint: it changes nothing the command may do or run as.
    pub export: bool,
}

/// The payload of `ToolSource::Sandbox`: the offered sandboxes by name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SandboxSnapshot {
    pub entries: BTreeMap<String, SandboxEntry>,
}

impl SandboxSnapshot {
    /// The snapshot narrowed to one entry: what the approval gate is handed for a call, so the reasons it states are that call's.
    pub fn only(&self, name: &str) -> SandboxSnapshot {
        SandboxSnapshot { entries: self.entries.get(name).map(|e| (name.to_string(), e.clone())).into_iter().collect() }
    }
}

/// The `warm` block of a stored row: `scope` is `conversation` (default) or `task`; an unset task `max_seconds` reads the task default.
fn warm_from_manifest(w: Option<&Value>) -> Result<Option<Warm>, String> {
    let w = match w {
        None | Some(Value::Null) => return Ok(None),
        Some(w) => w,
    };
    let scope = match w.get("scope") {
        None | Some(Value::Null) => WarmScope::Conversation,
        Some(Value::String(s)) if s == "conversation" => WarmScope::Conversation,
        Some(Value::String(s)) if s == "task" => WarmScope::Task,
        Some(_) => return Err("warm.scope is invalid".into()),
    };
    let field = |key: &str, default: u64| match w.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("warm.{key} is invalid")),
    };
    let default_max = match scope {
        WarmScope::Conversation => crate::admin::sandbox_routes::DEFAULT_WARM_MAX_SECONDS,
        WarmScope::Task => crate::admin::sandbox_routes::DEFAULT_WARM_TASK_MAX_SECONDS,
    };
    Ok(Some(Warm {
        idle_seconds: field("idle_seconds", kubeclaw_store::warm_sandbox::DEFAULT_IDLE_SECONDS)?,
        max_seconds: field("max_seconds", default_max)?,
        scope,
    }))
}

fn u32_field(v: &Value, key: &str) -> Result<u32, String> {
    v.get(key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).ok_or_else(|| format!("limits.{key} is missing or invalid"))
}

impl SandboxEntry {
    /// Reads a stored sandbox. A row that does not parse is `Err` (never offered, never run): fail closed.
    pub fn from_manifest(m: &kubeclaw_store::sandbox::SandboxManifest) -> Result<SandboxEntry, String> {
        let network = match m.network.as_str() {
            "none" => SandboxNetwork::None,
            "broker" => SandboxNetwork::Broker,
            "profile" => SandboxNetwork::Profile,
            other => return Err(format!("unknown network mode {other:?}")),
        };
        let approval = match m.approval.as_str() {
            "always" => Approval::Always,
            "first_use" => Approval::FirstUse,
            "never" => Approval::Never,
            other => return Err(format!("unknown approval mode {other:?}")),
        };
        let warm = warm_from_manifest(m.warm.as_ref())?;
        // Fail closed on a hand-edited row the admin route would have refused.
        if warm.is_some() && !m.credentials.is_empty() {
            return Err("a warm sandbox may not hold credentials".into());
        }
        if warm.is_some_and(|w| w.scope == WarmScope::Conversation) && !m.volumes.is_empty() {
            return Err("a conversation-scoped warm sandbox may not mount volumes".into());
        }
        if approval == Approval::FirstUse && warm.is_none() {
            return Err("approval first_use needs a warm block".into());
        }
        let commands = match m.commands.get("mode").and_then(Value::as_str) {
            Some("any") => {
                if approval == Approval::FirstUse {
                    return Err("approval first_use is refused with commands.mode any".into());
                }
                Commands::Any
            }
            Some("allowlist") => {
                let allow: Vec<String> = m
                    .commands
                    .get("allow")
                    .and_then(Value::as_array)
                    .ok_or("commands.allow is missing")?
                    .iter()
                    .map(|v| v.as_str().map(str::to_string).ok_or("commands.allow holds a non-string"))
                    .collect::<Result<_, _>>()?;
                if allow.is_empty() {
                    return Err("commands.allow is empty".into());
                }
                if approval == Approval::FirstUse {
                    if let Some(i) = allow.iter().find(|p| crate::admin::sandbox_routes::is_interpreter(p)) {
                        return Err(format!("approval first_use is refused with the interpreter {i:?} in commands.allow"));
                    }
                }
                // A hand-edited row is re-checked with the admin route's rule: it fails closed.
                if let Some(bad) = allow.iter().find(|p| !crate::admin::sandbox_routes::is_command_path(p)) {
                    return Err(format!("commands.allow entry {bad:?} is not a valid absolute command path"));
                }
                Commands::Allowlist(allow)
            }
            _ => return Err("commands.mode is missing or unknown".into()),
        };
        let l = &m.limits;
        let limits = Limits {
            timeout_seconds: u32_field(l, "timeout_seconds")?,
            cpu: l.get("cpu").and_then(Value::as_str).ok_or("limits.cpu is missing")?.to_string(),
            memory: l.get("memory").and_then(Value::as_str).ok_or("limits.memory is missing")?.to_string(),
            output_max_bytes: l.get("output_max_bytes").and_then(Value::as_u64).ok_or("limits.output_max_bytes is missing")?,
            work_mib: u32_field(l, "work_mib")?,
        };
        if limits.timeout_seconds == 0 {
            return Err("limits.timeout_seconds is zero".into());
        }
        Ok(SandboxEntry {
            name: m.name.clone(),
            description: m.description.clone(),
            approval,
            warm,
            preapproved_row: None,
            network,
            credentials: m.credentials.clone(),
            runtime_class: m.runtime_class.clone(),
            image: m.image.clone(),
            commands,
            limits,
            run_as: m.run_as,
            profile_requires_approval: false,
            volumes: m.volumes.clone(),
            export: m.export,
        })
    }

    /// Everything a stored sandbox contributes to what a call may do and run as, except its description and the operator's egress
    /// binding. Equal fingerprints mean the sandbox the call was approved against is the sandbox that would run it.
    pub fn fingerprint(&self) -> String {
        let mut v = json!({
            "name": self.name,
            "image": self.image,
            "network": self.network.as_str(),
            "credentials": self.credentials,
            "runtime_class": self.runtime_class,
            "approval": self.approval_mode(),
            "warm": self.warm_json(),
            "commands": self.commands_json(),
            "limits": self.limits_json(),
            "run_as": self.run_as_json(),
        });
        // Only when there are volumes: a sandbox without them fingerprints exactly as before.
        if !self.volumes.is_empty() {
            v["volumes"] = json!(self.volumes);
        }
        super::approval::canonical_args(&v)
    }

    /// The entry as it behaves under the `KUBECLAW_SANDBOX_WARM` switch: off, a warm sandbox is a per-call one and
    /// `first_use` is `always`. Applied wherever an entry is read from the store (listing and the dispatch re-check), so the fingerprint
    /// and the approved settings state what actually runs.
    pub fn with_warm_switch(mut self, on: bool) -> Self {
        if !on {
            self.warm = None;
            if self.approval == Approval::FirstUse {
                self.approval = Approval::Always;
            }
        }
        self
    }

    /// The entry as it behaves with exports configured on the install (`on`) or not: off, nothing is cleared or exported.
    pub fn with_export_switch(mut self, on: bool) -> Self {
        if !on {
            self.export = false;
        }
        self
    }

    /// Whether a call to this entry goes through the approval gate (before the profile's own `requires_approval`): `first_use` is gated
    /// unless admission recorded a pre-approval for this call.
    pub fn gated(&self) -> bool {
        match self.approval {
            Approval::Never => false,
            Approval::Always => true,
            Approval::FirstUse => self.preapproved_row.is_none(),
        }
    }

    /// Whether this is a warm sandbox whose pod belongs to a background task rather than a conversation.
    pub fn task_scoped(&self) -> bool {
        self.warm.is_some_and(|w| w.scope == WarmScope::Task)
    }

    /// `scope` appears only for a task sandbox, so a conversation sandbox fingerprints exactly as it always did.
    fn warm_json(&self) -> Value {
        let Some(w) = self.warm else { return Value::Null };
        let mut v = json!({"idle_seconds": w.idle_seconds, "max_seconds": w.max_seconds});
        if w.scope == WarmScope::Task {
            v["scope"] = json!(w.scope.as_str());
        }
        v
    }

    fn commands_json(&self) -> Value {
        match &self.commands {
            Commands::Any => json!({"mode": "any"}),
            Commands::Allowlist(a) => json!({"mode": "allowlist", "allow": a}),
        }
    }

    fn limits_json(&self) -> Value {
        json!({
            "timeout_seconds": self.limits.timeout_seconds,
            "cpu": self.limits.cpu,
            "memory": self.limits.memory,
            "output_max_bytes": self.limits.output_max_bytes,
            "work_mib": self.limits.work_mib,
        })
    }

    fn run_as_json(&self) -> Value {
        self.run_as.map(|r| json!({"uid": r.uid, "gid": r.gid})).unwrap_or(Value::Null)
    }

    fn approval_mode(&self) -> &'static str {
        self.approval.as_str()
    }

    /// The synthetic Job row of a call. Built from this entry alone, never persisted, never looked up by name.
    pub fn job_row(&self, argv0: &str, job_timeout_seconds: u32) -> ToolManifestRow {
        let row_name = format!("sandbox-{}", self.name);
        // Credentials reach a Job only for broker and profile; a `none` row carries none and the runner refuses one that does.
        let credentials = if self.network == SandboxNetwork::None { Vec::new() } else { self.credentials.clone() };
        ToolManifestRow {
            name: row_name,
            image: self.image.clone(),
            description: self.description.clone(),
            args_json_schema: json!({"type": "object"}),
            credentials,
            resources: json!({
                "requests": {"cpu": self.limits.cpu, "memory": self.limits.memory},
                "limits": {"cpu": self.limits.cpu, "memory": self.limits.memory},
            }),
            timeout_seconds: i32::try_from(job_timeout_seconds).unwrap_or(i32::MAX),
            needs_workspace: false,
            uses: Default::default(),
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            user_services: false,
            requires_approval: false,
            parallel_safe: false,
            scratch_mib: None,
            run_as: self.run_as,
            shm_mib: None,
            exec: Some(json!({"argv": [argv0]})),
            sandbox: Some(SandboxJob {
                name: self.name.clone(),
                network: self.network,
                egress_name: format!("sandbox:{}", self.name),
                runtime_class: self.runtime_class.clone(),
                work_mib: self.limits.work_mib,
            }),
            volumes: self.volumes.clone(),
            network: None,
        }
    }
}

/// A call after argv resolution: what is approved and what runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    /// The effective working directory (the default `/work` when the call named none).
    pub cwd: String,
    /// The effective timeout: the call's, lowered to the sandbox's when it asked for more.
    pub timeout_seconds: u32,
}

fn list_commands(allow: &[String]) -> String {
    let mut s = allow.iter().take(MAX_LISTED_COMMANDS).cloned().collect::<Vec<_>>().join(", ");
    if allow.len() > MAX_LISTED_COMMANDS {
        s.push_str(&format!(" and {} more", allow.len() - MAX_LISTED_COMMANDS));
    }
    s
}

/// The model's argv[0] as echoed in a refusal: at most 200 characters, then `…`.
fn echo(s: &str) -> String {
    match s.char_indices().nth(200) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The argv[0] rule. Allowlist: an exact entry, or a bare name equal to exactly one entry's basename (which is then REPLACED by that
/// absolute path). Any: an absolute path.
fn resolve_argv0(entry: &SandboxEntry, argv0: &str) -> Result<String, String> {
    match &entry.commands {
        Commands::Any => {
            if argv0.starts_with('/') {
                Ok(argv0.to_string())
            } else {
                Err("use an absolute path; this sandbox has no PATH lookup".to_string())
            }
        }
        Commands::Allowlist(allow) => {
            if allow.iter().any(|a| a == argv0) {
                return Ok(argv0.to_string());
            }
            let listing = list_commands(allow);
            let shown = echo(argv0);
            if argv0.contains('/') || argv0.is_empty() {
                return Err(format!("`{shown}` is not an allowed command in sandbox {}; allowed commands: {listing}", entry.name));
            }
            let matches: Vec<&String> = allow.iter().filter(|a| basename(a) == argv0).collect();
            match matches.as_slice() {
                [one] => Ok((*one).clone()),
                [] => Err(format!("`{shown}` is not an allowed command in sandbox {}; allowed commands: {listing}", entry.name)),
                several => Err(format!(
                    "`{shown}` matches several allowed commands in sandbox {} ({}); use one absolute path; allowed commands: {listing}",
                    entry.name,
                    several.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                )),
            }
        }
    }
}

/// A `cwd` is absolute, lexically under `/work` or `/tmp`, with no `..` segment.
fn check_cwd(cwd: &str) -> Result<(), String> {
    if cwd.contains('\0') {
        return Err("cwd may not contain a NUL byte".into());
    }
    if !cwd.starts_with('/') {
        return Err("cwd must be an absolute path under /work or /tmp".into());
    }
    if cwd.split('/').any(|seg| seg == "..") {
        return Err("cwd may not contain a \"..\" segment".into());
    }
    let under = |root: &str| cwd == root || cwd.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'));
    if !(under("/work") || under("/tmp")) {
        return Err("cwd must be under /work or /tmp".into());
    }
    Ok(())
}

/// S4, S8, S9 on the FINAL arguments (after the schema check and any guard rewrite). `Err` is the model-visible refusal text; nothing has
/// been approved or started when it returns.
pub fn prepare(entry: &SandboxEntry, arguments: &Value) -> Result<Prepared, String> {
    let argv_in = arguments
        .get("argv")
        .and_then(Value::as_array)
        .ok_or("argv must be an array of strings")?;
    if argv_in.is_empty() || argv_in.len() > et::MAX_ARGV_ITEMS {
        return Err(format!("argv must have between 1 and {} elements", et::MAX_ARGV_ITEMS));
    }
    let mut argv = Vec::with_capacity(argv_in.len());
    let mut total = 0usize;
    for (i, v) in argv_in.iter().enumerate() {
        let s = v.as_str().ok_or("argv must be an array of strings")?;
        if s.contains('\0') {
            return Err(format!("argv[{i}] may not contain a NUL byte"));
        }
        if s.len() > et::MAX_ARG_BYTES {
            return Err(format!("argv[{i}] is {} bytes; the limit is {}", s.len(), et::MAX_ARG_BYTES));
        }
        total += s.len();
        argv.push(s.to_string());
    }
    if total > et::MAX_ARGV_BYTES {
        return Err(format!("argv is {total} bytes in total; the limit is {}", et::MAX_ARGV_BYTES));
    }
    argv[0] = resolve_argv0(entry, &argv[0])?;

    let stdin = match arguments.get("stdin") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if s.contains('\0') {
                return Err("stdin may not contain a NUL byte".into());
            }
            if s.len() > et::MAX_STDIN_BYTES {
                return Err(format!("stdin is {} bytes; the limit is {}", s.len(), et::MAX_STDIN_BYTES));
            }
            Some(s.clone())
        }
        Some(_) => return Err("stdin must be a string".into()),
    };
    let cwd = match arguments.get("cwd") {
        None | Some(Value::Null) => DEFAULT_CWD.to_string(),
        Some(Value::String(c)) => {
            check_cwd(c)?;
            c.clone()
        }
        Some(_) => return Err("cwd must be a string".into()),
    };
    let timeout_seconds = match arguments.get("timeout_seconds") {
        None | Some(Value::Null) => entry.limits.timeout_seconds,
        Some(v) => {
            let t = v.as_u64().filter(|t| *t >= 1).ok_or("timeout_seconds must be a positive integer")?;
            u32::try_from(t).unwrap_or(u32::MAX).min(entry.limits.timeout_seconds)
        }
    };
    let prepared = Prepared { argv, stdin, cwd, timeout_seconds };
    et::check_spec_size(&executor_spec(entry, &prepared)).map_err(|e| e.0)?;
    Ok(prepared)
}

/// The Job deadline of a call: the effective timeout, at least the 2 seconds an executor needs to report a timeout (E12).
pub fn job_timeout_seconds(p: &Prepared) -> u32 {
    p.timeout_seconds.max(2)
}

/// E12 applied to the Job deadline: the executor's own timeout leaves `max(5 s, 10 %)` for it to report.
pub fn exec_timeout_seconds(job_deadline: u32) -> u64 {
    let d = u64::from(job_deadline);
    d.saturating_sub((d / 10).max(5)).max(1)
}

/// The executor spec document (v1, E9) of a call.
pub fn executor_spec(entry: &SandboxEntry, p: &Prepared) -> Value {
    et::executor_spec(&et::Rendered {
        argv: p.argv.clone(),
        stdin: p.stdin.clone(),
        cwd: p.cwd.clone(),
        timeout_ms: exec_timeout_seconds(job_timeout_seconds(p)).saturating_mul(1000),
        output_max_bytes: entry.limits.output_max_bytes,
    })
}

/// The canonical string the approval gate digests and shows.
pub fn canonical(entry: &SandboxEntry, p: &Prepared) -> String {
    let mut v = json!({
        "sandbox": entry.name,
        "argv": p.argv,
        "stdin": p.stdin,
        "cwd": p.cwd,
        "timeout_seconds": p.timeout_seconds,
        "settings": {
            "image": entry.image,
            "network": entry.network.as_str(),
            "credentials": entry.credentials,
            "runtime_class": entry.runtime_class,
            "approval": entry.approval_mode(),
            "warm": entry.warm_json(),
            // Everything else a call runs with: an operator widening any of it after the approval forces a fresh approval.
            "run_as": entry.run_as_json(),
            "limits": entry.limits_json(),
            "commands": entry.commands_json(),
        },
    });
    if !entry.volumes.is_empty() {
        v["settings"]["volumes"] = json!(entry.volumes);
    }
    super::approval::canonical_args(&v)
}

/// `arguments.sandbox` as a string, whatever else the arguments are (S17: authorization reads it before the schema check).
pub fn named(arguments: &Value) -> Option<&str> {
    arguments.get("sandbox").and_then(Value::as_str)
}

// ---------- the offer ----------

/// What the listing needs besides the turn's context: the `KUBECLAW_SANDBOX_EXEC` switch and the runner (network readiness, egress).
#[derive(Clone, Copy)]
pub struct SandboxOffer<'a> {
    pub enabled: bool,
    /// `KUBECLAW_SANDBOX_WARM`: off, warm sandboxes are described and run per call and `first_use` is `always`.
    pub warm: bool,
    /// Run file exports are configured: off, no warm sandbox clears or exports `/work/out`.
    pub exports: bool,
    /// An approval is reachable for the context being listed: `user_present` for a turn; for a background run's restart the value
    /// decided once at admission (the run's own context has no user, but its parked approvals reach the one who started it).
    pub approval_reachable: bool,
    pub jobs: &'a dyn JobRunner,
    /// Managed volumes are usable here (`volume::available`): `KUBECLAW_VOLUMES` and the runner's probe. Tools and sandboxes declaring
    /// volumes are offered only when it is true (V13).
    pub volumes: bool,
    /// The task the listed tools will run under when `ctx` has none yet: an admission listing of a BACKGROUND run passes the run's scope
    /// task (the parent task of a capability's run, the run's own id otherwise), so the run is offered what it will be allowed to call.
    pub scope_task: Option<Uuid>,
}

fn input_schema(names: &[String]) -> Value {
    json!({
        "type": "object",
        "properties": {
            "sandbox": {"type": "string", "enum": names, "description": "Which sandbox to run the command in."},
            "argv": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "maxItems": et::MAX_ARGV_ITEMS,
                "description": "The program and its arguments, one element each. There is no shell: pipes, redirects and expansions do not exist unless you run a shell yourself.",
            },
            "stdin": {"type": "string", "description": "Text fed to the program's standard input."},
            "cwd": {"type": "string", "description": "Working directory: an absolute path under /work or /tmp. Default /work."},
            "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Lower than the sandbox's own limit, never higher."},
        },
        "required": ["sandbox", "argv"],
        "additionalProperties": false,
    })
}

/// A duration for the model: `15 min`, `1 h`, `90 s`.
fn human_seconds(s: u64) -> String {
    if s % 3600 == 0 {
        format!("{} h", s / 3600)
    } else if s % 60 == 0 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

/// What a warm sandbox that exports says about `/work/out`.
pub const EXPORT_SENTENCE: &str = "/work/out/ is emptied before each command; files your command leaves there are exported after it and listed in \
     the result (they can be read later outside this conversation's tools), then removed. Keep files you need between calls elsewhere in /work.";

/// What a sandbox says about its state, per sandbox.
fn state_sentence(e: &SandboxEntry, scopes: &BTreeMap<String, String>) -> String {
    let mut out = match e.warm {
        // A task volume at /work: the pod's own files are not the ones that persist (the volume's own sentence is folded in here). Any
        // other volume at /work (a read-only deployment claim) keeps its own sentence and nothing persists.
        Some(w) if w.scope == WarmScope::Task && work_is_task(e, scopes) => {
            "Processes do not persist between calls; files in /work persist for this task.".to_string()
        }
        Some(_) if e.volumes.iter().any(|v| v.path == "/work") => "Processes do not persist between calls.".to_string(),
        Some(w) => format!(
            "Files in /work persist between calls in this {} (up to {} idle, {} total); processes do not.",
            if w.scope == WarmScope::Task { "task" } else { "conversation" },
            human_seconds(w.idle_seconds),
            human_seconds(w.max_seconds)
        ),
        // A volume at /work keeps its files: its own sentence (volume.rs) says so, and the fresh-container text would contradict it.
        None if e.volumes.iter().any(|v| v.path == "/work") => String::new(),
        None => "Every call starts a fresh container: files written to /work are lost when the call ends.".to_string(),
    };
    if e.warm.is_some() && e.export {
        out.push(' ');
        out.push_str(EXPORT_SENTENCE);
    }
    match e.approval {
        Approval::Never => {}
        Approval::Always => out.push_str(" Commands are approved on every call."),
        Approval::FirstUse => out.push_str(" Each command is approved the first time it is used in this sandbox (then it runs without approval until the sandbox is replaced)."),
    }
    out
}

/// Whether the volume at `/work` is a task volume.
fn work_is_task(e: &SandboxEntry, scopes: &BTreeMap<String, String>) -> bool {
    e.volumes.iter().any(|v| v.path == "/work" && scopes.get(&v.class).map(String::as_str) == Some("task"))
}

/// The declarations whose own sentence the description adds: a warm task sandbox's task volume at `/work` is already in its state sentence.
fn sentence_decls(e: &SandboxEntry, scopes: &BTreeMap<String, String>) -> Vec<kubeclaw_store::volume::VolumeDecl> {
    let folded = e.warm.is_some_and(|w| w.scope == WarmScope::Task) && work_is_task(e, scopes);
    e.volumes.iter().filter(|v| !(folded && v.path == "/work")).cloned().collect()
}

fn description(entries: &BTreeMap<String, SandboxEntry>, scopes: &BTreeMap<String, String>) -> String {
    let mut out = String::from(
        "Run a command in one of the sandboxes below. Each sandbox says whether files in /work persist between calls; only standard output \
         and error come back, and a non-zero exit is reported as an error. There is no shell.\nSandboxes:\n",
    );
    for e in entries.values() {
        let commands = match &e.commands {
            Commands::Any => "any program in the image (absolute paths)".to_string(),
            Commands::Allowlist(allow) => format!("allowed commands: {}", list_commands(allow)),
        };
        let tail = format!("{}{}", state_sentence(e, scopes), super::volume::sentences(&sentence_decls(e, scopes), scopes));
        out.push_str(&format!("- {} (network: {}): {} -- {} {}\n", e.name, e.network.as_str(), e.description, commands, tail.trim()));
    }
    out
}

/// Whether any sandbox or volume class is task-scoped: when none is, a listing under a scope task shows nothing more than one without.
pub async fn any_task_scoped(pool: &sqlx::PgPool) -> anyhow::Result<bool> {
    let rows = kubeclaw_store::sandbox::list(pool).await?;
    if rows.iter().any(|r| r.warm.as_ref().and_then(|w| w.get("scope")).and_then(Value::as_str) == Some("task")) {
        return Ok(true);
    }
    Ok(!kubeclaw_store::volume::task_class_names(pool).await?.is_empty())
}

/// [`task_refusal`] for `entry`: a sandbox that is not task-scoped is never refused by it.
pub fn task_refusal_for(entry: &SandboxEntry, ctx: &TurnContext) -> Option<&'static str> {
    entry.task_scoped().then(|| task_refusal(ctx)).flatten()
}

/// The call-time rule for a task-scoped sandbox (TW4): a background run with a scope task and a conversation. `None` = allowed.
pub fn task_refusal(ctx: &TurnContext) -> Option<&'static str> {
    if ctx.scope_task().is_none() {
        Some(BACKGROUND_ONLY)
    } else if ctx.conversation.0.is_nil() {
        Some(NEEDS_CONVERSATION)
    } else {
        None
    }
}

/// Whether the listing skips this stored sandbox for `ctx` before asking the policy anything: a task-scoped warm sandbox, or one declaring
/// a task class, outside a background run. A warm switch that is off makes the sandbox per call (it keeps only its volumes' rule).
fn hidden_from(scope_task: Option<Uuid>, row: &kubeclaw_store::sandbox::SandboxManifest, warm: bool, task_classes: &HashSet<String>) -> bool {
    if scope_task.is_some() {
        return false;
    }
    super::volume::hides_task_classes(None, &row.volumes, task_classes)
        || SandboxEntry::from_manifest(row).is_ok_and(|e| e.with_warm_switch(warm).task_scoped())
}

/// The listing of S18, after the `KUBECLAW_SANDBOX_EXEC` switch and the approval-reachable rule, in this order: per-sandbox authorization
/// in name order, stopping once `MAX_OFFERED` are granted, then network readiness for the `none` ones. `None` when nothing remains.
pub async fn offer(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    offer: SandboxOffer<'_>,
) -> anyhow::Result<Option<VisibleTool>> {
    // A failing listing (the store, a policy error) must never fail the turn's whole tool list: no sandbox tool, the other tools stay.
    match offer_inner(pool, policy, ctx, offer).await {
        Ok(tool) => Ok(tool),
        Err(e) => {
            tracing::error!(error = ?e, "listing the sandbox tool failed: it is not offered");
            Ok(None)
        }
    }
}

async fn offer_inner(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    offer: SandboxOffer<'_>,
) -> anyhow::Result<Option<VisibleTool>> {
    if !offer.enabled || !offer.approval_reachable {
        return Ok(None);
    }
    let mut granted = Vec::new();
    let mut volume_asked = std::collections::HashMap::new();
    let rows = kubeclaw_store::sandbox::list(pool).await?;
    let task_classes: HashSet<String> = if rows.iter().any(|r| !r.volumes.is_empty()) {
        kubeclaw_store::volume::task_class_names(pool).await?.into_iter().collect()
    } else {
        HashSet::new()
    };
    // Only rows that reach the policy count against the check budget: a hidden task sandbox costs nothing.
    let mut checks = 0usize;
    for row in rows {
        if granted.len() >= MAX_OFFERED {
            break;
        }
        if checks >= MAX_AUTHORIZATION_CHECKS {
            tracing::warn!("sandbox listing stopped after {MAX_AUTHORIZATION_CHECKS} checks");
            break;
        }
        let scope_task = ctx.scope_task().or(offer.scope_task);
        if hidden_from(scope_task, &row, offer.warm, &task_classes) {
            continue;
        }
        checks += 1;
        if authorize_sandbox(policy, ctx, &row.name, None).await?
            && super::volume::listed(policy, ctx, scope_task, &row.volumes, offer.volumes, &mut volume_asked, &task_classes).await?
        {
            granted.push(row);
        }
    }
    if granted.is_empty() {
        return Ok(None);
    }
    let mut ready: Option<bool> = None;
    let mut entries = BTreeMap::new();
    for row in &granted {
        let mut entry = match SandboxEntry::from_manifest(row) {
            Ok(e) => e.with_warm_switch(offer.warm).with_export_switch(offer.exports),
            Err(why) => {
                tracing::warn!(sandbox = %row.name, error = %why, "a stored sandbox does not parse: it is not offered");
                continue;
            }
        };
        if entry.network == SandboxNetwork::None {
            let up = match ready {
                Some(r) => r,
                None => {
                    let r = offer.jobs.sandbox_network_ready().await;
                    ready = Some(r);
                    r
                }
            };
            if !up {
                continue;
            }
        }
        if entry.network == SandboxNetwork::Profile {
            if let crate::egress::EgressGate::Bound { requires_approval, .. } = offer.jobs.egress_gate(&entry.job_row("/", 2)) {
                entry.profile_requires_approval = requires_approval;
            }
        }
        entries.insert(entry.name.clone(), entry);
    }
    if entries.is_empty() {
        return Ok(None);
    }
    let names: Vec<String> = entries.keys().cloned().collect();
    let scopes = super::volume::scopes_of(pool, entries.values().flat_map(|e| e.volumes.iter())).await?;
    Ok(Some(VisibleTool {
        name: SANDBOX_EXEC_TOOL.to_string(),
        description: description(&entries, &scopes),
        input_schema: input_schema(&names),
        source: ToolSource::Sandbox(SandboxSnapshot { entries }),
        args_check: ToolArgsCheck::default(),
        output_check: ToolArgsCheck::default(),
        output_schema: None,
    }))
}

// ---------- the metric ----------

static EXEC_TOTAL: Mutex<BTreeMap<(String, &'static str), u64>> = Mutex::new(BTreeMap::new());

/// `kubeclaw_sandbox_exec_total{sandbox,outcome}`: `outcome` is `ok`, `nonzero`, `timeout`, `busy` (a warm sandbox stayed busy), `refused` (before a Job: a rule of the
/// platform) or `denied` (a decision about this principal: authorization, a guard, the approval gate). `sandbox` is a registered name,
/// or `unknown` for a name that is not one (a model-chosen name is never a label).
pub fn record(sandbox: &str, outcome: &'static str) {
    *EXEC_TOTAL.lock().unwrap_or_else(|p| p.into_inner()).entry((sandbox.to_string(), outcome)).or_insert(0) += 1;
}

/// The counter for one label set.
pub fn exec_total(sandbox: &str, outcome: &str) -> u64 {
    EXEC_TOTAL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|((s, o), _)| s == sandbox && *o == outcome)
        .map(|(_, n)| *n)
        .sum()
}

static WARM_STARTS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static WARM_STOPS: Mutex<BTreeMap<(String, &'static str), u64>> = Mutex::new(BTreeMap::new());
/// Per `scope` label (`conversation` or `task`): the busy-pod waits and the seconds they took.
static WARM_WAITS: Mutex<BTreeMap<&'static str, (u64, f64)>> = Mutex::new(BTreeMap::new());
static WARM_ACTIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The `reason` label values of `kubeclaw_sandbox_warm_stops_total`; anything else counts as `other`.
const STOP_REASONS: [&str; 12] = ["idle", "expired", "changed", "failed", "erased", "lease", "network", "principal", "orphan", "disabled", "task_ended", "volume_erased"];

/// `kubeclaw_sandbox_warm_starts_total{sandbox}`: a warm pod was created for a sandbox.
pub fn record_warm_start(sandbox: &str) {
    *WARM_STARTS.lock().unwrap_or_else(|p| p.into_inner()).entry(sandbox.to_string()).or_insert(0) += 1;
}

/// `kubeclaw_sandbox_warm_stops_total{sandbox,reason}`: a row was removed after its pod is gone (labelled with the reason stored when it went `stopping`).
pub fn record_warm_stop(sandbox: &str, reason: &str) {
    let reason = STOP_REASONS.iter().find(|r| **r == reason).copied().unwrap_or("other");
    *WARM_STOPS.lock().unwrap_or_else(|p| p.into_inner()).entry((sandbox.to_string(), reason)).or_insert(0) += 1;
}

/// `kubeclaw_sandbox_warm_waits_total{scope}` and `kubeclaw_sandbox_warm_wait_seconds_total{scope}`: a call waited `waited` for a busy pod
/// (`scope` is `task`; anything else counts as `conversation`).
pub fn record_warm_wait(scope: &str, waited: std::time::Duration) {
    let scope = if scope == "task" { "task" } else { "conversation" };
    let mut waits = WARM_WAITS.lock().unwrap_or_else(|p| p.into_inner());
    let entry = waits.entry(scope).or_insert((0, 0.0));
    entry.0 += 1;
    entry.1 += waited.as_secs_f64();
}

pub fn warm_waits(scope: &str) -> u64 {
    WARM_WAITS.lock().unwrap_or_else(|p| p.into_inner()).get(scope).map_or(0, |w| w.0)
}

pub fn warm_wait_seconds(scope: &str) -> f64 {
    WARM_WAITS.lock().unwrap_or_else(|p| p.into_inner()).get(scope).map_or(0.0, |w| w.1)
}

/// `kubeclaw_sandbox_warm_active`: the live (non-stopping) rows the last sweep saw.
pub fn set_warm_active(n: u64) {
    WARM_ACTIVE.store(n, std::sync::atomic::Ordering::SeqCst);
}

pub fn warm_starts(sandbox: &str) -> u64 {
    WARM_STARTS.lock().unwrap_or_else(|p| p.into_inner()).get(sandbox).copied().unwrap_or(0)
}

pub fn warm_stops(sandbox: &str, reason: &str) -> u64 {
    WARM_STOPS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|((s, r), _)| s == sandbox && *r == reason)
        .map(|(_, n)| *n)
        .sum()
}

pub fn warm_active() -> u64 {
    WARM_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
}

/// The Prometheus text exposition of the sandbox families: `kubeclaw_sandbox_exec_total` and the warm counters and gauge.
pub fn render() -> String {
    let mut out = String::from(
        "# HELP kubeclaw_sandbox_exec_total kubeclaw/sandbox_exec calls by sandbox and outcome.\n# TYPE kubeclaw_sandbox_exec_total counter\n",
    );
    for ((sandbox, outcome), n) in EXEC_TOTAL.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        let sandbox = super::agent::run_metrics::escape_label_value(sandbox);
        out.push_str(&format!("kubeclaw_sandbox_exec_total{{sandbox=\"{sandbox}\",outcome=\"{outcome}\"}} {n}\n"));
    }
    out.push_str("# HELP kubeclaw_sandbox_warm_starts_total Warm sandbox pods started, by sandbox.\n# TYPE kubeclaw_sandbox_warm_starts_total counter\n");
    for (sandbox, n) in WARM_STARTS.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        let sandbox = super::agent::run_metrics::escape_label_value(sandbox);
        out.push_str(&format!("kubeclaw_sandbox_warm_starts_total{{sandbox=\"{sandbox}\"}} {n}\n"));
    }
    out.push_str("# HELP kubeclaw_sandbox_warm_stops_total Warm sandbox stops, by sandbox and reason; counted when the row is removed after its pod is gone.\n# TYPE kubeclaw_sandbox_warm_stops_total counter\n");
    for ((sandbox, reason), n) in WARM_STOPS.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        let sandbox = super::agent::run_metrics::escape_label_value(sandbox);
        out.push_str(&format!("kubeclaw_sandbox_warm_stops_total{{sandbox=\"{sandbox}\",reason=\"{reason}\"}} {n}\n"));
    }
    let waits = WARM_WAITS.lock().unwrap_or_else(|p| p.into_inner());
    out.push_str("# HELP kubeclaw_sandbox_warm_waits_total Calls that waited for a busy warm sandbox, by scope.\n# TYPE kubeclaw_sandbox_warm_waits_total counter\n");
    for (scope, (n, _)) in waits.iter() {
        out.push_str(&format!("kubeclaw_sandbox_warm_waits_total{{scope=\"{scope}\"}} {n}\n"));
    }
    out.push_str("# HELP kubeclaw_sandbox_warm_wait_seconds_total Seconds calls spent waiting for a busy warm sandbox, by scope.\n# TYPE kubeclaw_sandbox_warm_wait_seconds_total counter\n");
    for (scope, (_, seconds)) in waits.iter() {
        out.push_str(&format!("kubeclaw_sandbox_warm_wait_seconds_total{{scope=\"{scope}\"}} {seconds}\n"));
    }
    drop(waits);
    out.push_str("# HELP kubeclaw_sandbox_warm_active Live warm sandbox rows at the last sweep of this process.\n# TYPE kubeclaw_sandbox_warm_active gauge\n");
    out.push_str(&format!("kubeclaw_sandbox_warm_active {}\n", warm_active()));
    out
}

/// How a dispatched result counts: a timeout (the executor's `timed_out`, or the Job's), a non-zero exit or any error result, or ok.
pub fn result_outcome(result: &crate::jobs::JobResult) -> &'static str {
    use crate::jobs::JobResult;
    match result {
        JobResult::Timeout => "timeout",
        JobResult::Error { stderr_tail, .. }
            if [
                crate::jobs::SANDBOX_REFUSED,
                crate::jobs::SANDBOX_POLICY_MISSING,
                super::SCOPE_POLICY_FAILED_REFUSAL,
                super::SCOPE_TARGET_DENIED_REFUSAL,
            ]
            .contains(&stderr_tail.as_str()) =>
        {
            "refused"
        }
        JobResult::Error { .. } => "nonzero",
        JobResult::Ok(v) => {
            let facts = v.get("_meta").and_then(|m| m.get("kubeclaw/exec"));
            if facts.and_then(|f| f.get("timed_out")).and_then(Value::as_bool) == Some(true) {
                "timeout"
            } else if super::hooks::result_is_error(v) || facts.and_then(|f| f.get("exit_code")).and_then(Value::as_i64).is_some_and(|c| c != 0) {
                "nonzero"
            } else {
                "ok"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(commands: Commands) -> SandboxEntry {
        SandboxEntry {
            name: "box".into(),
            description: "a box".into(),
            approval: Approval::Always,
            warm: None,
            preapproved_row: None,
            network: SandboxNetwork::None,
            credentials: vec![],
            runtime_class: None,
            image: "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            commands,
            limits: Limits { timeout_seconds: 60, cpu: "1".into(), memory: "512Mi".into(), output_max_bytes: 262_144, work_mib: 256 },
            run_as: None,
            profile_requires_approval: false,
            volumes: vec![],
            export: true,
        }
    }

    fn allow(items: &[&str]) -> SandboxEntry {
        entry(Commands::Allowlist(items.iter().map(|s| s.to_string()).collect()))
    }

    fn argv(e: &SandboxEntry, a: Value) -> Result<Vec<String>, String> {
        prepare(e, &json!({"sandbox": "box", "argv": a})).map(|p| p.argv)
    }

    #[test]
    fn an_exact_entry_and_a_unique_basename_resolve_to_the_absolute_path() {
        let e = allow(&["/bin/cat", "/usr/bin/jq"]);
        assert_eq!(argv(&e, json!(["/bin/cat", "-n"])).unwrap(), ["/bin/cat", "-n"]);
        assert_eq!(argv(&e, json!(["jq", ".a"])).unwrap(), ["/usr/bin/jq", ".a"]);
    }

    #[test]
    fn a_disallowed_ambiguous_or_relative_command_is_refused_with_the_allowed_list() {
        let e = allow(&["/bin/cat", "/usr/bin/cat", "/usr/bin/jq"]);
        let none = argv(&e, json!(["rm"])).unwrap_err();
        assert!(none.contains("not an allowed command") && none.contains("/usr/bin/jq"), "{none}");
        let several = argv(&e, json!(["cat"])).unwrap_err();
        assert!(several.contains("matches several") && several.contains("/bin/cat, /usr/bin/cat"), "{several}");
        assert!(argv(&e, json!(["/bin/rm"])).is_err());
        assert!(argv(&e, json!(["bin/cat"])).is_err(), "a relative path with a slash is not a basename");
        assert!(argv(&e, json!([""])).is_err());
    }

    #[test]
    fn the_allowed_list_in_a_refusal_is_capped() {
        let many: Vec<String> = (0..25).map(|i| format!("/bin/c{i}")).collect();
        let e = entry(Commands::Allowlist(many));
        let err = argv(&e, json!(["nope"])).unwrap_err();
        assert!(err.contains("/bin/c19") && !err.contains("/bin/c20") && err.contains("and 5 more"), "{err}");
    }

    #[test]
    fn any_mode_requires_an_absolute_path() {
        let e = entry(Commands::Any);
        assert_eq!(argv(&e, json!(["/anything/at/all", "x"])).unwrap()[0], "/anything/at/all");
        assert_eq!(argv(&e, json!(["ls"])).unwrap_err(), "use an absolute path; this sandbox has no PATH lookup");
        assert_eq!(argv(&e, json!(["./ls"])).unwrap_err(), "use an absolute path; this sandbox has no PATH lookup");
    }

    #[test]
    fn nul_and_the_size_bounds_are_refused() {
        let e = entry(Commands::Any);
        assert!(argv(&e, json!(["/bin/x", "a\u{0}b"])).unwrap_err().contains("NUL"));
        assert!(argv(&e, json!(["/bin/x", "a".repeat(et::MAX_ARG_BYTES + 1)])).unwrap_err().contains("limit"));
        let big: Vec<String> = std::iter::once("/bin/x".to_string()).chain((0..9).map(|_| "a".repeat(et::MAX_ARG_BYTES))).collect();
        assert!(argv(&e, json!(big)).unwrap_err().contains("in total"));
        assert!(argv(&e, json!([])).is_err());
        let too_many: Vec<String> = (0..257).map(|_| "/bin/x".to_string()).collect();
        assert!(argv(&e, json!(too_many)).is_err());
        let stdin = |s: String| prepare(&e, &json!({"sandbox": "box", "argv": ["/bin/x"], "stdin": s}));
        assert!(stdin("a".repeat(et::MAX_STDIN_BYTES + 1)).unwrap_err().contains("stdin"));
        assert!(stdin("a\u{0}".into()).is_err());
        assert!(stdin("ok".into()).is_ok());
    }

    #[test]
    fn cwd_is_absolute_lexically_under_work_or_tmp_and_free_of_dotdot() {
        let e = entry(Commands::Any);
        let cwd = |c: &str| prepare(&e, &json!({"sandbox": "box", "argv": ["/bin/x"], "cwd": c})).map(|p| p.cwd);
        assert_eq!(prepare(&e, &json!({"sandbox": "box", "argv": ["/bin/x"]})).unwrap().cwd, "/work");
        for ok in ["/work", "/work/a/b", "/tmp", "/tmp/x"] {
            assert_eq!(cwd(ok).unwrap(), ok);
        }
        for bad in ["work", "/", "/etc", "/workfoo", "/work/../etc", "/tmp/..", "/tmpx", "relative/x", "/work/a\u{0}"] {
            assert!(cwd(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_call_timeout_lowers_but_never_raises() {
        let e = entry(Commands::Any);
        let t = |v: Value| prepare(&e, &json!({"sandbox": "box", "argv": ["/bin/x"], "timeout_seconds": v})).map(|p| p.timeout_seconds);
        assert_eq!(prepare(&e, &json!({"sandbox": "box", "argv": ["/bin/x"]})).unwrap().timeout_seconds, 60);
        assert_eq!(t(json!(10)).unwrap(), 10);
        assert_eq!(t(json!(3600)).unwrap(), 60);
        assert!(t(json!(0)).is_err());
        assert!(t(json!("x")).is_err());
    }

    #[test]
    fn the_executor_timeout_follows_the_exec_template_rule() {
        assert_eq!(exec_timeout_seconds(60), 54);
        assert_eq!(exec_timeout_seconds(30), 25);
        assert_eq!(exec_timeout_seconds(2), 1);
        assert_eq!(exec_timeout_seconds(3600), 3240);
        let e = entry(Commands::Any);
        let p = prepare(&e, &json!({"sandbox": "box", "argv": ["/bin/x"], "timeout_seconds": 1})).unwrap();
        assert_eq!(job_timeout_seconds(&p), 2);
        assert_eq!(executor_spec(&e, &p)["timeout_ms"], 1000);
    }

    #[test]
    fn the_canonical_string_shows_the_resolved_argv_and_every_setting() {
        let mut e = allow(&["/usr/bin/jq"]);
        e.runtime_class = Some("gvisor".into());
        e.credentials = vec!["cred".into()];
        e.run_as = Some(RunAs { uid: 1000, gid: 2000 });
        let p = prepare(&e, &json!({"sandbox": "box", "argv": ["jq", "."], "stdin": "{}"})).unwrap();
        let v: Value = serde_json::from_str(&canonical(&e, &p)).unwrap();
        assert_eq!(v["argv"], json!(["/usr/bin/jq", "."]));
        assert_eq!((v["cwd"].as_str(), v["stdin"].as_str(), v["sandbox"].as_str(), v["timeout_seconds"].as_u64()), (Some("/work"), Some("{}"), Some("box"), Some(60)));
        assert_eq!(
            v["settings"],
            json!({
                "image": e.image,
                "network": "none",
                "credentials": ["cred"],
                "runtime_class": "gvisor",
                "approval": "always",
                "warm": null,
                "run_as": {"uid": 1000, "gid": 2000},
                "limits": {"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256},
                "commands": {"mode": "allowlist", "allow": ["/usr/bin/jq"]},
            })
        );
        // The unset options are explicit, so dropping one is a change too.
        let plain = allow(&["/bin/cat"]);
        let v: Value = serde_json::from_str(&canonical(&plain, &prepare(&plain, &json!({"sandbox": "box", "argv": ["cat"]})).unwrap())).unwrap();
        assert_eq!((&v["settings"]["run_as"], &v["settings"]["runtime_class"]), (&Value::Null, &Value::Null));
    }

    /// Every field a call is approved or dispatched against, each mutated alone: the fingerprint AND the canonical settings must move.
    type Edit = Box<dyn Fn(&mut SandboxEntry)>;

    fn mutations() -> Vec<(&'static str, Edit)> {
        vec![
            ("name", Box::new(|m| m.name = "other".into())),
            ("image", Box::new(|m| m.image.push('x'))),
            ("network", Box::new(|m| m.network = SandboxNetwork::Broker)),
            ("credentials", Box::new(|m| m.credentials = vec!["c".into()])),
            ("runtime_class", Box::new(|m| m.runtime_class = Some("gvisor".into()))),
            ("approval", Box::new(|m| m.approval = Approval::Never)),
            ("approval first_use", Box::new(|m| m.approval = Approval::FirstUse)),
            ("warm", Box::new(|m| m.warm = Some(Warm { idle_seconds: 60, max_seconds: 600, scope: WarmScope::Conversation }))),
            ("commands mode", Box::new(|m| m.commands = Commands::Any)),
            ("commands allowlist", Box::new(|m| m.commands = Commands::Allowlist(vec!["/bin/sh".into()]))),
            ("commands allowlist extra", Box::new(|m| m.commands = Commands::Allowlist(vec!["/bin/cat".into(), "/bin/ls".into()]))),
            ("limits.timeout_seconds", Box::new(|m| m.limits.timeout_seconds += 1)),
            ("limits.cpu", Box::new(|m| m.limits.cpu = "2".into())),
            ("limits.memory", Box::new(|m| m.limits.memory = "1Gi".into())),
            ("limits.output_max_bytes", Box::new(|m| m.limits.output_max_bytes += 1)),
            ("limits.work_mib", Box::new(|m| m.limits.work_mib += 1)),
            ("run_as", Box::new(|m| m.run_as = Some(RunAs { uid: 1, gid: 1 }))),
        ]
    }

    #[test]
    fn the_fingerprint_moves_with_every_setting_but_not_with_the_description() {
        let base = allow(&["/bin/cat"]);
        let f = base.fingerprint();
        let mut d = base.clone();
        d.description = "other".into();
        assert_eq!(d.fingerprint(), f);
        for (field, edit) in mutations() {
            let mut m = base.clone();
            edit(&mut m);
            assert_ne!(m.fingerprint(), f, "{field} must move the fingerprint");
        }
        let mut uid = base.clone();
        uid.run_as = Some(RunAs { uid: 1, gid: 1 });
        let mut gid = uid.clone();
        gid.run_as = Some(RunAs { uid: 1, gid: 2 });
        assert_ne!(uid.fingerprint(), gid.fingerprint(), "run_as.gid");
    }

    #[test]
    fn the_canonical_string_moves_with_every_setting_but_not_the_description() {
        let base = allow(&["/bin/cat"]);
        let call = Prepared { argv: vec!["/bin/cat".into()], stdin: None, cwd: "/work".into(), timeout_seconds: 60 };
        let canon = |e: &SandboxEntry| canonical(e, &call);
        let c = canon(&base);
        for (field, edit) in mutations() {
            let mut m = base.clone();
            edit(&mut m);
            assert_ne!(canon(&m), c, "{field} must move the approval digest");
        }
        let mut d = base.clone();
        d.description = "other".into();
        assert_eq!(canon(&d), c, "the description is not part of what is approved");
    }

    #[test]
    fn warm_and_first_use_are_part_of_the_fingerprint_and_the_recorded_row_is_not() {
        let mut base = allow(&["/bin/cat"]);
        base.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Conversation });
        base.approval = Approval::FirstUse;
        let f = base.fingerprint();
        let call = Prepared { argv: vec!["/bin/cat".into()], stdin: None, cwd: "/work".into(), timeout_seconds: 60 };
        let c = canonical(&base, &call);
        let v: Value = serde_json::from_str(&c).unwrap();
        assert_eq!((v["settings"]["approval"].as_str(), &v["settings"]["warm"]), (Some("first_use"), &json!({"idle_seconds": 900, "max_seconds": 3600})));
        let mut pre = base.clone();
        pre.preapproved_row = Some(uuid::Uuid::new_v4());
        assert_eq!((pre.fingerprint(), canonical(&pre, &call)), (f, c), "a recorded pre-approval changes neither");
        assert!(base.gated() && !pre.gated(), "first_use is gated unless a pre-approval was recorded");
        let mut always = base.clone();
        always.approval = Approval::Always;
        always.preapproved_row = pre.preapproved_row;
        assert!(always.gated());
    }

    #[test]
    fn a_conversation_sandbox_fingerprints_exactly_as_before() {
        let mut base = allow(&["/bin/cat"]);
        base.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Conversation });
        base.approval = Approval::FirstUse;
        // Computed with the code before the scope existed.
        let before = r#"{"approval":"first_use","commands":{"allow":["/bin/cat"],"mode":"allowlist"},"credentials":[],"image":"registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000","limits":{"cpu":"1","memory":"512Mi","output_max_bytes":262144,"timeout_seconds":60,"work_mib":256},"name":"box","network":"none","run_as":null,"runtime_class":null,"warm":{"idle_seconds":900,"max_seconds":3600}}"#;
        assert_eq!(base.fingerprint(), before);
        let plain = allow(&["/bin/cat"]);
        assert!(plain.fingerprint().ends_with(r#""warm":null}"#), "{}", plain.fingerprint());
    }

    #[test]
    fn a_task_scope_changes_the_fingerprint_and_the_approval_canonical_settings() {
        let mut conv = allow(&["/bin/cat"]);
        conv.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Conversation });
        let mut task = conv.clone();
        task.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Task });
        assert!(task.task_scoped() && !conv.task_scoped() && !allow(&["/bin/cat"]).task_scoped());
        assert_ne!(conv.fingerprint(), task.fingerprint());
        assert!(task.fingerprint().contains(r#""warm":{"idle_seconds":900,"max_seconds":3600,"scope":"task"}"#), "{}", task.fingerprint());
        assert!(!conv.fingerprint().contains("scope"));
        let call = Prepared { argv: vec!["/bin/cat".into()], stdin: None, cwd: "/work".into(), timeout_seconds: 60 };
        let v: Value = serde_json::from_str(&canonical(&task, &call)).unwrap();
        assert_eq!(v["settings"]["warm"], json!({"idle_seconds": 900, "max_seconds": 3600, "scope": "task"}));
        let v: Value = serde_json::from_str(&canonical(&conv, &call)).unwrap();
        assert_eq!(v["settings"]["warm"], json!({"idle_seconds": 900, "max_seconds": 3600}));
        let mut with_vol = task.clone();
        with_vol.volumes = vec![kubeclaw_store::volume::VolumeDecl { class: "scratch".into(), path: "/work".into(), read_only: None }];
        assert_ne!(with_vol.fingerprint(), task.fingerprint(), "volumes change it as before");
    }

    #[test]
    fn from_manifest_reads_the_scope_and_fails_closed() {
        let base = |warm: Value| kubeclaw_store::sandbox::SandboxManifest {
            name: "box".into(),
            image: "img".into(),
            description: "d".into(),
            commands: allow_json(&["/bin/cat"]),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 1024, "work_mib": 16}),
            approval: "always".into(),
            warm: Some(warm),
            run_as: None,
            volumes: vec![],
            export: true,
        };
        let w = |m: &kubeclaw_store::sandbox::SandboxManifest| SandboxEntry::from_manifest(m).unwrap().warm.unwrap();
        assert_eq!(w(&base(json!({"idle_seconds": 120}))).scope, WarmScope::Conversation);
        assert_eq!(w(&base(json!({"scope": "conversation"}))).scope, WarmScope::Conversation);
        assert_eq!(w(&base(json!({"scope": null}))).scope, WarmScope::Conversation);
        let t = w(&base(json!({"scope": "task"})));
        assert_eq!((t.scope, t.max_seconds, t.idle_seconds), (WarmScope::Task, 86_400, 900), "an unset task max_seconds reads the task default");
        assert_eq!(w(&base(json!({"scope": "task", "max_seconds": 7200}))).max_seconds, 7200);
        for bad in [json!({"scope": "x"}), json!({"scope": 1}), json!({"scope": "Task"})] {
            assert!(SandboxEntry::from_manifest(&base(bad.clone())).is_err(), "{bad}");
        }
        let vols = vec![kubeclaw_store::volume::VolumeDecl { class: "scratch".into(), path: "/work".into(), read_only: None }];
        let mut conv_vols = base(json!({"idle_seconds": 120}));
        conv_vols.volumes = vols.clone();
        assert!(SandboxEntry::from_manifest(&conv_vols).is_err(), "a conversation warm sandbox with volumes");
        let mut task_vols = base(json!({"scope": "task"}));
        task_vols.volumes = vols;
        assert!(SandboxEntry::from_manifest(&task_vols).is_ok(), "a task warm sandbox may hold volumes");
        let mut task_creds = base(json!({"scope": "task"}));
        task_creds.credentials = vec!["c".into()];
        assert!(SandboxEntry::from_manifest(&task_creds).is_err(), "a task warm sandbox refuses credentials");
    }

    #[test]
    fn the_export_sentence_shows_only_for_warm_exporting_entries() {
        let scopes = BTreeMap::new();
        let mut e = allow(&["/bin/cat"]);
        e.approval = Approval::Never;
        assert!(!state_sentence(&e, &scopes).contains("/work/out"), "a per-call sandbox never exports");
        e.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Conversation });
        assert_eq!(
            state_sentence(&e, &scopes),
            format!("Files in /work persist between calls in this conversation (up to 15 min idle, 1 h total); processes do not. {EXPORT_SENTENCE}")
        );
        assert_eq!(
            EXPORT_SENTENCE,
            "/work/out/ is emptied before each command; files your command leaves there are exported after it and listed in the result (they \
             can be read later outside this conversation's tools), then removed. Keep files you need between calls elsewhere in /work."
        );
        let off = e.clone().with_export_switch(false);
        assert!(!off.export);
        assert!(!state_sentence(&off, &scopes).contains("/work/out"), "exports not configured");
        assert_eq!(e.clone().with_export_switch(true), e);
        let mut opted_out = e.clone();
        opted_out.export = false;
        assert!(!state_sentence(&opted_out.with_export_switch(true), &scopes).contains("/work/out"), "the sandbox opts out");
        let mut task = e;
        task.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Task });
        assert!(state_sentence(&task, &scopes).ends_with(EXPORT_SENTENCE), "every warm scope");
    }

    #[test]
    fn export_is_not_in_the_fingerprint() {
        let mut e = allow(&["/bin/cat"]);
        e.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Conversation });
        let mut off = e.clone();
        off.export = false;
        assert_eq!(e.fingerprint(), off.fingerprint());
        assert_eq!(e.fingerprint(), e.clone().with_export_switch(false).fingerprint());
    }

    #[test]
    fn the_warm_switch_off_makes_a_warm_sandbox_per_call_and_first_use_always() {
        let mut e = allow(&["/bin/cat"]);
        e.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Conversation });
        e.approval = Approval::FirstUse;
        let off = e.clone().with_warm_switch(false);
        assert_eq!((off.warm, off.approval), (None, Approval::Always));
        assert_eq!(e.clone().with_warm_switch(true), e);
        let mut never = e;
        never.approval = Approval::Never;
        assert_eq!(never.with_warm_switch(false).approval, Approval::Never);
    }

    #[test]
    fn a_manifest_reads_the_warm_block_with_defaults_and_refuses_inconsistent_rows() {
        let base = || kubeclaw_store::sandbox::SandboxManifest {
            name: "box".into(),
            image: "img".into(),
            description: "d".into(),
            commands: allow_json(&["/bin/cat"]),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 1024, "work_mib": 16}),
            approval: "first_use".into(),
            warm: Some(json!({"idle_seconds": 120})),
            run_as: None,
            volumes: vec![],
            export: true,
        };
        let e = SandboxEntry::from_manifest(&base()).unwrap();
        assert_eq!((e.approval, e.warm), (Approval::FirstUse, Some(Warm { idle_seconds: 120, max_seconds: 3600, scope: WarmScope::Conversation })));
        let mut no_warm = base();
        no_warm.warm = None;
        assert!(SandboxEntry::from_manifest(&no_warm).is_err(), "first_use needs warm");
        let mut creds = base();
        creds.credentials = vec!["c".into()];
        assert!(SandboxEntry::from_manifest(&creds).is_err(), "warm refuses credentials");
        let mut bad = base();
        bad.warm = Some(json!({"idle_seconds": "x"}));
        assert!(SandboxEntry::from_manifest(&bad).is_err());
        let mut any = base();
        any.commands = json!({"mode": "any"});
        assert!(SandboxEntry::from_manifest(&any).is_err(), "first_use refuses commands.mode any");
        any.approval = "always".into();
        assert!(SandboxEntry::from_manifest(&any).is_ok(), "any is fine without first_use");
        let mut shell = base();
        shell.commands = allow_json(&["/bin/cat", "/bin/sh"]);
        assert!(SandboxEntry::from_manifest(&shell).is_err(), "first_use refuses an interpreter in the allowlist");
        shell.approval = "always".into();
        assert!(SandboxEntry::from_manifest(&shell).is_ok(), "an interpreter is fine without first_use");
    }

    #[test]
    fn the_description_is_per_sandbox() {
        let mut warm = allow(&["/bin/cat"]);
        warm.name = "w".into();
        warm.warm = Some(Warm { idle_seconds: 900, max_seconds: 3600, scope: WarmScope::Conversation });
        let mut per_call = allow(&["/bin/cat"]);
        per_call.name = "p".into();
        let d = description(&[("w".to_string(), warm), ("p".to_string(), per_call)].into_iter().collect(), &BTreeMap::new());
        assert!(d.contains("Files in /work persist between calls in this conversation (up to 15 min idle, 1 h total); processes do not."), "{d}");
        assert_eq!(d.matches("Every call starts a fresh container").count(), 1, "{d}");
    }

    #[test]
    fn the_warm_metrics_render_and_the_stop_reason_is_a_bounded_label() {
        record_warm_start("unit_w");
        record_warm_stop("unit_w", "idle");
        record_warm_stop("unit_w", "not-a-reason");
        set_warm_active(3);
        assert_eq!((warm_starts("unit_w"), warm_stops("unit_w", "idle"), warm_stops("unit_w", "other")), (1, 1, 1));
        let text = render();
        assert!(text.contains("kubeclaw_sandbox_warm_stops_total{sandbox=\"unit_w\",reason=\"idle\"} 1"), "{text}");
        assert!(text.contains("# TYPE kubeclaw_sandbox_warm_active gauge\nkubeclaw_sandbox_warm_active "), "{text}");
    }

    #[test]
    fn warm_stops_count_the_task_and_volume_reasons() {
        record_warm_stop("unit_reasons", "task_ended");
        record_warm_stop("unit_reasons", "volume_erased");
        assert_eq!(warm_stops("unit_reasons", "task_ended"), 1);
        assert_eq!(warm_stops("unit_reasons", "volume_erased"), 1);
        assert_eq!(warm_stops("unit_reasons", "other"), 0);
    }

    #[test]
    fn the_job_row_has_a_dns_label_name_no_workspace_and_no_credentials_for_none() {
        let mut e = allow(&["/bin/cat"]);
        e.credentials = vec!["cred".into()];
        let row = e.job_row("/bin/cat", 60);
        assert_eq!(row.name, "sandbox-box");
        assert!(row.name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') && row.name.len() <= 63);
        assert!(row.credentials.is_empty() && !row.needs_workspace && row.exec.is_some());
        assert_eq!(row.sandbox.as_ref().unwrap().egress_name, "sandbox:box");
        e.network = SandboxNetwork::Broker;
        assert_eq!(e.job_row("/bin/cat", 60).credentials, ["cred"]);
        assert_eq!(row.resources["limits"], json!({"cpu": "1", "memory": "512Mi"}));
    }

    #[test]
    fn an_echoed_argv0_is_cut_at_two_hundred_characters() {
        let e = allow(&["/bin/cat"]);
        let err = argv(&e, json!(["x".repeat(500)])).unwrap_err();
        assert!(err.contains(&format!("`{}…`", "x".repeat(200))) && !err.contains(&"x".repeat(201)), "{err}");
        let multibyte = argv(&e, json!(["é".repeat(300)])).unwrap_err();
        assert!(multibyte.contains(&format!("`{}…`", "é".repeat(200))), "{multibyte}");
        let short = argv(&e, json!(["nope"])).unwrap_err();
        assert!(short.contains("`nope`") && !short.contains('…'), "{short}");
    }

    #[test]
    fn a_hand_edited_allowlist_row_fails_closed() {
        let good = || kubeclaw_store::sandbox::SandboxManifest {
            name: "box".into(),
            image: "img".into(),
            description: "d".into(),
            commands: allow_json(&["/bin/cat"]),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 1024, "work_mib": 16}),
            approval: "always".into(),
            warm: None,
            run_as: None,
            volumes: vec![],
            export: true,
        };
        assert!(SandboxEntry::from_manifest(&good()).is_ok());
        for bad in ["bin/cat", "/bin/cat/", "/bin//cat", "/bin/./cat", "/bin/../cat", "/bin/c at", "/bin/c\tat", "/bin/c\u{0}at", "/bin/c\u{200b}at", "/", ""] {
            let mut m = good();
            m.commands = allow_json(&["/bin/ls", bad]);
            assert!(SandboxEntry::from_manifest(&m).is_err(), "{bad:?}");
        }
    }

    fn allow_json(items: &[&str]) -> Value {
        json!({"mode": "allowlist", "allow": items})
    }

    #[test]
    fn result_outcomes() {
        use crate::jobs::JobResult;
        let ok = |code: i64, timed_out: bool, is_error: bool| {
            JobResult::Ok(json!({"content": [], "isError": is_error, "_meta": {"kubeclaw/exec": {"exit_code": code, "timed_out": timed_out}}}))
        };
        assert_eq!(result_outcome(&ok(0, false, false)), "ok");
        assert_eq!(result_outcome(&ok(3, false, true)), "nonzero");
        assert_eq!(result_outcome(&ok(-1, true, true)), "timeout");
        assert_eq!(result_outcome(&JobResult::Timeout), "timeout");
        assert_eq!(result_outcome(&JobResult::Error { exit_code: 1, stderr_tail: String::new() }), "nonzero");
        for text in [crate::jobs::SANDBOX_REFUSED, crate::jobs::SANDBOX_POLICY_MISSING] {
            assert_eq!(result_outcome(&JobResult::Error { exit_code: 1, stderr_tail: text.into() }), "refused");
        }
    }

    #[test]
    fn a_sandbox_name_with_an_underscore_gives_a_valid_label_value_and_job_name() {
        let mut e = allow(&["/bin/cat"]);
        e.name = "a_b-c".into();
        let row = e.job_row("/bin/cat", 60);
        assert_eq!(row.name, "sandbox-a_b-c");
        let label_ok = |v: &str| {
            let b = v.as_bytes();
            !v.is_empty() && v.len() <= 63 && b[0].is_ascii_alphanumeric() && b[b.len() - 1].is_ascii_alphanumeric()
                && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        };
        assert!(label_ok(&row.name));
    }
}
