//! `kubeclaw-admin`: the operator CLI for the coordinator's admin surface
//! (architecture §8). A thin HTTP client over `crates/coordinator/src/
//! admin/mod.rs`'s three REST routes -- it opens no database connection,
//! holds no sqlx pool, and re-implements no authentication or
//! authorization. Everything it does, it does by calling the same REST
//! surface an operator could call with curl, so there is exactly one
//! implementation of auth/authz in the system.
//!
//! Deliberately does not import `kubeclaw_coordinator::auth::Credentials`:
//! that type is the server's internal wire format, `Deserialize`-only, and
//! a client has no business coupling to it. The `POST /v1/session` request
//! body is built here with a `serde_json::json!` literal instead -- if the
//! two ever need to differ, one literal breaking is cheaper than a shared
//! type forcing both sides to agree forever.

use std::io::Read;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "kubeclaw-admin",
    about = "Operator CLI for the KubeClaw coordinator's admin surface"
)]
struct Cli {
    /// The coordinator's admin base URL, e.g. http://127.0.0.1:9002.
    /// Required for every command except `openapi --offline`.
    #[arg(long, env = "KUBECLAW_ADMIN_URL")]
    url: Option<String>,

    /// PEM file of an extra CA to trust for an https:// admin URL (the coordinator's optional
    /// listener TLS with a private CA). Without it the built-in web roots apply.
    #[arg(long, env = "KUBECLAW_ADMIN_CA_FILE")]
    ca_file: Option<std::path::PathBuf>,

    /// For list commands: return at most this many rows. Without it every page is fetched and all rows are printed.
    #[arg(long, global = true)]
    limit: Option<u32>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Authenticate a local account and print the session token.
    Login {
        #[arg(long)]
        username: String,
        #[command(flatten)]
        password: LoginPassword,
    },
    /// Authenticate an OIDC ID token (read from stdin) and print the
    /// session token.
    ///
    /// No flags: an ID token is a bearer credential and must never land in
    /// argv, so this command's only input is stdin.
    LoginOidc,
    /// Revoke the given session token server-side (`DELETE /v1/session`).
    ///
    /// The CLI stores no session itself (`login` only prints the token), so
    /// there is no local file to delete: unset your own KUBECLAW_ADMIN_TOKEN.
    Logout(TokenArg),
    /// Print the identity of the caller the given session token belongs to (`id`, `username`; `session show` has the rest).
    Whoami(TokenArg),
    /// Print the OpenAPI 3.1 document of the API: the running server's (`GET /v1/openapi.json`, any valid credential), or with `--offline` the
    /// one built into this binary (no server, no credential, no `--url`).
    Openapi(OpenapiArgs),
    /// The caller's own session: `session show` prints `GET /v1/session` (user, credential, expiry, permissions, features, version).
    Session(SessionArgs),
    /// The caller's own password: `password change` reads the current and the new password from stdin (two lines).
    Password(PasswordArgs),
    /// List local accounts (`users`, `users list [--status S] [--created-after T]`) or approve a pending one
    /// (`users approve <username>`). Requires the `admin:users` grant.
    Users(UsersArgs),
    /// Show (`registration get`) or replace (`registration set`) the OIDC self-registration policy. Requires
    /// admin:registration. `set` sends the whole document: omitted lists CLEAR the gate and omitted --pending-max
    /// resets to 1000.
    Registration(RegistrationArgs),
    /// Link a channel identity (e.g. a Matrix user id) to an existing
    /// local account. Requires the `admin:users` grant. Create-only (spec
    /// M15): an already-linked `(provider, subject)` fails, even if it is
    /// already linked to this same user -- `unlink-identity` first.
    LinkIdentity(LinkIdentityArgs),
    /// Unlink a channel identity. Requires the `admin:users` grant.
    UnlinkIdentity(UnlinkIdentityArgs),
    /// Register (PUT, upsert by name/type), inspect (GET/LIST) or remove
    /// (DELETE) a tool, capability or channel manifest (registry cycle 1).
    /// Requires the matching admin:{tools,capabilities,channels} grant (full list: docs/INSTALL.md, "Admin permissions").
    Registry(RegistryArgs),
    /// Register (PUT), inspect (GET/LIST) or remove (DELETE) an exec sandbox the model may run commands in
    /// (docs/specs/2026-11-26-v2-sandbox-exec.md). Requires the admin:sandboxes grant.
    Sandbox(SandboxArgs),
    /// Register (PUT), inspect (GET/LIST) or remove (DELETE) a managed volume class, and list or erase its instances
    /// (docs/specs/2026-11-26-v2-managed-volumes.md). Requires the admin:volumes grant.
    Volume(VolumeArgs),
    /// Register (PUT), inspect (GET/LS) or remove (DELETE) a tool output rule: text matching a literal or regex is redacted from, or
    /// withholds, the output of the tools it names (docs/specs/2026-11-29-v2-tool-output-rules.md). Requires admin:tool_output_rules.
    ToolOutputRule(ToolOutputRuleArgs),
    /// Create a local user, or set/reset one's password (A16). Requires
    /// admin:users. `create` needs no escalation guard -- a brand-new user
    /// starts with zero grants -- but `set-password` is guarded (A10): the
    /// actor must already dominate the target's effective grants, since
    /// resetting a password is exactly as much an impersonation path as
    /// linking a channel identity to that user.
    User(UserArgs),
    /// Register (PUT), inspect (GET/LIST) or remove (DELETE) a role's
    /// permission set (A5/A6). Requires admin:roles. PUT and DELETE are both
    /// escalation-guarded (A9): the actor must dominate every permission the
    /// role would hold (PUT: the post-write set; DELETE: the current one).
    Role(RoleArgs),
    /// Create, remove or list role bindings (A7). Requires admin:roles.
    /// Create and delete are both escalation-guarded (A9) against the
    /// target role's permission set, uniformly across every subject kind.
    Binding(BindingArgs),
    /// Register (PUT, upsert), inspect (GET/LIST), remove (DELETE) or
    /// rotate the credential of (ROTATE-CREDENTIAL) a channel instance
    /// (A2/A4). Requires admin:channel_instances. A credential is minted
    /// and printed ONLY on create (PUT of a new id) and on rotate; an
    /// updating PUT never mints or prints one.
    ChannelInstance(ChannelInstanceArgs),
    /// Mint a channel adapter token -- brokered or local, chosen by the
    /// channel type's own credential_mode (B5). Requires
    /// admin:channel_tokens. The minted token is printed exactly once (A18),
    /// same as channel-instance's credential handling: to stdout, or to
    /// `--credential-out <file>` at mode 0600.
    ChannelToken(ChannelTokenArgs),
    /// Capability-scoped operator verbs (docs/specs/2026-10-02-v2-capability-composition.md §4.10).
    /// Requires admin:capabilities.
    Capability(CapabilityArgs),
    /// Set (upsert), list or remove a quota bucket (S3-T1). Requires
    /// admin:quota. No escalation guard -- a bucket bounds consumption, it
    /// grants no permission.
    Quota(QuotaArgs),
    /// Model token and cost usage reports and usage budgets (`admin:usage`: `read` for `report`, `calls`, `budget list|show`;
    /// `admin` for `budget set|remove`). A budget caps a user's, a group's or a channel instance's tokens or cost per UTC day or month.
    Usage(UsageArgs),
    /// Put, get, list or delete a subagent profile (`admin:agent_profiles`).
    AgentProfile(AgentProfileArgs),
    /// List or show subagent runs (`admin:agent_runs`).
    AgentRun(AgentRunArgs),
    /// Start, list, follow, cancel and delete your OWN agent runs through the external agent-run API (`/v1/agent-runs`; the API must be
    /// enabled with KUBECLAW_AGENT_RUN_API). Needs no admin grant: an ordinary user runs it with their own `--token` or `--api-key`.
    /// Each command prints the JSON view of the run.
    Run(RunArgs),
    /// Run ONE tool call directly (no model), and list, read, cancel and delete your OWN calls (`/v1/tool-calls`; enabled with the runs
    /// API, KUBECLAW_AGENT_RUN_API). Needs `invoke api:tool_calls` and the tool's own grant, for you and in the API channel's ceiling.
    /// A tool-call key (`api-key create --tool`) can use only these commands. Each command prints the JSON view of the call.
    ToolCall(ToolCallArgs),
    /// The tools you may call through `tool-call start` (`GET /v1/tools`): needs no admin grant.
    Tools(ToolsArgs),
    /// The agent profiles you may name on `agent-run start` (`GET /v1/agent-profiles`): needs no admin grant.
    AgentProfiles(AgentProfilesArgs),
    /// Ask the policy engine a question without changing anything (`POST /admin/authz/check`). Requires read on admin:roles, admin:users
    /// and admin:groups.
    Authz(AuthzArgs),

    /// Create, list, delete a local group, or manage its membership (S3-T2).
    /// Requires admin:groups. Both `add-member` and `remove-member` are
    /// escalation-guarded (A9's group analogue): the actor must dominate
    /// the union of every role bound to the group, since adding OR
    /// removing a member changes whether they hold every one of those
    /// roles.
    Group(GroupArgs),
    /// Read the authorization audit log (S3-T3, gap audit N3). Requires
    /// admin:audit. Read-only -- no escalation guard.
    Audit(AuditArgs),
    /// List the outbound attempts the tool broker refused or that failed (`GET /admin/egress-events`). Requires admin:audit.
    EgressEvents(EgressEventsArgs),
    /// List or cancel schedules (G2). Requires admin:schedules. `cancel` is a
    /// soft delete and idempotent; it is also the only way to cancel a
    /// schedule whose conversation or channel no longer exists, and the way
    /// to unblock `channel-instance delete` (409) for a failed schedule.
    Schedule(ScheduleArgs),

    /// List or cancel running and queued turns (G5a). Requires admin:turns. `cancel` stops a
    /// running turn (its channel receives `turn_cancelled`) or removes a queued one; it is also
    /// the only way to cancel on a channel whose verification scheme does not cover CANCEL
    /// (oidc_jwt, matrix_event, signed_webhook), and the recovery for a stuck conversation.
    Turn(TurnArgs),
    /// Inspect and recover channel identities whose device identity changed (G7). Requires
    /// admin:users.
    Identity(IdentityArgs),
    /// Manage SHARED secrets (operator): `set` stores a managed value in the configured secret backend, `register` points at an
    /// external value somebody else owns, `rm` removes either, `ls` lists metadata. Requires admin:secrets. The value is read from
    /// stdin or a file, NEVER from argv, and no command ever prints it.
    Secret(SecretArgs),
    /// Manage services: operator services (`add`) and every user's (`ls`, `approve`, `reject`, `disable`, `rm`). Requires
    /// admin:services. A service's host, port, path and auth position are immutable: to change one, `rm` and `add` again.
    Service(ServiceArgs),
    /// Create, list or revoke admin API keys: long-lived machine credentials that authenticate as
    /// their owning user (same grants), sent as `Authorization: Bearer kcak_...` and usable with
    /// `--api-key`/KUBECLAW_ADMIN_API_KEY on any command here. Allowed for your own keys, or any
    /// user's with admin:users.
    ApiKey(ApiKeyArgs),
    /// List, show or cancel background tasks (G5b). Requires admin:tasks. `cancel` is idempotent: a running
    /// task becomes cancelled (the capability is told best-effort, a later completion is a final 409);
    /// anything else is reported as it is.
    Task(TaskArgs),
    /// List, show or deny tool-call approvals across users. Requires admin:approvals (read for `list` and `get`,
    /// admin for `deny`). Arguments are never shown. `deny` refuses a pending approval as an operator; there is no
    /// admin approve.
    Approval(ApprovalArgs),
    /// List, erase or bind conversations (#51/#52). Requires admin:conversations.
    Conversation(ConversationArgs),
    /// Preview what conversation retention would erase. Requires `read admin:conversations`.
    Retention(RetentionArgs),
    /// Delegated access (docs/specs/2026-12-05-v2-delegated-access.md): `create` lets a user see, and for `approvals_decide` decide, another
    /// user's data; `list` and `revoke` manage the grants. Requires admin:access_grants (admin for `create` and `revoke`), and for
    /// `create` the install-wide operator right of every scope (usage_read needs read admin:usage, and so on; see INSTALL.md).
    AccessGrant(AccessGrantArgs),
}

#[derive(Args)]
struct AccessGrantArgs {
    #[command(subcommand)]
    action: AccessGrantAction,
}

#[derive(Subcommand)]
enum AccessGrantAction {
    /// Create a grant (prints its JSON). Scopes: approvals_read, approvals_decide, activity, runs_read, usage_read, audit_read.
    /// Without --expires or --ttl-hours the grant never expires, unless the coordinator sets KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS.
    Create {
        /// The user who gets access (not an integration user, not yourself).
        #[arg(long)]
        delegate: String,
        /// The user whose data becomes visible.
        #[arg(long)]
        target: String,
        /// A scope; repeat the flag for several.
        #[arg(long, required = true)]
        scope: Vec<String>,
        /// Why the grant exists (shown to the target).
        #[arg(long)]
        reason: String,
        /// Expiry as an RFC 3339 timestamp.
        #[arg(long, conflicts_with = "ttl_hours")]
        expires: Option<String>,
        /// Expiry as hours from now.
        #[arg(long)]
        ttl_hours: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List grants, newest first (a JSON array of every page; the global `--limit` caps the rows). By default only grants in force now; `--all` includes revoked, expired and inactive ones.
    List {
        #[arg(long)]
        delegate: Option<String>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Revoke a grant by id (the row stays as history). Revoking an already revoked grant succeeds; an id that never existed is an error.
    Revoke {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct RetentionArgs {
    #[command(subcommand)]
    action: RetentionAction,
}

#[derive(Subcommand)]
enum RetentionAction {
    /// Count the conversations idle past their retention age (an upper bound of what the next pass erases) and print the JSON:
    /// `total`, `held`, `would_delete`, `oldest_last_activity`, `newest_last_activity`. Without `--days` the effective policy
    /// applies (per-instance override, else `KUBECLAW_RETENTION_CONVERSATION_DAYS`); with it, a uniform hypothetical age.
    Conversations {
        /// Hypothetical idle age in days for every conversation in scope (`1..=3650`), ignoring per-instance overrides.
        #[arg(long)]
        days: Option<u32>,
        /// Only this channel instance.
        #[arg(long)]
        channel_instance: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct LinkIdentityArgs {
    /// The identity provider. Must be "channel:<instance-id>" (e.g.
    /// "channel:matrix-1", matching the channel instance id the
    /// coordinator's own channel adapters use) -- linking any other
    /// provider, including "oidc:...", is rejected server-side.
    #[arg(long)]
    provider: String,
    /// The provider-scoped subject, e.g. a Matrix user id.
    #[arg(long)]
    subject: String,
    /// The existing local account's username.
    #[arg(long)]
    username: String,
    /// The sender's current key fingerprint; pins it so a later change is caught.
    #[arg(long)]
    fingerprint: Option<String>,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct UnlinkIdentityArgs {
    /// The identity provider. Must be "channel:<instance-id>" (e.g.
    /// "channel:matrix-1") -- same restriction as `link-identity`.
    #[arg(long)]
    provider: String,
    /// The provider-scoped subject, e.g. a Matrix user id.
    #[arg(long)]
    subject: String,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct SandboxArgs {
    #[command(subcommand)]
    action: SandboxAction,
}

#[derive(Subcommand)]
enum SandboxAction {
    /// Upsert a sandbox from a JSON file. The file's own "name" is what gets PUT to. Warnings go to stderr.
    Put(SandboxPutArgs),
    /// Fetch one sandbox by name.
    Get(SandboxNameArgs),
    /// List every registered sandbox.
    List(SandboxListArgs),
    /// Remove a sandbox by name.
    Delete(SandboxNameArgs),
}

#[derive(Args)]
struct SandboxPutArgs {
    /// Path to the sandbox JSON file.
    #[arg(long)]
    file: std::path::PathBuf,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct SandboxNameArgs {
    /// The sandbox's name.
    name: String,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct SandboxListArgs {
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct VolumeArgs {
    #[command(subcommand)]
    action: VolumeAction,
}

#[derive(Subcommand)]
enum VolumeAction {
    /// Upsert a volume class from a JSON file. The file's own "name" is what gets PUT to.
    Put(VolumePutArgs),
    /// Fetch one volume class by name.
    Get(VolumeNameArgs),
    /// List every registered volume class.
    List(VolumeListArgs),
    /// Remove a volume class by name (refused while a manifest names it or instances exist).
    Delete(VolumeNameArgs),
    /// List a class's instances (per-principal or per-conversation volumes), or mark one or all of them for deletion.
    Instances(VolumeInstancesArgs),
    /// The post-restore hold on orphan PVC deletion (docs/specs/2026-12-01-v2-data-governance.md 9): list the orphan candidates and the hold,
    /// or release the hold.
    Orphans(VolumeOrphansArgs),
}

#[derive(Args)]
struct VolumeOrphansArgs {
    #[command(subcommand)]
    action: VolumeOrphansAction,
}

#[derive(Subcommand)]
enum VolumeOrphansAction {
    /// Print the hold state and the orphan PVC candidates (name, volume id, class, size, age) the sweep would delete once released.
    List(VolumeListArgs),
    /// Release the hold after reviewing the list. `--expected-orphans` must equal the number the list shows now, or nothing is released.
    Release(VolumeOrphansReleaseArgs),
}

#[derive(Args)]
struct VolumeOrphansReleaseArgs {
    /// The orphan count you reviewed (`volume orphans list`).
    #[arg(long, alias = "expected")]
    expected_orphans: u64,
    /// Optional: the `names_sha256` the list printed. When given, nothing is released unless the current orphan names hash to it.
    #[arg(long)]
    expected_names_sha256: Option<String>,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct ToolOutputRuleArgs {
    #[command(subcommand)]
    action: ToolOutputRuleAction,
}

#[derive(Subcommand)]
enum ToolOutputRuleAction {
    /// List every tool output rule (with its hit count since the answering replica started).
    Ls(ToolOutputRuleListArgs),
    /// Fetch one rule by name.
    Get(ToolOutputRuleNameArgs),
    /// Upsert a rule from a JSON file. The file's own "name" is what gets PUT to.
    Put(ToolOutputRulePutArgs),
    /// Remove a rule by name.
    Delete(ToolOutputRuleNameArgs),
}

#[derive(Args)]
struct ToolOutputRulePutArgs {
    /// Path to the rule JSON file.
    #[arg(long)]
    file: std::path::PathBuf,
    /// Also apply the rule to nested results (a capability's forwarded /mcp result at the workload gateway); sets
    /// "apply_to_nested": true over the file's own value.
    #[arg(long)]
    apply_to_nested: bool,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct ToolOutputRuleNameArgs {
    /// The rule's name.
    name: String,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct ToolOutputRuleListArgs {
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct VolumePutArgs {
    /// Path to the volume class JSON file.
    #[arg(long)]
    file: std::path::PathBuf,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct VolumeNameArgs {
    /// The volume class's name.
    name: String,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct VolumeListArgs {
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct VolumeInstancesArgs {
    /// The volume class's name.
    name: String,
    /// Mark this instance (an id from the listing) for deletion instead of listing.
    #[arg(long, conflicts_with = "erase_all")]
    erase: Option<String>,
    /// Mark every instance of the class for deletion instead of listing. Their PVCs are deleted by the coordinator's sweep.
    #[arg(long)]
    erase_all: bool,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct RegistryArgs {
    #[command(subcommand)]
    action: RegistryAction,
}

#[derive(Subcommand)]
enum RegistryAction {
    /// Upsert a manifest by name (tool/capability) or type (channel), read
    /// from a JSON file. The file's own "name" (tool/capability) or "type"
    /// (channel) field is what gets PUT to -- it must be present.
    Put(RegistryPutArgs),
    /// Fetch a single manifest by name/type.
    Get(RegistryIdArgs),
    /// List every registered manifest of this kind.
    List(RegistryListArgs),
    /// Remove a manifest by name/type. A channel manifest still referenced
    /// by a channel_instance is refused (409).
    Delete(RegistryIdArgs),
    /// Show the tools a capability's server listed at its last health probe, with each tool's sha256 (the value `tools.pins`
    /// takes), whether the capability's `tools` policy admits or drops it, and why. Capability-only.
    Tools(RegistryToolsArgs),
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum RegistryKind {
    Tool,
    Capability,
    Channel,
}

impl RegistryKind {
    /// The URL path segment this kind's routes live under
    /// (crates/coordinator/src/admin/mod.rs's `router()`).
    fn url_segment(self) -> &'static str {
        match self {
            RegistryKind::Tool => "tools",
            RegistryKind::Capability => "capabilities",
            RegistryKind::Channel => "channels",
        }
    }

    /// The manifest's own identifying JSON field -- "name" for a tool or
    /// capability, "type" for a channel (kubeclaw_store::registry's own
    /// field names, mirrored by the wire schema).
    fn id_field(self) -> &'static str {
        match self {
            RegistryKind::Tool | RegistryKind::Capability => "name",
            RegistryKind::Channel => "type",
        }
    }
}

#[derive(Args)]
struct RegistryPutArgs {
    kind: RegistryKind,
    /// Path to the manifest JSON file.
    #[arg(long)]
    file: std::path::PathBuf,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct RegistryToolsArgs {
    /// The capability's name.
    name: String,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct RegistryIdArgs {
    kind: RegistryKind,
    /// The manifest's name (tool/capability) or type (channel).
    #[arg(long)]
    name: String,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct RegistryListArgs {
    kind: RegistryKind,
    #[command(flatten)]
    token: TokenArg,
}

#[derive(Args)]
struct UserArgs {
    #[command(subcommand)]
    action: UserAction,
}

#[derive(Subcommand)]
enum UserAction {
    /// Create a local user. Password is optional -- omit
    /// `--password-stdin` for a channel-only user (reachable only via a
    /// linked identity, never a local login). There is deliberately no
    /// argv `--password` flag: a password belongs on stdin or nowhere,
    /// matching `kubeclaw-store seed`'s posture.
    Create {
        #[arg(long)]
        username: String,
        /// Read the password from stdin (trimmed of a single trailing
        /// newline). Omit for a channel-only user.
        #[arg(long)]
        password_stdin: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Set (or reset) an existing user's password. Stdin-only, same
    /// reasoning as `create`.
    SetPassword {
        #[arg(long)]
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one user (`GET /admin/users/:username`).
    Get {
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// What can this user do? Their effective permissions with the role and binding each comes from, delegated grants (null without
    /// read on admin:access_grants) and key counts (`GET /admin/users/:username/effective-permissions`). Requires read on admin:roles,
    /// admin:users and admin:groups. It answers the POLICY question only (see `authz check`).
    Permissions {
        username: String,
        /// Also report the ceiling of this channel instance and what the user may do through it.
        #[arg(long)]
        channel_instance: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Who can see this user, in both ways (`GET /admin/users/:username/watchers`): `delegates`, the access grants in which they are the
    /// target (those in force now; `--all` adds revoked, expired and inactive ones), and `operators`, the active users who see every user
    /// by role (read or admin on admin:approvals, turns, agent_runs, tasks, usage, audit, conversations, or admin:*), with the role and
    /// binding each came through and which of the resources they hold. `delegates` is null without read on admin:access_grants. Requires
    /// read on admin:roles, admin:users and admin:groups (docs/ADMIN-API.md, "Who can see a user").
    Watchers {
        username: String,
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Disable a local user (S3-T4): denies every authorize() decision for
    /// them (tool/capability/hook/admin/channel-access), refuses local and
    /// OIDC login, kills any admin session already issued to them, and
    /// refuses their next channel turn -- all without touching their role
    /// bindings, which `enable` restores unchanged. Requires admin:users,
    /// escalation-guarded (A10) like `set-password`; refuses disabling
    /// yourself or the last active admin:* holder.
    Disable {
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Re-enable a previously disabled local user (S3-T4). Same guards as
    /// `disable`.
    Enable {
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Erase a disabled user's data (#52): their conversations and personal data. The user must already
    /// be disabled (409 user_not_disabled otherwise). Prints the counts erased. Escalation-guarded.
    Erase {
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Flag (`on`) or unflag (`off`) an integration user (delegated access D11): an integration user is labelled so in delegated views
    /// and can never be a delegate. Requires admin:users.
    SetIntegration {
        username: String,
        #[arg(value_enum)]
        state: OnOff,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Args)]
struct RoleArgs {
    #[command(subcommand)]
    action: RoleAction,
}

#[derive(Subcommand)]
enum RoleAction {
    /// Replace a role's permission set atomically, read from a JSON file
    /// shaped `{"permissions": [{"verb": "...", "resource": "..."}]}`.
    Put {
        name: String,
        #[arg(long)]
        file: std::path::PathBuf,
        #[command(flatten)]
        token: TokenArg,
    },
    Get {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
    List(TokenArg),
    Delete {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct BindingArgs {
    #[command(subcommand)]
    action: BindingAction,
}

#[derive(Subcommand)]
enum BindingAction {
    Create {
        #[arg(long)]
        role: String,
        #[arg(long)]
        subject_kind: String,
        #[arg(long)]
        subject: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one binding (`GET /admin/bindings/:role/:subject_kind/:subject`).
    Get {
        #[arg(long)]
        role: String,
        #[arg(long)]
        subject_kind: String,
        #[arg(long)]
        subject: String,
        #[command(flatten)]
        token: TokenArg,
    },
    Delete {
        #[arg(long)]
        role: String,
        #[arg(long)]
        subject_kind: String,
        #[arg(long)]
        subject: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// `role`/`subject` filter the listing; either, both or neither may be
    /// given.
    List {
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        subject: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
}

/// Writes a minted/rotated credential exactly once (A18): to stdout, or to
/// `--credential-out <file>` with mode 0600 if given. Never both, and never
/// on stderr or in an error message.
#[derive(Args)]
struct CredentialOutArg {
    #[arg(long)]
    credential_out: Option<std::path::PathBuf>,
}

#[derive(Args)]
struct ChannelInstanceArgs {
    #[command(subcommand)]
    action: ChannelInstanceAction,
}

#[derive(Subcommand)]
enum ChannelInstanceAction {
    /// Upsert a channel instance from a JSON file shaped `{"id", "type",
    /// "config"}` (plus optional `ceiling_role`, `oidc`, `system_prompt`, ...). A
    /// credential is minted and printed ONLY on create.
    Put {
        #[arg(long)]
        file: std::path::PathBuf,
        #[command(flatten)]
        token: TokenArg,
        #[command(flatten)]
        credential_out: CredentialOutArg,
    },
    Get {
        id: String,
        #[command(flatten)]
        token: TokenArg,
    },
    List(TokenArg),
    Delete {
        id: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Mints and prints a new credential for this instance; the old one is
    /// invalid immediately.
    RotateCredential {
        id: String,
        #[command(flatten)]
        token: TokenArg,
        #[command(flatten)]
        credential_out: CredentialOutArg,
    },
}

#[derive(Args)]
struct ChannelTokenArgs {
    #[command(subcommand)]
    action: ChannelTokenAction,
}

#[derive(Subcommand)]
enum ChannelTokenAction {
    /// Mint a channel token for `channel_type`. Omit `--entry` entirely
    /// to mint every entry the type's allowed_entries names; give one or
    /// more `--entry` flags to mint exactly that subset (B8).
    Mint {
        #[arg(long)]
        channel_type: String,
        /// Repeatable, optional -- omitted means "every entry
        /// allowed_entries names".
        #[arg(long = "entry")]
        entries: Vec<String>,
        #[arg(long)]
        workload: String,
        #[arg(long)]
        principal: String,
        /// Token lifetime in seconds; omitted means the coordinator's maximum
        /// (`KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS`, default 86400). A value above it is refused.
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
        #[command(flatten)]
        credential_out: CredentialOutArg,
    },
}

#[derive(Args)]
struct CapabilityArgs {
    #[command(subcommand)]
    action: CapabilityAction,
}

#[derive(Subcommand)]
enum CapabilityAction {
    /// Mint or rotate the long-lived service token a capability uses for
    /// background (turn-less) gateway calls. Printed exactly once.
    ServiceToken(ServiceTokenArgs),
}

#[derive(Args)]
struct ServiceTokenArgs {
    #[command(subcommand)]
    action: ServiceTokenAction,
}

#[derive(Subcommand)]
enum ServiceTokenAction {
    /// Creates `svc:<cap>` (and default llm_call + tool_invocation + embedding_call buckets, each of capacity 60 refilling 60 per hour) if absent.
    Mint {
        capability: String,
        /// Default 2592000 (30 d), max 7776000 (90 d).
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
        #[command(flatten)]
        credential_out: CredentialOutArg,
    },
    /// `token_epoch += 1` (old tokens refused immediately), then mints a new token.
    Rotate {
        capability: String,
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
        #[command(flatten)]
        credential_out: CredentialOutArg,
    },
}

/// What `capability service-token mint|rotate` printed from the server's reply (G6a): a token (written once to stdout
/// or `--credential-out`) or, for a workload capability's rotate, a one-line notice and NO credential.
#[derive(Debug, PartialEq, Eq)]
enum ServiceTokenOutput {
    Token(String),
    Notice(String),
}

fn service_token_output(
    capability: &str,
    body: &serde_json::Value,
) -> anyhow::Result<ServiceTokenOutput> {
    if let Some(token) = body["token"].as_str() {
        return Ok(ServiceTokenOutput::Token(token.to_string()));
    }
    if body["rotated"] == true {
        let epoch = body["epoch"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("service-token response carried no epoch"))?;
        return Ok(ServiceTokenOutput::Notice(format!(
            "rotated svc:{capability} to epoch {epoch}; the workload re-exchanges for a fresh token"
        )));
    }
    anyhow::bail!("service-token response carried no token")
}

fn service_token_request(ttl_secs: Option<u64>) -> serde_json::Value {
    match ttl_secs {
        Some(t) => serde_json::json!({ "ttl_secs": t }),
        None => serde_json::json!({}),
    }
}

#[derive(Args)]
struct AgentProfileArgs {
    #[command(subcommand)]
    action: AgentProfileAction,
}

#[derive(Subcommand)]
enum AgentProfileAction {
    /// Create or replace a profile from a JSON file (`description`, `system_prompt`, `tools` required; the
    /// optional JSON field `thinking_budget_tokens` is null/absent = inherit the deployment thinking budget, 0 = off, or a budget of
    /// 1024 or more; see docs/ADMIN-API.md). Prints the stored profile; warnings go to stderr.
    Put {
        name: String,
        /// Path of the profile JSON.
        #[arg(long)]
        file: std::path::PathBuf,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one profile.
    Get {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List every profile.
    List(TokenArg),
    /// Delete a profile. A run already started keeps its snapshot.
    Delete {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct AgentRunArgs {
    #[command(subcommand)]
    action: AgentRunAction,
}

#[derive(Subcommand)]
enum AgentRunAction {
    /// List subagent runs, newest first.
    List {
        /// Filter to one user by username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        /// Filter to one conversation id (UUID).
        #[arg(long)]
        conversation: Option<String>,
        /// pending | running | completed | max_iterations | context_exhausted | timed_out | cancelled | failed
        #[arg(long)]
        status: Option<String>,
        /// Filter to one profile name.
        #[arg(long)]
        profile: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one run with its profile snapshot, effective tools and task text.
    Get {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Cancel a run (`POST /admin/agent-runs/:id/cancel`, grant `admin admin:agent_runs`); idempotent. Prints the run (its status settles
    /// within seconds). A foreground run belongs to its turn: use `turn cancel`.
    Cancel {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct RunArgs {
    #[command(subcommand)]
    action: RunAction,
}

#[derive(Subcommand)]
enum RunAction {
    /// Start a background run (`POST /v1/agent-runs`) and print its view (status `pending`). With `--wait N` the start view (with the
    /// run id) goes to stderr first and the view after waiting up to N seconds for the run to end is printed instead. Needs `invoke api:agent_runs` and `invoke agent:<profile>`.
    Start {
        /// The agent profile to run.
        #[arg(long)]
        profile: String,
        /// The task text (1 to 16000 characters).
        #[arg(long, required_unless_present = "task_file", conflicts_with = "task_file")]
        task: Option<String>,
        /// Read the task text from this file, or from stdin for `-`.
        #[arg(long)]
        task_file: Option<String>,
        /// The run's deadline in seconds (30 to 86400; the profile's default when absent).
        #[arg(long)]
        deadline_secs: Option<u64>,
        /// Let a tool that needs approval park the run for a decision on `/v1/approvals` (otherwise such tools are not offered).
        #[arg(long)]
        approvals: bool,
        /// Make the start idempotent: the same key and profile returns the same run (1 to 128 visible ASCII characters).
        #[arg(long)]
        idempotency_key: Option<String>,
        /// After the start, wait up to this many seconds (0 to 25) for the run to end.
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=25))]
        wait: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List your runs, newest first, as one JSON array (every page is followed; the global `--limit` caps the rows).
    List {
        /// pending | running | waiting | completed | max_iterations | context_exhausted | timed_out | cancelled | failed
        #[arg(long)]
        status: Option<String>,
        /// Filter to one profile name.
        #[arg(long)]
        profile: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one run, with its result once it has ended. `--wait N` long-polls up to N seconds (0 to 25) for it to end.
    Get {
        id: uuid::Uuid,
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=25))]
        wait: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Wait for a run to end (long-polls in steps of 25 seconds) and print its final view. Exits 0 for `completed`, 1 for any other
    /// end or when `--timeout` passes first (the last view is printed). A 429 or 5xx answer is retried with a short backoff.
    Wait {
        id: uuid::Uuid,
        /// Give up after this many seconds (default: wait until the run ends).
        #[arg(long)]
        timeout: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Follow a run (`GET /v1/agent-runs/:id/events`): prints every frame as one line of JSON (`{"event", "id", "data"}`, NDJSON) until the
    /// run ends (its final `run.updated` has `terminal` true) and exits 0; 1 when the stream ends before the run does or the credential
    /// ends. `reset` frames are printed too and the stream continues. Frames: `snapshot`, `run.updated`, `approval.created`,
    /// `approval.resolved`. A parked run's `approval.created` carries the arguments only for the key that started the run, an
    /// approvals key and the owner's session.
    Events {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show the approval a parked run waits on (`GET /v1/agent-runs/:id/approval`), with its arguments: for the key that started the run,
    /// an approvals key and the owner's session; any other key gets 404. Deciding needs an approvals key or a session (`approval decide`).
    Approval {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Cancel a run (`POST /v1/agent-runs/:id/cancel`); idempotent. Prints the view (the status settles within seconds).
    Cancel {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Delete a finished run and its stored data (`DELETE /v1/agent-runs/:id`); a run that has not ended is refused (cancel it first). Repeating it, or an id that never existed, also succeeds: the output `{"id", "exists": false}` says the run is not there now, not that this call removed it.
    Delete {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct ToolsArgs {
    #[command(subcommand)]
    action: ToolsAction,
}

#[derive(Subcommand)]
enum ToolsAction {
    /// List the tools you may call through the tool-call API, with their argument schemas and whether a call needs `--approvals`
    /// (all pages; the global `--limit` caps the rows). A tool-call key sees its scope only.
    Mine {
        /// Only this exact tool name.
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct AgentProfilesArgs {
    #[command(subcommand)]
    action: AgentProfilesAction,
}

#[derive(Subcommand)]
enum AgentProfilesAction {
    /// List the agent profiles you may name on the agent-run API, with the registry tools a run of each would be offered (all pages; the
    /// global `--limit` caps the rows). The tools of a capability are not enumerated here. A tool-call key is refused (`key_scope`).
    Mine(TokenArg),
}

#[derive(Args)]
struct AuthzArgs {
    #[command(subcommand)]
    action: AuthzAction,
}

#[derive(Subcommand)]
enum AuthzAction {
    /// Would this request be allowed, and why? A dry run of the real check: the user's grants (own and groups'), the verb hierarchy,
    /// the channel instance's ceiling. Writes no audit row and spends no quota. It answers the POLICY question only: `allowed: true`
    /// does not mean the call will run. The real call can still be refused by tool availability (foreground registry tools only on the
    /// API), approval gating, argument guards, quotas and caps, the API-enabled switch, and the agent-profile mode and model rules.
    Check {
        #[arg(long)]
        user: String,
        /// invoke, read or admin.
        #[arg(long)]
        verb: String,
        /// `<kind>:<name>`, e.g. tool:web_search or admin:users.
        #[arg(long)]
        resource: String,
        /// Check through this channel instance's ceiling.
        #[arg(long)]
        channel_instance: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct ToolCallArgs {
    #[command(subcommand)]
    action: ToolCallAction,
}

#[derive(Subcommand)]
enum ToolCallAction {
    /// Start a call (`POST /v1/tool-calls`) and print its view (status `pending`). With `--wait N` the start view goes to stderr and
    /// the view after waiting up to N seconds for the call to end is printed instead.
    Start {
        /// The tool's name, as registered.
        #[arg(long)]
        tool: String,
        /// The arguments, a JSON object (default `{}`).
        #[arg(long, default_value = "{}")]
        arguments: String,
        /// The call's deadline in seconds (30 to 86400; 300 when absent).
        #[arg(long)]
        deadline_secs: Option<u64>,
        /// Let a tool that needs approval park the call for a decision on `/v1/approvals` (otherwise such a tool is not available).
        #[arg(long)]
        approvals: bool,
        /// Bind the call to a running task of this capability (with `--bound-task`; needs `invoke task_call:<capability>`).
        #[arg(long, requires = "bound_task")]
        bound_task_capability: Option<String>,
        /// The external id of the task to bind the call to (with `--bound-task-capability`).
        #[arg(long, requires = "bound_task_capability")]
        bound_task: Option<String>,
        /// Make the start idempotent: the same key returns the same call (1 to 128 visible ASCII characters).
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Wait up to this many seconds (0 to 25) for the call to end.
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=25))]
        wait: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List your calls, newest first, as one JSON array (every page is followed; the global `--limit` caps the rows).
    List {
        #[arg(long)]
        status: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one call; `--wait N` long-polls up to N seconds (0 to 25) for it to end.
    Get {
        id: uuid::Uuid,
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=25))]
        wait: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Follow a tool call (`GET /v1/tool-calls/:id/events`): prints every frame as one line of JSON (`{"event", "id", "data"}`, NDJSON) until the
    /// call ends (its final `run.updated` has `terminal` true) and exits 0; 1 when the stream ends before the run does or the credential
    /// ends. `reset` frames are printed too and the stream continues. Frames: `snapshot`, `run.updated`, `approval.created`,
    /// `approval.resolved`. A parked call's `approval.created` carries the arguments only for the key that started the call, an
    /// approvals key and the owner's session.
    Events {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show the approval a parked call waits on (`GET /v1/tool-calls/:id/approval`), with its arguments: for the key that started the call,
    /// an approvals key and the owner's session; any other key gets 404. Deciding needs an approvals key or a session (`approval decide`).
    Approval {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Cancel a call (`POST /v1/tool-calls/:id/cancel`); idempotent.
    Cancel {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Delete a finished call and its stored data (`DELETE /v1/tool-calls/:id`). Repeating it, or an id that never existed, also succeeds: the output `{"id", "exists": false}` says the call is not there now.
    Delete {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

/// The `POST /v1/tool-calls` body: `deadline_secs`, `approvals` and `bound_task` (`(capability, external_id)`) only when given.
/// `arguments` must be a JSON object.
fn tool_call_start_body(tool: &str, arguments: &str, deadline_secs: Option<u64>, approvals: bool, bound_task: Option<(&str, &str)>) -> anyhow::Result<serde_json::Value> {
    let arguments: serde_json::Value = serde_json::from_str(arguments).context("--arguments is not JSON")?;
    anyhow::ensure!(arguments.is_object(), "--arguments must be a JSON object");
    let mut body = serde_json::json!({"tool": tool, "arguments": arguments});
    if let Some(d) = deadline_secs {
        body["deadline_secs"] = serde_json::json!(d);
    }
    if approvals {
        body["approvals"] = serde_json::json!(true);
    }
    if let Some((capability, external_id)) = bound_task {
        body["bound_task"] = serde_json::json!({"capability": capability, "external_id": external_id});
    }
    Ok(body)
}

/// `{base}/v1/tool-calls/{id}[?wait=N]` (`wait` 0 is left out: the same as absent).
fn tool_call_get_url(base: &str, id: &uuid::Uuid, wait: u64) -> anyhow::Result<reqwest::Url> {
    let mut url = v1_url(base, &["tool-calls", &id.to_string()])?;
    if wait > 0 {
        url.query_pairs_mut().append_pair("wait", &wait.to_string());
    }
    Ok(url)
}

#[derive(Args)]
struct QuotaArgs {
    #[command(subcommand)]
    action: QuotaAction,
}

/// Exactly one of `--user`/`--channel-instance` must be supplied -- enforced
/// by clap's `required(true)`/`multiple(false)` group, same shape as
/// `LoginPassword` below. The server independently re-validates this
/// (`admin::validation::quota_subject_error`) -- this is a client-side
/// convenience, not the only check.
#[derive(Args)]
#[group(required = true, multiple = false)]
struct QuotaSubjectArg {
    /// A username, including the built-in anonymous principal's own
    /// username, "anonymous". Anonymous calls on a kind are denied unless
    /// a bucket exists for "anonymous" or for the channel instance (unlike a
    /// named user, whose missing bucket means unrestricted). Deleting the
    /// "anonymous" bucket returns anonymous access on this kind to denied
    /// unless a channel-instance bucket for it exists.
    #[arg(long)]
    user: Option<String>,
    /// A channel instance id. A channel-keyed bucket bounds every principal
    /// on that channel instance, independent of any per-principal bucket --
    /// the operator's install-wide lever (architecture spec §4.4).
    #[arg(long)]
    channel_instance: Option<String>,
}

#[derive(Subcommand)]
enum QuotaAction {
    /// Upsert a quota bucket. On create, tokens start full (= capacity); on
    /// an update that shrinks capacity, tokens are clamped down to it.
    Set {
        #[command(flatten)]
        subject: QuotaSubjectArg,
        /// One of: llm_turn, tool_invocation, schedule_create, schedule_fire, llm_call, embedding_call, task_create, attachment_fetch, agent_run.
        #[arg(long)]
        kind: String,
        #[arg(long)]
        capacity: f64,
        #[arg(long)]
        refill_per_second: f64,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List every quota bucket.
    List(TokenArg),
    /// Show one quota bucket (`GET /admin/quota/:subject_kind/:subject/:kind`).
    Get {
        #[command(flatten)]
        subject: QuotaSubjectArg,
        #[arg(long)]
        kind: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Remove a quota bucket. WARNING: for a named user this makes that
    /// kind UNRESTRICTED again (a missing bucket is opt-in, not deny); for
    /// the anonymous user ("--user anonymous") this makes that kind DENIED
    /// again -- the two are not symmetric, see `set`'s own help text.
    Delete {
        #[command(flatten)]
        subject: QuotaSubjectArg,
        #[arg(long)]
        kind: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct UsageArgs {
    #[command(subcommand)]
    action: UsageAction,
}

#[derive(Subcommand)]
enum UsageAction {
    /// Report usage from the daily rollup (`GET /admin/usage`): tokens, cost and calls per `--group-by` key. `--group-by group`
    /// counts a user's usage in every group the user is in, so its rows overlap. Defaults: the current UTC month to today, by user.
    Report {
        /// First UTC day, YYYY-MM-DD (inclusive).
        #[arg(long)]
        from_date: Option<String>,
        /// Last UTC day, YYYY-MM-DD (inclusive); the span is at most 400 days.
        #[arg(long)]
        to_date: Option<String>,
        #[arg(long, value_enum, default_value = "user")]
        group_by: UsageGroupBy,
        /// Only this user (username or id).
        #[arg(long)]
        user: Option<String>,
        /// Only users currently in this group.
        #[arg(long)]
        group: Option<String>,
        /// Only this channel instance.
        #[arg(long)]
        channel_instance: Option<String>,
        /// Only this model id.
        #[arg(long)]
        model: Option<String>,
        /// Only this call site: turn, agent, compaction or gateway.
        #[arg(long)]
        source: Option<String>,
        /// Print the server's JSON instead of a table.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List individual model calls from the ledger (`GET /admin/usage/calls`), newest first. Only the ledger window
    /// (`KUBECLAW_RETENTION_USAGE_DAYS`) exists. The global `--limit` caps the rows (default 100 here).
    Calls {
        /// RFC 3339 timestamp; calls at or after it.
        #[arg(long)]
        since: Option<String>,
        /// RFC 3339 timestamp; calls before it.
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        channel_instance: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// turn, agent, compaction or gateway.
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Set, list, show or remove usage budgets.
    Budget(UsageBudgetArgs),
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum UsageGroupBy {
    User,
    Group,
    ChannelInstance,
    Model,
    Day,
    Source,
}

impl UsageGroupBy {
    fn wire(self) -> &'static str {
        match self {
            UsageGroupBy::User => "user",
            UsageGroupBy::Group => "group",
            UsageGroupBy::ChannelInstance => "channel_instance",
            UsageGroupBy::Model => "model",
            UsageGroupBy::Day => "day",
            UsageGroupBy::Source => "source",
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum UsageMetric {
    Tokens,
    CostUsd,
}

impl UsageMetric {
    fn wire(self) -> &'static str {
        match self {
            UsageMetric::Tokens => "tokens",
            UsageMetric::CostUsd => "cost_usd",
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum UsagePeriod {
    Day,
    Month,
}

impl UsagePeriod {
    fn wire(self) -> &'static str {
        match self {
            UsagePeriod::Day => "day",
            UsagePeriod::Month => "month",
        }
    }
}

#[derive(Args)]
struct UsageBudgetArgs {
    #[command(subcommand)]
    action: UsageBudgetAction,
}

/// Exactly one budget subject.
#[derive(Args)]
#[group(required = true, multiple = false)]
struct UsageSubjectArg {
    /// A username (the anonymous principal is the user `anonymous`; service principals are `svc:<capability>`).
    #[arg(long)]
    user: Option<String>,
    /// A group name: the budget covers the summed usage of the group's current members.
    #[arg(long)]
    group: Option<String>,
    /// A channel instance id: the budget covers every call made through it.
    #[arg(long)]
    channel_instance: Option<String>,
}

#[derive(Subcommand)]
enum UsageBudgetAction {
    /// Create or update a budget. `--max` is a positive integer for `tokens` and a USD decimal with at most 6 fraction digits for
    /// `cost-usd` (a `cost-usd` budget is refused while a model the deployment can call has no price in `KUBECLAW_MODEL_PRICES`).
    Set {
        #[command(flatten)]
        subject: UsageSubjectArg,
        #[arg(long, value_enum)]
        metric: UsageMetric,
        #[arg(long, value_enum)]
        period: UsagePeriod,
        /// The budget's ceiling for the period (named `--max` because `--limit` is the global row cap).
        #[arg(long)]
        max: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List every budget with its spend in the current period.
    List {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one budget with its spend.
    Show {
        #[command(flatten)]
        subject: UsageSubjectArg,
        #[arg(long, value_enum)]
        metric: UsageMetric,
        #[arg(long, value_enum)]
        period: UsagePeriod,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Remove a budget; it stops applying from the next model call.
    Remove {
        #[command(flatten)]
        subject: UsageSubjectArg,
        #[arg(long, value_enum)]
        metric: UsageMetric,
        #[arg(long, value_enum)]
        period: UsagePeriod,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct SecretArgs {
    #[command(subcommand)]
    action: SecretAction,
}

/// Exactly one value source. Neither is argv: a value on the command line is readable via `ps` and `/proc/<pid>/cmdline`.
#[derive(Args)]
#[group(required = true, multiple = false)]
struct SecretValueSource {
    /// Read the value from stdin (one trailing newline is trimmed; inner whitespace and newlines are kept, e.g. a PEM).
    #[arg(long)]
    from_stdin: bool,
    /// Read the value from a file (one trailing newline is trimmed).
    #[arg(long, value_name = "PATH")]
    from_file: Option<std::path::PathBuf>,
}

#[derive(Subcommand)]
enum SecretAction {
    /// Store (or rotate) a managed shared secret. Answers `backend_read_only` when KUBECLAW_SECRET_BACKEND=file.
    Set {
        /// Secret name: ^[a-z0-9][a-z0-9_-]{0,62}$
        name: String,
        #[command(flatten)]
        source: SecretValueSource,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Register an external reference (`k8s:<name>#<key>` or `vault:<mount>/<path>#<field>`); KubeClaw never writes or deletes it.
    Register {
        name: String,
        #[arg(long = "ref", value_name = "REF")]
        external_ref: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Remove a secret (managed: also deleted from the backend; external: only the pointer). Refused while a service uses it.
    Rm {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List secret metadata (never values). `--kind` keeps only shared secrets or only per-user counts.
    Ls {
        #[arg(long, value_parser = ["shared", "per_user"])]
        kind: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one shared secret's metadata (never its value).
    Get {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct ServiceArgs {
    #[command(subcommand)]
    action: ServiceAction,
}

/// Exactly one: a shared secret (`--secret NAME`, the operator's own key) or a per-user template (`--per-user`: the operator fixes the
/// host, each user supplies a key with `/secret <name>`).
#[derive(Args)]
#[group(required = true, multiple = false)]
struct ServiceCredentialArg {
    /// The name of an existing shared secret (`secret set` / `secret register`).
    #[arg(long)]
    secret: Option<String>,
    #[arg(long)]
    per_user: bool,
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Create an operator service, active at once.
    Add {
        /// ^[a-z0-9][a-z0-9-]{0,62}$; may not equal a catalog credential id or an existing service name.
        name: String,
        /// https://host[:port][/path] -- a DNS name, never an IP address.
        #[arg(long)]
        url: String,
        /// bearer | header:<Name> | basic:<username> | body:<field> | query:<param> | json:<field>
        #[arg(long)]
        auth: String,
        #[command(flatten)]
        credential: ServiceCredentialArg,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List services (all owners by default).
    Ls {
        /// Only this user's services (by username).
        #[arg(long, conflicts_with = "operator")]
        user: Option<String>,
        /// Only operator services.
        #[arg(long)]
        operator: bool,
        /// pending | active | rejected | disabled | deleting
        #[arg(long)]
        status: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one service.
    Get {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Delete a service and every key bound to it (backend first). Prints `deleting` when the backend is unavailable and the reaper will finish.
    Rm {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// pending | disabled -> active
    Approve {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// pending -> rejected
    Reject {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// pending | active -> disabled
    Disable {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct GroupArgs {
    #[command(subcommand)]
    action: GroupAction,
}

#[derive(Subcommand)]
enum GroupAction {
    /// Create a local group.
    Create {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List every group with local/IdP member counts.
    List(TokenArg),
    /// Show one group with its member counts.
    Get {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Delete a group. Refused (409) while any role is still bound to it --
    /// unbind first (`kubeclaw-admin binding delete`).
    Delete {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List a group's members (username + source: "local" or "oidc:<issuer>").
    Members {
        name: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Add a user to a group with source "local". Escalation-guarded: the
    /// actor must dominate the union of every role bound to this group.
    /// Idempotent -- already a member (any source) succeeds with no change.
    AddMember {
        #[arg(long)]
        group: String,
        #[arg(long)]
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Remove a user's LOCAL membership from a group. Refused (409) if the
    /// membership is IdP-managed -- remove it at the identity provider
    /// instead.
    RemoveMember {
        #[arg(long)]
        group: String,
        #[arg(long)]
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct OpenapiArgs {
    /// Print the document built into this binary instead of asking the server.
    #[arg(long)]
    offline: bool,
    /// Session token (prefer the KUBECLAW_ADMIN_TOKEN environment variable); not needed with `--offline`.
    #[arg(long, env = "KUBECLAW_ADMIN_TOKEN")]
    token: Option<String>,
    /// Admin API key (prefer KUBECLAW_ADMIN_API_KEY); not needed with `--offline`.
    #[arg(long, env = "KUBECLAW_ADMIN_API_KEY")]
    api_key: Option<String>,
}

/// `openapi`: the server's document, or the built-in one.
async fn print_openapi(client: &reqwest::Client, base: &str, a: OpenapiArgs) -> anyhow::Result<()> {
    if a.offline {
        println!("{}", render_manifest_json(kubeclaw_coordinator::admin::openapi::document()));
        return Ok(());
    }
    let token = a
        .api_key
        .or(a.token)
        .ok_or_else(|| anyhow::anyhow!("one of --token or --api-key is required (or use --offline)"))?;
    let resp = client.get(join_url(base, "/v1/openapi.json")).bearer_auth(&token).send().await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!(authenticated_error_message(status, &body));
    }
    let doc: serde_json::Value = resp.json().await?;
    println!("{}", render_manifest_json(&doc));
    Ok(())
}

#[derive(Args)]
struct SessionArgs {
    #[command(subcommand)]
    action: SessionAction,
}

#[derive(Subcommand)]
enum SessionAction {
    /// Print `GET /v1/session`: who the credential is, until when, its effective permissions, the server's features and version.
    Show {
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct PasswordArgs {
    #[command(subcommand)]
    action: PasswordAction,
}

#[derive(Subcommand)]
enum PasswordAction {
    /// Change your own password (`POST /v1/password`, session token only). Stdin carries two lines: the current password, then the
    /// new one. On success every session of yours ends, this one included: log in again.
    Change {
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct ApiKeyArgs {
    #[command(subcommand)]
    action: ApiKeyAction,
}

#[derive(Subcommand)]
enum ApiKeyAction {
    /// Create a key. The plaintext is printed ONCE, on stdout; it cannot be retrieved later.
    Create {
        /// Create the key for this user (an operator acting on ANOTHER user: `admin:users`). Without it the key is your own.
        #[arg(long)]
        username: Option<String>,
        /// Operator label, unique per user.
        #[arg(long)]
        name: String,
        /// Lifetime in seconds (60 .. 10 years). Omit for a key that never expires.
        #[arg(long)]
        expires_in_secs: Option<u64>,
        /// Let the key use the approvals API (`/v1/approvals*`). Only the key's own user may set this.
        #[arg(long, conflicts_with = "tool")]
        approvals: bool,
        /// Make the key a tool-call key: it works only on `/v1/tool-calls`, and only starts calls of the tools named here
        /// (repeat the flag, 1 to 64 tools). The user's grants and the API channel's ceiling still apply.
        #[arg(long)]
        tool: Vec<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List a user's keys (never the plaintext). Without `--username` they are your own.
    List {
        /// An operator listing ANOTHER user's keys (`admin:users`).
        #[arg(long)]
        username: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Revoke a key by id (idempotent). Without `--username` it is one of your own.
    Revoke {
        /// An operator revoking a key of ANOTHER user (`admin:users`).
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Revoke EVERY key of a user in one step (idempotent). Requires admin:users and the same escalation guard as creating a key for
    /// that user. Use it after a password reset: a reset ends sessions, not keys.
    RevokeAll {
        #[arg(long)]
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct ScheduleArgs {
    #[command(subcommand)]
    action: ScheduleAction,
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// List schedules, newest first. Cancelled ones are hidden unless
    /// `--include-cancelled`.
    List {
        /// Filter to one user by username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        include_cancelled: bool,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one schedule by id.
    Get {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Cancel a schedule by id (soft delete, idempotent).
    Cancel {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct IdentityArgs {
    #[command(subcommand)]
    action: IdentityAction,
}

#[derive(Subcommand)]
enum IdentityAction {
    /// List identity links (requires admin:users); `--needs-relink` narrows to those that need a re-link.
    List {
        #[arg(long)]
        needs_relink: bool,
        #[arg(long)]
        channel_instance: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one identity link (`GET /admin/identities/:provider/:subject`).
    Get {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        subject: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Clear needs_relink for a whole channel instance (--channel-instance), or one identity with --native-identity (requires admin:users). Fingerprints are kept.
    ClearRelink {
        #[arg(long)]
        channel_instance: String,
        #[arg(long)]
        native_identity: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
}

/// `GET /admin/identities[?needs_relink=true][&channel_instance=..]`; without `--needs-relink` every link is listed.
fn identity_list_url(
    base: &str,
    needs_relink: bool,
    channel_instance: Option<&str>,
) -> anyhow::Result<reqwest::Url> {
    let mut url = admin_url(base, &["identities"])?;
    {
        let mut q = url.query_pairs_mut();
        if needs_relink {
            q.append_pair("needs_relink", "true");
        }
        if let Some(i) = channel_instance {
            q.append_pair("channel_instance", i);
        }
    }
    Ok(url)
}

const CLEAR_RELINK_WARNING: &str = "warning: clearing re-trusts identities whose number may really have been recycled; re-link by code where you can";

#[derive(Args)]
struct TurnArgs {
    #[command(subcommand)]
    action: TurnAction,
}

#[derive(Subcommand)]
enum TurnAction {
    /// List running and queued turns, oldest first.
    List {
        /// Filter to one user by username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one running or queued turn by id.
    Get {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Cancel a turn by id (running or queued).
    Cancel {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct TaskArgs {
    #[command(subcommand)]
    action: TaskAction,
}

#[derive(Subcommand)]
enum TaskAction {
    /// List tasks, newest first.
    List {
        /// Filter to one user by username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        /// running | completed | failed | cancelled | timed_out
        #[arg(long)]
        status: Option<String>,
        /// Only the tasks the named capability started (the API's `capability` filter).
        #[arg(long)]
        capability: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one task, including its raw result while it is retained.
    Get {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show a task with its direct child tasks and runs as JSON (needs read on admin:tasks and on admin:agent_runs).
    Tree {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Cancel a task by id (idempotent).
    Cancel {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct ApprovalArgs {
    #[command(subcommand)]
    action: ApprovalAction,
}

#[derive(Subcommand)]
enum ApprovalAction {
    /// List approvals, newest first.
    List {
        /// Filter to one user by username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        /// pending | approved | denied | expired | cancelled | refused (operators only)
        #[arg(long)]
        status: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one approval.
    Get {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Deny a pending approval as an operator; the model is told an operator declined the call.
    Deny {
        id: uuid::Uuid,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct ConversationArgs {
    #[command(subcommand)]
    action: ConversationAction,
}

#[derive(Subcommand)]
enum ConversationAction {
    /// List conversations. Requires `read admin:conversations`. The global `--limit` caps the rows.
    Ls {
        #[arg(long)]
        channel_instance: Option<String>,
        #[arg(long, conflicts_with = "unowned")]
        user: Option<String>,
        /// Only shared (NULL-owner) conversations, i.e. legacy ones an operator can bind with `set-owner`.
        #[arg(long)]
        unowned: bool,
        #[arg(long = "ref")]
        conversation_ref: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Show one conversation (#121). Requires `read admin:conversations`.
    Get {
        id: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Erase one conversation (the #50 erase). Requires `admin admin:conversations`.
    Rm {
        id: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Bind a shared conversation to a user (never a transfer). Requires `admin admin:conversations`.
    SetOwner {
        id: String,
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Exempt a conversation from retention erasure (idempotent). Requires `admin admin:conversations`.
    Hold {
        id: String,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Remove a conversation's retention hold (idempotent). Requires `admin admin:conversations`.
    Unhold {
        id: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

/// The `conversation ls` query string (no leading `?`); `--unowned` is `unowned=true`.
fn conversation_ls_query(
    channel_instance: Option<&str>,
    user: Option<&str>,
    unowned: bool,
    conversation_ref: Option<&str>,
    limit: Option<u32>,
) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let enc = |v: &str| utf8_percent_encode(v, NON_ALPHANUMERIC).to_string();
    let mut parts: Vec<String> = Vec::new();
    if let Some(i) = channel_instance {
        parts.push(format!("channel_instance={}", enc(i)));
    }
    if unowned {
        parts.push("unowned=true".into());
    } else if let Some(o) = user {
        parts.push(format!("user={}", enc(o)));
    }
    if let Some(r) = conversation_ref {
        parts.push(format!("ref={}", enc(r)));
    }
    if let Some(l) = limit {
        parts.push(format!("limit={l}"));
    }
    parts.join("&")
}

/// One tab-separated row per conversation: `id channel_instance ref owner-username-or-"-" created_at`, plus a final `held` column when the conversation
/// is exempt from retention.
fn render_conversation_rows(items: &serde_json::Value) -> String {
    // Adapter-supplied text: drop control characters (same scheme as `server_error`) so it cannot
    // break the columns or inject terminal escapes.
    let field = |v: &serde_json::Value, k: &str| {
        v[k].as_str()
            .unwrap_or("-")
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
    };
    items
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|c| {
            format!(
                "{}\t{}\t{}\t{}\t{}{}",
                field(c, "id"),
                field(c, "channel_instance"),
                field(c, "ref"),
                field(&c["user"], "username"),
                field(c, "created_at"),
                if c["retention_hold"].as_bool() == Some(true) { "\theld" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Args)]
struct EgressEventsArgs {
    #[command(subcommand)]
    action: EgressEventsAction,
}

#[derive(Subcommand)]
enum EgressEventsAction {
    /// List stored egress events, newest first. Every filter is optional and combinable. All pages are fetched unless the global
    /// `--limit` caps the row count.
    List {
        /// Filter to one user, by user id or username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        /// Only rows of this turn id.
        #[arg(long)]
        turn: Option<String>,
        /// Only rows of this tool.
        #[arg(long)]
        tool: Option<String>,
        /// Only rows with this reason (for example `deny_list`, `dns_failed`).
        #[arg(long)]
        reason: Option<String>,
        /// `broker` or `cni`.
        #[arg(long)]
        source: Option<String>,
        /// RFC3339 timestamp; only rows last seen at or after this instant.
        #[arg(long)]
        since: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct AuditArgs {
    #[command(subcommand)]
    action: AuditAction,
}

#[derive(Subcommand)]
enum AuditAction {
    /// List authorization audit log rows (S3-T3), newest first. Every
    /// filter is optional and independently combinable. All pages are
    /// fetched unless the global `--limit` caps the row count.
    Authz {
        /// Filter to one principal by username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        /// "allow" or "deny".
        #[arg(long)]
        verdict: Option<String>,
        /// Exact resource string match, e.g. "tool:web_search".
        #[arg(long)]
        resource: Option<String>,
        /// RFC3339 timestamp; only rows at or after this instant.
        #[arg(long)]
        since: Option<String>,
        /// RFC3339 timestamp; only rows before this instant.
        #[arg(long)]
        until: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// List YOUR OWN authorization audit rows (`GET /v1/audit`), newest first, with the same filters. No grant is needed.
    Mine {
        /// "allow" or "deny".
        #[arg(long)]
        verdict: Option<String>,
        /// Exact resource string match.
        #[arg(long)]
        resource: Option<String>,
        /// RFC3339 timestamp; only rows at or after this instant.
        #[arg(long)]
        since: Option<String>,
        /// RFC3339 timestamp; only rows before this instant.
        #[arg(long)]
        until: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Stream the authorization audit log as NDJSON on stdout, oldest first (docs/specs/2026-12-01-v2-data-governance.md 7). Rows younger
    /// than five seconds are left for the next pull: resume with `--after-id <last id>`. Prints `exported <n> rows, last id <id>` on
    /// stderr when the stream ended cleanly; a broken stream exits non-zero without that line.
    Export {
        /// Filter to one principal by username. Unknown username -> 404.
        #[arg(long)]
        user: Option<String>,
        /// "allow" or "deny".
        #[arg(long)]
        verdict: Option<String>,
        /// Exact resource string match.
        #[arg(long)]
        resource: Option<String>,
        /// RFC3339 timestamp; only rows at or after this instant.
        #[arg(long)]
        since: Option<String>,
        /// RFC3339 timestamp; only rows before this instant.
        #[arg(long)]
        until: Option<String>,
        /// Only rows with a greater id (the last id of the previous pull).
        #[arg(long)]
        after_id: Option<u64>,
        #[command(flatten)]
        token: TokenArg,
    },
}

/// Exactly one of these two must be supplied -- enforced by clap's
/// `required(true)`/`multiple(false)` group at argument-parsing stage, the
/// same shape `crates/store/src/bin/kubeclaw-store.rs`'s `AdminPassword`
/// uses for its own credential flags.
#[derive(Args)]
#[group(required = true, multiple = false)]
struct LoginPassword {
    /// Password, given directly on the command line.
    ///
    /// WARNING: this puts the plaintext password in the process argv,
    /// which is readable by other users on the host via `ps` or
    /// `/proc/<pid>/cmdline`, and visible in `kubectl describe pod` if this
    /// ever runs as a Job. Prefer `--password-stdin` for automated or
    /// interactive-but-shared use.
    #[arg(long)]
    password: Option<String>,

    /// Read the password from stdin instead of argv (trimmed of a single
    /// trailing newline). The safe choice.
    #[arg(long)]
    password_stdin: bool,
}

// NOT `flatten(TokenArg)` at this level: `TokenArg`'s hand-written `FromArgMatches` errors with
// MissingRequiredArgument when neither --token nor --api-key is present AT THAT LEVEL, which would break
// `users list --token T`. The parent carries both credentials as plain optionals; the subcommands carry the real `TokenArg`.
#[derive(Args)]
#[command(subcommand_negates_reqs = true)]
struct UsersArgs {
    #[command(subcommand)]
    action: Option<UsersAction>,
    #[arg(long, env = "KUBECLAW_ADMIN_TOKEN")]
    token: Option<String>,
    #[arg(long, env = "KUBECLAW_ADMIN_API_KEY")]
    api_key: Option<String>,
}

#[derive(Subcommand)]
enum UsersAction {
    /// List users, optionally filtered. Requires admin:users.
    List {
        /// active, disabled or pending.
        #[arg(long)]
        status: Option<String>,
        /// RFC 3339; only users created at or after it (users from before the upgrade have no creation time and never match).
        #[arg(long)]
        since: Option<String>,
        /// RFC 3339; only users created before it.
        #[arg(long)]
        until: Option<String>,
        #[command(flatten)]
        token: TokenArg,
    },
    /// Approve a pending user (POST /admin/users/:username/approve); prints the returned user as JSON.
    Approve {
        username: String,
        #[command(flatten)]
        token: TokenArg,
    },
}

#[derive(Args)]
struct RegistrationArgs {
    #[command(subcommand)]
    action: RegistrationAction,
}

#[derive(Subcommand)]
enum RegistrationAction {
    /// Print the current policy as JSON.
    Get {
        #[command(flatten)]
        token: TokenArg,
    },
    /// Replace the policy (PUT /admin/registration); prints the stored policy as JSON.
    Set {
        /// open, closed or approval.
        #[arg(long)]
        mode: String,
        /// A group the `groups` claim must contain (repeatable; any one suffices). None given = no group gate.
        #[arg(long = "allowed-group")]
        allowed_group: Vec<String>,
        /// A verified-email domain (repeatable; any one suffices). None given = no domain gate.
        #[arg(long = "allowed-email-domain")]
        allowed_email_domain: Vec<String>,
        /// Cap on users waiting in `pending` (approval mode), 1..=100000.
        #[arg(long, default_value_t = 1000)]
        pending_max: u32,
        #[command(flatten)]
        token: TokenArg,
    },
}

/// The caller's credential: a session token (`--token`) or an admin API key
/// (`--api-key`). Both go out as the same `Authorization: Bearer` value, so
/// the rest of the CLI only ever sees `token`; the key wins when both are set.
struct TokenArg {
    token: String,
}

#[derive(Args)]
struct TokenArgRaw {
    /// Session token from a prior `login`/`login-oidc`.
    ///
    /// Prefer the KUBECLAW_ADMIN_TOKEN environment variable over this flag
    /// for the same argv-leak reason `--password` carries above: a token
    /// on the command line is readable via `ps` / `/proc/<pid>/cmdline` /
    /// `kubectl describe pod`.
    #[arg(
        long,
        env = "KUBECLAW_ADMIN_TOKEN",
        required_unless_present = "api_key"
    )]
    token: Option<String>,
    /// Admin API key (`kcak_...`, see `api-key create`) to authenticate with
    /// instead of a session token. Same argv-leak advice: prefer the
    /// KUBECLAW_ADMIN_API_KEY environment variable.
    #[arg(long, env = "KUBECLAW_ADMIN_API_KEY")]
    api_key: Option<String>,
}

impl clap::FromArgMatches for TokenArg {
    fn from_arg_matches(m: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let raw = TokenArgRaw::from_arg_matches(m)?;
        let token = raw.api_key.or(raw.token).ok_or_else(|| {
            clap::Error::raw(
                clap::error::ErrorKind::MissingRequiredArgument,
                "one of --token or --api-key is required\n",
            )
        })?;
        Ok(TokenArg { token })
    }

    fn update_from_arg_matches(&mut self, m: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(m)?;
        Ok(())
    }
}

impl Args for TokenArg {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        TokenArgRaw::augment_args(cmd)
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        TokenArgRaw::augment_args_for_update(cmd)
    }
}

/// Joins `base` and `path`, collapsing exactly one trailing slash on `base`
/// so `.../` + `/v1/session` never produces a double slash.
fn join_url(base: &str, path: &str) -> String {
    format!("{}{}", base.strip_suffix('/').unwrap_or(base), path)
}

/// Builds `{base}/admin/registry/{segment}[/{name}]`. `name` comes from a
/// manifest's own `"name"`/`"type"` field (registry `put`) or an operator's
/// `--name` flag (`get`/`list`/`delete`) -- both are attacker-reachable
/// strings, not path syntax, so they must never be spliced into a URL path
/// directly (a name like `"../capabilities/evil"` must stay one segment
/// under `segment`'s own route, never reach a sibling kind's route or
/// escape `/admin/registry` entirely). Delegates to `admin_url` below,
/// which generalizes this exact segment-push construction (Task 16) --
/// kept as its own named function since every call site names its
/// two/three registry-shaped arguments (`segment`, `name`) rather than
/// building a `&[&str]` slice inline.
fn registry_url(base: &str, segment: &str, name: Option<&str>) -> anyhow::Result<reqwest::Url> {
    match name {
        Some(name) => admin_url(base, &["registry", segment, name]),
        None => admin_url(base, &["registry", segment]),
    }
}

/// Builds `{base}/admin/{segments[0]}/{segments[1]}/...`, appending each
/// element of `segments` via `Url::path_segments_mut().push(..)` -- same
/// rationale as `registry_url` above: a role name, username or
/// channel-instance id is attacker-reachable data (an operator's `--name`/
/// `--username`/positional id, or a value pulled out of a manifest file),
/// never path syntax, so it must never be spliced into a URL path via
/// `format!`. `push()` treats each element as one opaque, percent-encoded
/// segment ('/' becomes `%2F`) and never special-cases `.`/`..`, so a value
/// like `"../roles/admin"` stays a single segment under its own route and
/// can never reach a sibling route or escape `/admin` entirely.
fn admin_url(base: &str, segments: &[&str]) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base).with_context(|| format!("parsing --url {base:?}"))?;
    {
        let mut path_segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("--url {base:?} cannot be a base for a path"))?;
        path_segments.push("admin");
        for segment in segments {
            path_segments.push(segment);
        }
    }
    Ok(url)
}

/// Builds `{base}/v1/{segments...}` (the user-facing routes of the admin listener), each segment one percent-encoded path segment, as
/// `admin_url` does for `/admin/...`.
fn v1_url(base: &str, segments: &[&str]) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base).with_context(|| format!("parsing --url {base:?}"))?;
    {
        let mut path_segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("--url {base:?} cannot be a base for a path"))?;
        path_segments.push("v1");
        for segment in segments {
            path_segments.push(segment);
        }
    }
    Ok(url)
}

/// The `POST /v1/agent-runs` body: `deadline_secs` and `approvals` only when given.
fn run_start_body(
    profile: &str,
    task: &str,
    deadline_secs: Option<u64>,
    approvals: bool,
) -> serde_json::Value {
    let mut body = serde_json::json!({"profile": profile, "task": task});
    if let Some(d) = deadline_secs {
        body["deadline_secs"] = serde_json::json!(d);
    }
    if approvals {
        body["approvals"] = serde_json::json!(true);
    }
    body
}

/// `{base}/v1/agent-runs/{id}[?wait=N]` (`wait` 0 is left out: the same as absent).
fn run_get_url(base: &str, id: &uuid::Uuid, wait: u64) -> anyhow::Result<reqwest::Url> {
    let mut url = v1_url(base, &["agent-runs", &id.to_string()])?;
    if wait > 0 {
        url.query_pairs_mut().append_pair("wait", &wait.to_string());
    }
    Ok(url)
}

/// Whether a run object says it has ended: the server's `terminal` flag (one function there decides, so a new final status needs no change
/// here). An object without the flag falls back to its status: anything other than `pending`, `running` and `waiting` is final, so a
/// wait can never poll forever.
fn run_is_terminal(view: &serde_json::Value) -> bool {
    match view["terminal"].as_bool() {
        Some(flag) => flag,
        None => !matches!(view["status"].as_str(), Some("pending" | "running" | "waiting")),
    }
}

/// The next long-poll step of `run wait`: 25 seconds at most, and no more than `remaining` when a timeout applies. `None`: out of time.
fn run_wait_step(remaining: Option<u64>) -> Option<u64> {
    match remaining {
        None => Some(25),
        Some(0) => None,
        Some(r) => Some(r.min(25)),
    }
}

/// The task text of `run start`: `--task`, or the file `--task-file` (stdin for `-`). One trailing newline of a file is dropped.
fn run_task_text(task: Option<String>, task_file: Option<String>) -> anyhow::Result<String> {
    match (task, task_file) {
        (Some(t), None) => Ok(t),
        (None, Some(path)) => {
            let text = if path == "-" {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf).context("reading the task from stdin")?;
                buf
            } else {
                std::fs::read_to_string(&path).with_context(|| format!("reading --task-file {path}"))?
            };
            Ok(trim_trailing_newline(&text).to_string())
        }
        _ => anyhow::bail!("give exactly one of --task and --task-file"),
    }
}

/// A non-success answer of the run commands: the status is kept so a caller can tell a retryable one (429, 5xx) from a refusal.
#[derive(Debug)]
struct RunHttpError {
    status: reqwest::StatusCode,
    message: String,
}

impl std::fmt::Display for RunHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RunHttpError {}

/// Whether a failed run request is worth repeating: a 429 or a 5xx answer, or a transport failure (no answer at all). A 4xx refusal is not.
fn run_error_is_retryable(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<RunHttpError>() {
        Some(e) => e.status == reqwest::StatusCode::TOO_MANY_REQUESTS || e.status.is_server_error(),
        None => error.downcast_ref::<reqwest::Error>().is_some_and(run_transport_error_is_retryable),
    }
}

/// Which transport failures are worth repeating: no connection, a timeout, or a request that went wrong in flight; not a malformed
/// request (a builder error) or a body that does not decode.
fn run_transport_error_is_retryable(error: &reqwest::Error) -> bool {
    !error.is_builder() && (error.is_connect() || error.is_timeout() || error.is_request())
}

/// How many times `run wait` repeats one failed poll, and the pause before repeat `attempt` (0-based): 500 ms doubling to 5 s.
const RUN_RETRIES: u32 = 8;
fn run_retry_pause(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_millis((500u64 << attempt.min(4)).min(5_000))
}

/// Whether waiting out the pause before retry `attempt` would pass `deadline`.
fn run_retry_past(deadline: Option<std::time::Instant>, attempt: u32) -> bool {
    deadline.is_some_and(|d| std::time::Instant::now() + run_retry_pause(attempt) >= d)
}

/// A GET of a run that repeats a retryable failure (429, 5xx, transport) up to [`RUN_RETRIES`] times with a short backoff; any other
/// error, or the last one, is returned. A retry never starts or sleeps past `deadline` (the overall `--timeout` of `run wait`).
async fn run_get_retrying(
    client: &reqwest::Client,
    url: reqwest::Url,
    token: &str,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<serde_json::Value> {
    let mut attempt = 0;
    loop {
        match run_request(client, reqwest::Method::GET, url.clone(), token, None, None).await {
            Ok((_, view)) => return Ok(view),
            Err(error) if attempt < RUN_RETRIES && run_error_is_retryable(&error) && !run_retry_past(deadline, attempt) => {
                eprintln!("run: {error:#}; retrying");
                tokio::time::sleep(run_retry_pause(attempt)).await;
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// One request of the run commands: the status and the JSON body (`Null` for an empty one); a non-success status is an error with the
/// server's message.
async fn run_request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: reqwest::Url,
    token: &str,
    body: Option<&serde_json::Value>,
    idempotency_key: Option<&str>,
) -> anyhow::Result<(reqwest::StatusCode, serde_json::Value)> {
    let mut req = client.request(method, url).bearer_auth(token);
    if let Some(key) = idempotency_key {
        req = req.header("Idempotency-Key", key);
    }
    if let Some(body) = body {
        req = req.json(body);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(RunHttpError { status, message: rbac_error_message(status, &text) }.into());
    }
    let value = if text.is_empty() { serde_json::Value::Null } else { serde_json::from_str(&text)? };
    Ok((status, value))
}

/// Trims exactly one trailing newline, matching `kubeclaw-store`'s
/// `--admin-password-stdin` handling: `"x\n"` -> `"x"`, `"x"` -> `"x"`,
/// `"x\n\n"` -> `"x\n"` (only the last newline goes).
fn trim_trailing_newline(s: &str) -> &str {
    s.strip_suffix('\n').unwrap_or(s)
}

/// Hard cap on pages followed by `list_all` (500 rows each at most).
const MAX_LIST_PAGES: usize = 10_000;

/// Fetches a list endpoint (`{"items": [...], "next_cursor": ...}`) page by page and returns the concatenated `items`
/// as one JSON array. `max` (the global `--limit`) caps the rows returned and the page size requested; without it every
/// page is fetched (`--limit` is the bound on memory for a large list). A cursor that repeats, or more than
/// `MAX_LIST_PAGES` pages, is an error rather than an endless loop.
async fn list_all(
    client: &reqwest::Client,
    url: reqwest::Url,
    token: &str,
    max: Option<u32>,
    error_message: fn(reqwest::StatusCode, &str) -> String,
) -> anyhow::Result<serde_json::Value> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pages = 0usize;
    loop {
        pages += 1;
        anyhow::ensure!(
            pages <= MAX_LIST_PAGES,
            "list did not end after {MAX_LIST_PAGES} pages; use --limit"
        );
        let mut page_url = url.clone();
        {
            let mut q = page_url.query_pairs_mut();
            if let Some(m) = max {
                let want = (m as usize).saturating_sub(items.len()).clamp(1, 500);
                q.append_pair("limit", &want.to_string());
            }
            if let Some(c) = &cursor {
                q.append_pair("cursor", c);
            }
        }
        let resp = client.get(page_url).bearer_auth(token).send().await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!(error_message(status, &body));
        }
        let mut page: serde_json::Value =
            serde_json::from_str(&body).context("parsing list response")?;
        let Some(page_items) = page.get_mut("items").and_then(|i| i.as_array_mut()) else {
            anyhow::bail!("list response has no `items` array");
        };
        items.append(page_items);
        if let Some(m) = max {
            if items.len() >= m as usize {
                items.truncate(m as usize);
                break;
            }
        }
        match page.get("next_cursor").and_then(|c| c.as_str()) {
            Some(c) => {
                anyhow::ensure!(
                    seen_cursors.insert(c.to_string()),
                    "the server returned the same next_cursor twice; refusing to loop"
                );
                cursor = Some(c.to_string());
            }
            None => break,
        }
    }
    Ok(serde_json::Value::Array(items))
}

/// `GET`s one item URL and prints the resource as indented JSON.
async fn get_item(
    client: &reqwest::Client,
    url: reqwest::Url,
    token: &str,
    error_message: fn(reqwest::StatusCode, &str) -> String,
) -> anyhow::Result<()> {
    let resp = client.get(url).bearer_auth(token).send().await?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(error_message(status, &body));
    }
    println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
    Ok(())
}

/// The `(subject_kind, subject)` path segments of a quota item URL, from the CLI's `--user`/`--channel-instance` pair.
fn quota_item_segments(subject: &QuotaSubjectArg, kind: &str) -> [String; 3] {
    match (&subject.user, &subject.channel_instance) {
        (Some(u), _) => ["user".to_string(), u.clone(), kind.to_string()],
        (None, Some(c)) => ["channel_instance".to_string(), c.clone(), kind.to_string()],
        // clap's group guarantees exactly one is given.
        (None, None) => [String::new(), String::new(), kind.to_string()],
    }
}

/// The `POST /v1/api-keys` and `POST /admin/users/:username/api-keys` body.
fn api_key_create_body(name: &str, expires_in_secs: Option<u64>, approvals: bool) -> serde_json::Value {
    let mut body = serde_json::json!({ "name": name });
    if let Some(s) = expires_in_secs {
        body["expires_in_secs"] = s.into();
    }
    if approvals {
        body["approvals"] = true.into();
    }
    body
}

/// Pretty-prints a manifest (or list of manifests) response body as
/// indented JSON -- there is no fixed column set to tabulate the way
/// the list commands share (different shapes across kinds), so this is the
/// honest rendering.
fn render_manifest_json(body: &serde_json::Value) -> String {
    serde_json::to_string_pretty(body).unwrap_or_else(|_| body.to_string())
}

/// The `GET /admin/tasks` URL for `task list`: only the keys that are set, in the order user, status, capability.
fn task_list_url(
    base: &str,
    user: Option<&str>,
    status: Option<&str>,
    capability: Option<&str>,
) -> anyhow::Result<reqwest::Url> {
    let mut url = admin_url(base, &["tasks"])?;
    {
        let mut q = url.query_pairs_mut();
        for (key, value) in [("user", user), ("status", status), ("capability", capability)] {
            if let Some(v) = value {
                q.append_pair(key, v);
            }
        }
    }
    Ok(url)
}

/// `GET /admin/tasks/<id>/tree`, returned as pretty JSON. The text is not made terminal-safe: it stays JSON, whose
/// string escaping covers control characters.
async fn task_tree(
    client: &reqwest::Client,
    base_url: &str,
    id: uuid::Uuid,
    token: &str,
) -> anyhow::Result<String> {
    let url = admin_url(base_url, &["tasks", &id.to_string(), "tree"])?;
    let resp = client.get(url).bearer_auth(token).send().await?;
    let st = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !st.is_success() {
        anyhow::bail!(rbac_error_message(st, &body));
    }
    Ok(render_manifest_json(&serde_json::from_str(&body)?))
}

/// The `POST /v1/session` body for a local account. A function, not an
/// inline `json!` in `main`, so the exact wire shape is pinned by a test --
/// this literal has to agree with `crates/coordinator/src/auth/mod.rs`'s
/// `Credentials` enum (`#[serde(tag = "type", rename_all = "snake_case")]`)
/// and nothing in the type system enforces that.
fn local_credentials(username: &str, password: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "local",
        "username": username,
        "password": password,
    })
}

/// The `POST /v1/session` body for an OIDC ID token. Same reasoning as
/// `local_credentials` above.
fn oidc_credentials(id_token: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "oidc",
        "id_token": id_token,
    })
}

/// The `POST /admin/channel-tokens` body (Task 3's route contract, B8).
/// `entries` empty means "omit the field entirely from the body" -- an
/// explicit `"entries": []` means something different server-side (a
/// channel type with an empty `allowed_entries` still refuses that), so
/// this must never synthesize one. `ttl_secs: None` omits that field the
/// same way, letting the server apply its own default rather than this CLI
/// re-deciding it; `kubeclaw-admin`'s own `--ttl-secs` flag always carries a
/// value (`default_value_t`), so the call site always passes `Some`, but the
/// option keeps this function's own contract honest independent of that.
fn channel_token_request(
    channel_type: &str,
    workload: &str,
    principal: &str,
    entries: &[String],
    ttl_secs: Option<u64>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "channel_type": channel_type,
        "workload": workload,
        "principal": principal,
    });
    if !entries.is_empty() {
        body["entries"] = serde_json::json!(entries);
    }
    if let Some(ttl_secs) = ttl_secs {
        body["ttl_secs"] = serde_json::json!(ttl_secs);
    }
    body
}

/// The `PUT`/`DELETE /admin/quota` request body. `subject` always carries
/// both `user`/`channel_instance` keys (one `Some`, one `None` --
/// `QuotaSubjectArg`'s own clap group already guarantees exactly one), since
/// the server's `AdminJson` deserializes `Option<String>` fields whether
/// present-as-null or simply absent identically; this is just the more
/// literal wire shape of the two. `kind`/`capacity`/`refill_per_second` are
/// omitted entirely for `delete`, which needs only `subject`+`kind`.
fn quota_subject_request(
    subject: &QuotaSubjectArg,
    kind: Option<&str>,
    capacity: Option<f64>,
    refill_per_second: Option<f64>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "subject": {
            "user": subject.user,
            "channel_instance": subject.channel_instance,
        },
    });
    if let Some(kind) = kind {
        body["kind"] = serde_json::json!(kind);
    }
    if let Some(capacity) = capacity {
        body["capacity"] = serde_json::json!(capacity);
    }
    if let Some(refill_per_second) = refill_per_second {
        body["refill_per_second"] = serde_json::json!(refill_per_second);
    }
    body
}

/// The `(subject_kind, subject)` path segments of a usage budget URL (`admin_url` percent-encodes each, so `svc:docs` is `svc%3Adocs`).
fn usage_subject(subject: &UsageSubjectArg) -> (&'static str, String) {
    match (&subject.user, &subject.group, &subject.channel_instance) {
        (Some(u), _, _) => ("user", u.clone()),
        (None, Some(g), _) => ("group", g.clone()),
        (None, None, Some(c)) => ("channel_instance", c.clone()),
        // clap's group guarantees exactly one is given.
        (None, None, None) => ("", String::new()),
    }
}

/// The `PUT /admin/usage/budgets` body. The limit is a JSON integer for `tokens` and the decimal string for `cost_usd`.
fn usage_budget_body(
    subject: &UsageSubjectArg,
    metric: UsageMetric,
    period: UsagePeriod,
    max: &str,
) -> anyhow::Result<serde_json::Value> {
    let (kind, name) = usage_subject(subject);
    let limit = match metric {
        UsageMetric::Tokens => serde_json::json!(max.parse::<u64>().map_err(
            |_| anyhow::anyhow!("a tokens budget needs a positive integer --max, got {max:?}")
        )?),
        UsageMetric::CostUsd => serde_json::json!(max),
    };
    Ok(serde_json::json!({
        "subject": { kind: name },
        "metric": metric.wire(),
        "period": period.wire(),
        "limit": limit,
    }))
}

/// Strips control characters from server-supplied text (names, models) before it reaches a terminal.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Left-aligned columns separated by two spaces; the last column is not padded.
fn render_columns(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<String>| {
        let last = cells.len() - 1;
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i == last {
                    c.clone()
                } else {
                    format!("{c:<w$}", w = widths[i])
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    std::iter::once(line(headers.iter().map(|h| h.to_string()).collect()))
        .chain(rows.iter().map(|r| line(r.clone())))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A budget's subject as the server shows it: `user alice`, `group eng` or `channel c1`.
fn usage_subject_text(b: &serde_json::Value) -> String {
    let s = &b["subject"];
    for (k, label) in [
        ("user", "user"),
        ("group", "group"),
        ("channel_instance", "channel"),
    ] {
        if let Some(v) = s[k].as_str() {
            return format!("{label} {}", clean(v));
        }
    }
    "-".to_string()
}

/// A budget amount: tokens as an integer, cost as `$<decimal>`.
fn usage_amount(b: &serde_json::Value, v: &serde_json::Value) -> String {
    match (b["metric"].as_str(), v.as_str()) {
        (Some("cost_usd"), Some(d)) => format!("${}", clean(d)),
        _ => v.to_string(),
    }
}

fn usage_budget_row(b: &serde_json::Value) -> Vec<String> {
    vec![
        usage_subject_text(b),
        clean(b["metric"].as_str().unwrap_or("-")),
        clean(b["period"].as_str().unwrap_or("-")),
        usage_amount(b, &b["spent"]),
        usage_amount(b, &b["limit"]),
        b["unpriced_calls"].to_string(),
        clean(b["resets_at"].as_str().unwrap_or("-")),
    ]
}

const USAGE_BUDGET_HEADERS: [&str; 7] = [
    "SUBJECT",
    "METRIC",
    "PERIOD",
    "SPENT",
    "LIMIT",
    "UNPRICED",
    "RESETS_AT",
];

/// A table of budgets (`usage budget list`, `show`, `set`).
fn render_usage_budgets(items: &[serde_json::Value]) -> String {
    let rows: Vec<Vec<String>> = items.iter().map(usage_budget_row).collect();
    render_columns(&USAGE_BUDGET_HEADERS, &rows)
}

/// The `usage report` table: one row per key, then the range line.
fn render_usage_report(body: &serde_json::Value) -> String {
    let rows: Vec<Vec<String>> = body["rows"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|r| {
            vec![
                match r["key"].as_str() {
                    Some("") | None => "-".to_string(),
                    Some(k) => clean(k),
                },
                r["tokens"].to_string(),
                r["input_tokens"].to_string(),
                r["cache_creation_tokens"].to_string(),
                r["cache_read_tokens"].to_string(),
                r["output_tokens"].to_string(),
                format!("${}", clean(r["cost_usd"].as_str().unwrap_or("0"))),
                r["calls"].to_string(),
                r["unpriced_calls"].to_string(),
            ]
        })
        .collect();
    let key = clean(body["group_by"].as_str().unwrap_or("key")).to_uppercase();
    let table = render_columns(
        &[
            &key,
            "TOKENS",
            "INPUT",
            "CACHE_WRITE",
            "CACHE_READ",
            "OUTPUT",
            "COST",
            "CALLS",
            "UNPRICED",
        ],
        &rows,
    );
    format!(
        "{} to {}\n{table}",
        clean(body["from_date"].as_str().unwrap_or("?")),
        clean(body["to_date"].as_str().unwrap_or("?"))
    )
}

/// The `usage calls` table, one row per ledger row.
fn render_usage_calls(items: &serde_json::Value) -> String {
    let rows: Vec<Vec<String>> = items
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|c| {
            let s = |k: &str| clean(c[k].as_str().unwrap_or("-"));
            vec![
                s("created_at"),
                s("user"),
                s("channel_instance"),
                s("source"),
                s("model"),
                c["input_tokens"].to_string(),
                c["cache_creation_tokens"].to_string(),
                c["cache_read_tokens"].to_string(),
                c["output_tokens"].to_string(),
                c["cost_usd"]
                    .as_str()
                    .map_or("-".to_string(), |d| format!("${}", clean(d))),
            ]
        })
        .collect();
    render_columns(
        &[
            "CREATED_AT",
            "USER",
            "CHANNEL",
            "SOURCE",
            "MODEL",
            "INPUT",
            "CACHE_WRITE",
            "CACHE_READ",
            "OUTPUT",
            "COST",
        ],
        &rows,
    )
}

/// `GET`s `url` and returns the JSON body.
async fn get_json(
    client: &reqwest::Client,
    url: reqwest::Url,
    token: &str,
) -> anyhow::Result<serde_json::Value> {
    let resp = client.get(url).bearer_auth(token).send().await?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(rbac_error_message(status, &body));
    }
    serde_json::from_str(&body).context("parsing the response")
}

/// Appends each `Some` filter as a query pair.
fn with_query(mut url: reqwest::Url, pairs: &[(&str, &Option<String>)]) -> reqwest::Url {
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in pairs {
            if let Some(v) = v {
                q.append_pair(k, v);
            }
        }
    }
    url
}

/// The largest value `PUT /admin/secrets/:name` accepts (mirrors `admin::secret_routes::MAX_SECRET_VALUE_BYTES`); checked here only
/// to fail before sending.
const MAX_SECRET_VALUE_BYTES: usize = 8192;

/// The `PUT /admin/secrets/:name` body, serialized straight from the borrowed value (no intermediate JSON tree holding a copy).
#[derive(serde::Serialize)]
struct SecretValueBody<'a> {
    value: &'a str,
}

/// Trims exactly one trailing newline (`\n` or `\r\n`) and nothing else, so a multi-line PEM keeps its inner newlines. Refuses an
/// empty value and one over 8192 bytes. The result is `Zeroizing` so the CLI does not leave the value in freed memory.
fn secret_value_from(raw: &str) -> anyhow::Result<zeroize::Zeroizing<String>> {
    let trimmed = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    anyhow::ensure!(!trimmed.is_empty(), "the secret value is empty");
    anyhow::ensure!(
        trimmed.len() <= MAX_SECRET_VALUE_BYTES,
        "the secret value is longer than {MAX_SECRET_VALUE_BYTES} bytes"
    );
    Ok(zeroize::Zeroizing::new(trimmed.to_string()))
}

/// Reads at most `MAX_SECRET_VALUE_BYTES` plus an optional `\r\n` from `r` into a fixed, pre-sized zeroizing buffer (so nothing
/// is reallocated and left behind), refusing anything longer WITHOUT reading the rest of an unbounded source.
fn read_bounded(r: impl Read) -> anyhow::Result<zeroize::Zeroizing<Vec<u8>>> {
    let cap = MAX_SECRET_VALUE_BYTES + 3;
    let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(cap));
    r.take(cap as u64).read_to_end(&mut buf)?;
    anyhow::ensure!(
        buf.len() <= MAX_SECRET_VALUE_BYTES + 2,
        "the secret value is longer than {MAX_SECRET_VALUE_BYTES} bytes"
    );
    Ok(buf)
}

fn read_secret_value(source: &SecretValueSource) -> anyhow::Result<zeroize::Zeroizing<String>> {
    let raw = if source.from_stdin {
        read_bounded(std::io::stdin().lock())?
    } else {
        let path = source
            .from_file
            .as_ref()
            .expect("clap's required ArgGroup guarantees exactly one value source");
        let file = std::fs::File::open(path)
            .with_context(|| format!("reading the secret value from {}", path.display()))?;
        let meta = file
            .metadata()
            .with_context(|| format!("reading the secret value from {}", path.display()))?;
        // /dev/zero, a FIFO or a directory is never a secret file; refuse before reading anything.
        anyhow::ensure!(meta.is_file(), "{} is not a regular file", path.display());
        anyhow::ensure!(
            meta.len() <= (MAX_SECRET_VALUE_BYTES + 2) as u64,
            "the secret value is longer than {MAX_SECRET_VALUE_BYTES} bytes"
        );
        read_bounded(file)?
    };
    let text = std::str::from_utf8(&raw)
        .map_err(|_| anyhow::anyhow!("the secret value is not valid UTF-8"))?;
    secret_value_from(text)
}

/// The `message` of the server's JSON error body (`{"code","message",...}`, forgejo #22), made safe to print: control
/// characters are dropped so a hostile answer cannot smuggle terminal escapes, and the length is capped. `None` for a body
/// that is not that shape (an older coordinator, a proxy's HTML), a 401 (the CLI's own text tells the operator to log in
/// again), or an empty message. The callers keep their status prefixes (`rejected: `, `conflict: `, `not authorized: `).
fn server_error(status: reqwest::StatusCode, body: &str) -> Option<String> {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let raw = v.get("message")?.as_str()?;
    let clean: String = raw.chars().filter(|c| !c.is_control()).take(500).collect();
    let clean = clean.trim();
    if clean.is_empty() {
        return None;
    }
    // The stable machine code (#170), so scripts and operators can key on it.
    let code: String = v
        .get("code")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let code = code.trim();
    // The input at fault (`field`): messages carry no request values, so this is what tells an operator which input was wrong.
    let field: String = v
        .get("field")
        .and_then(|f| f.as_str())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let field = field.trim();
    // Every formatter goes through here, so a 404 reads the same everywhere.
    let clean = if status == reqwest::StatusCode::NOT_FOUND {
        format!("not found: {clean}")
    } else {
        clean.to_string()
    };
    Some(match (code.is_empty(), field.is_empty()) {
        (true, true) => clean,
        (false, true) => format!("{clean} ({code})"),
        (false, false) => format!("{clean} ({code}, field: {field})"),
        (true, false) => format!("{clean} (field: {field})"),
    })
}

/// Explains the two answers specific to the secret routes; everything else is `rbac_error_message`. A body is never echoed
/// verbatim for these codes, so a hostile coordinator answer cannot smuggle text into the operator's terminal.
fn secret_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if let Some(message) = server_error(status, body) {
        return message;
    }
    if status == reqwest::StatusCode::CONFLICT && body.trim() == "backend_read_only" {
        "the configured secret backend is read-only (KUBECLAW_SECRET_BACKEND=file): use `secret register` for an external reference, or switch the backend".to_string()
    } else if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
        "the secret store is unavailable; nothing was changed".to_string()
    } else {
        rbac_error_message(status, body)
    }
}

/// The `POST /admin/services` body. `secret` is present only for a shared service; a template carries `per_user: true` and no key.
fn service_add_request(
    name: &str,
    url: &str,
    auth: &str,
    secret: Option<&str>,
    per_user: bool,
) -> serde_json::Value {
    let mut body =
        serde_json::json!({ "name": name, "url": url, "auth": auth, "per_user": per_user });
    if let Some(secret) = secret {
        body["secret"] = serde_json::json!(secret);
    }
    body
}

/// Maps the login (`POST /v1/session`) response status to an exit message that reveals
/// nothing the server didn't. Deliberately takes no username/password
/// parameter -- there is nothing here to interpolate even by mistake.
fn login_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        "authentication failed".to_string()
    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        "login throttled: too many failed attempts; wait and retry".to_string()
    } else if let Some(message) = server_error(status, body) {
        message
    } else if status.is_server_error() {
        format!("{status}: {body}")
    } else {
        status.to_string()
    }
}

/// Maps an authenticated command's (non-2xx) response status to an exit
/// message that reveals nothing the server didn't.
fn authenticated_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if let Some(message) = server_error(status, body) {
        return if status == reqwest::StatusCode::FORBIDDEN {
            format!("not authorized: {message}")
        } else {
            message
        };
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        "not authenticated: token missing, invalid or expired".to_string()
    } else if status == reqwest::StatusCode::FORBIDDEN {
        "not authorized: this account lacks the required admin grant".to_string()
    } else if status.is_server_error() {
        format!("{status}: {body}")
    } else {
        status.to_string()
    }
}

/// The message shared by both identity commands for 400: the server
/// rejected the request itself (an invalid provider, or an empty subject/
/// username), as distinct from 404/409's "well-formed request, denied
/// outcome".
const INVALID_IDENTITY_REQUEST_MESSAGE: &str =
    "invalid request: provider must be \"channel:<instance-id>\" (e.g. \"channel:matrix-1\"), \
     and subject/username must not be empty";

/// Maps `POST /admin/identities`'s (non-2xx) response status to an exit
/// message, extending `authenticated_error_message` with the outcomes
/// specific to linking (spec M15): 409 (already linked, even to this same
/// user -- create-only, never an upsert), 404 (no such username), and 400
/// (an invalid provider or an empty subject/username).
fn link_identity_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if let Some(message) = server_error(status, body) {
        return message;
    }
    if status == reqwest::StatusCode::CONFLICT {
        "already linked: this identity is already linked to a user; unlink it first".to_string()
    } else if status == reqwest::StatusCode::NOT_FOUND {
        "unknown username".to_string()
    } else if status == reqwest::StatusCode::BAD_REQUEST {
        INVALID_IDENTITY_REQUEST_MESSAGE.to_string()
    } else {
        authenticated_error_message(status, body)
    }
}

/// Maps `DELETE /admin/identities`'s (non-2xx) response status to an exit
/// message, extending `authenticated_error_message` with 404 (nothing to
/// unlink) and 400 (an invalid provider or an empty subject).
fn unlink_identity_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if let Some(message) = server_error(status, body) {
        return message;
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        "no such link".to_string()
    } else if status == reqwest::StatusCode::BAD_REQUEST {
        INVALID_IDENTITY_REQUEST_MESSAGE.to_string()
    } else {
        authenticated_error_message(status, body)
    }
}

/// Terminal-safe text: every control character (C0, DEL, C1: ESC and CSI included), bidi control, zero-width character and
/// line/paragraph separator becomes `?`, so a hostile tool name or description cannot repaint or reorder the operator's screen.
fn sanitize_terminal(s: &str) -> String {
    s.chars()
        .map(|c| {
            let hostile = c.is_control()
                || matches!(
                    c,
                    '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
                );
            if hostile {
                '?'
            } else {
                c
            }
        })
        .collect()
}

fn render_tools_table(body: &serde_json::Value) -> String {
    let cell = |v: &serde_json::Value| sanitize_terminal(v.as_str().unwrap_or("-"));
    let mut out = format!(
        "checked_at: {}\nchanged_at: {}\npartial: {}\n",
        cell(&body["checked_at"]),
        cell(&body["changed_at"]),
        body["partial"].as_bool().unwrap_or(false)
    );
    let tools = body["tools"].as_array().cloned().unwrap_or_default();
    if tools.is_empty() {
        out.push_str("(no tools recorded: the surface appears after the next health probe)\n");
        return out;
    }
    out.push_str(&format!("{:<32} {:<9} {:<13} {:<64}  {}\n", "NAME", "STATUS", "REASON", "SHA256", "DESCRIPTION"));
    for t in &tools {
        let desc: String = sanitize_terminal(t["description"].as_str().unwrap_or("")).chars().take(80).collect();
        out.push_str(&format!(
            "{:<32} {:<9} {:<13} {:<64}  {}\n",
            cell(&t["name"]),
            cell(&t["status"]),
            cell(&t["reason"]),
            cell(&t["sha256"]),
            desc
        ));
    }
    out
}

/// Maps a registry route's (non-2xx) response status to an exit message.
/// 400's body IS the useful part (the schema/semantic validation failure
/// naming exactly what was wrong with the manifest), unlike every other
/// mapped message in this file, which is deliberately generic.
fn registry_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if let Some(message) = server_error(status, body) {
        if status == reqwest::StatusCode::BAD_REQUEST {
            return format!("manifest rejected: {message}");
        }
        if status != reqwest::StatusCode::FORBIDDEN {
            return message;
        }
    }
    if status == reqwest::StatusCode::BAD_REQUEST {
        format!("manifest rejected: {body}")
    } else if status == reqwest::StatusCode::CONFLICT && !body.trim().is_empty() {
        // A 409 with a body (e.g. a taken workload pair) says what conflicted; show it.
        body.trim().to_string()
    } else if status == reqwest::StatusCode::CONFLICT {
        // Empty body: the delete-channel InUse 409.
        "in use: a channel_instance still references this channel manifest; delete it first"
            .to_string()
    } else if status == reqwest::StatusCode::NOT_FOUND {
        "not found".to_string()
    } else {
        authenticated_error_message(status, body)
    }
}

/// Sandbox registry errors: a 400 shows the server's `field` and `message`; a 404 names the sandbox.
fn sandbox_error_message(status: reqwest::StatusCode, body: &str, name: Option<&str>) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_str(body).ok();
    if status == reqwest::StatusCode::BAD_REQUEST {
        let clean = |v: &serde_json::Value, key: &str, max: usize| -> Option<String> {
            let t: String = v.get(key)?.as_str()?.chars().filter(|c| !c.is_control()).take(max).collect();
            let t = t.trim().to_string();
            (!t.is_empty()).then_some(t)
        };
        if let Some(v) = &parsed {
            if let Some(message) = clean(v, "message", 500) {
                return match clean(v, "field", 100) {
                    Some(field) => format!("sandbox rejected: {field}: {message}"),
                    None => format!("sandbox rejected: {message}"),
                };
            }
        }
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return match name {
            Some(n) => format!("not found: no sandbox named `{}`", n.chars().filter(|c| !c.is_control()).collect::<String>()),
            None => "not found".to_string(),
        };
    }
    registry_error_message(status, body)
}

/// Volume class errors: 400 and 409 show the server's `field` and `message`, 503 its message; a 404 names the class.
fn volume_error_message(status: reqwest::StatusCode, body: &str, name: Option<&str>) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let clean = |v: &serde_json::Value, key: &str, max: usize| -> Option<String> {
        let t: String = v.get(key)?.as_str()?.chars().filter(|c| !c.is_control()).take(max).collect();
        let t = t.trim().to_string();
        (!t.is_empty()).then_some(t)
    };
    let word = match status {
        reqwest::StatusCode::BAD_REQUEST => Some("volume rejected"),
        reqwest::StatusCode::CONFLICT => Some("conflict"),
        reqwest::StatusCode::SERVICE_UNAVAILABLE => Some("unavailable"),
        _ => None,
    };
    if let (Some(word), Some(v)) = (word, &parsed) {
        if let Some(message) = clean(v, "message", 500) {
            return match clean(v, "field", 100) {
                Some(field) => format!("{word}: {field}: {message}"),
                None => format!("{word}: {message}"),
            };
        }
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return match name {
            Some(n) => format!("not found: no volume class named `{}`", n.chars().filter(|c| !c.is_control()).collect::<String>()),
            None => "not found".to_string(),
        };
    }
    registry_error_message(status, body)
}

/// Reads a rule file; `--apply-to-nested` sets the field over the file's own value (a non-object body is left for the server to refuse).
fn read_tool_output_rule_file(file: &std::path::Path, apply_to_nested: bool) -> anyhow::Result<serde_json::Value> {
    let raw = std::fs::read_to_string(file).with_context(|| format!("reading tool output rule file {}", file.display()))?;
    let mut body: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("{} was not valid JSON", file.display()))?;
    if let (true, Some(obj)) = (apply_to_nested, body.as_object_mut()) {
        obj.insert("apply_to_nested".to_string(), serde_json::Value::Bool(true));
    }
    Ok(body)
}

/// Tool output rule errors: 400 and 409 show the server's `field` and `message`; a 404 names the rule.
fn tool_output_rule_error_message(status: reqwest::StatusCode, body: &str, name: Option<&str>) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let clean = |v: &serde_json::Value, key: &str, max: usize| -> Option<String> {
        let t: String = v.get(key)?.as_str()?.chars().filter(|c| !c.is_control()).take(max).collect();
        let t = t.trim().to_string();
        (!t.is_empty()).then_some(t)
    };
    let word = match status {
        reqwest::StatusCode::BAD_REQUEST => Some("rule rejected"),
        reqwest::StatusCode::CONFLICT => Some("conflict"),
        _ => None,
    };
    if let (Some(word), Some(v)) = (word, &parsed) {
        if let Some(message) = clean(v, "message", 500) {
            return match clean(v, "field", 100) {
                Some(field) => format!("{word}: {field}: {message}"),
                None => format!("{word}: {message}"),
            };
        }
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return match name {
            Some(n) => format!("not found: no tool output rule named `{}`", n.chars().filter(|c| !c.is_control()).collect::<String>()),
            None => "not found".to_string(),
        };
    }
    registry_error_message(status, body)
}

/// Spec §4.6: the `warnings` array of a successful registry put response, if any.
fn registry_put_warnings(body: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("warnings").and_then(|w| w.as_array()).map(|a| {
                a.iter()
                    .filter_map(|w| w.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// Writes a minted/rotated credential exactly once, per A18: to
/// `--credential-out <file>` (mode 0600, so a shared filesystem never
/// leaves it world- or group-readable even for an instant), or to stdout
/// if no file was given. Never both.
fn output_credential(credential: &str, out: &CredentialOutArg) -> anyhow::Result<()> {
    match &out.credential_out {
        Some(path) => {
            use std::io::Write as _;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut f = opts
                .open(path)
                .with_context(|| format!("opening --credential-out {}", path.display()))?;
            // `OpenOptionsExt::mode(0o600)` above only applies when this
            // `open()` call is the one that CREATES the inode. If `path`
            // already exists -- the normal `rotate-credential
            // --credential-out <same-file>` workflow, rotating into a file
            // a previous `put`/`rotate` already created -- the file keeps
            // whatever mode it already had (e.g. 0644), and `mode()` is
            // silently a no-op. Explicitly re-chmod the open handle (an
            // `fchmod` on the fd, not a path-based `chmod` -- no TOCTOU
            // window against a symlink swap) to 0600 before writing a
            // single byte, so the credential is never written into a file
            // readable by anyone but the owner, regardless of the mode the
            // path had before this call touched it.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .with_context(|| {
                        format!("chmod 0600 on --credential-out {}", path.display())
                    })?;
            }
            writeln!(f, "{credential}")?;
        }
        None => println!("{credential}"),
    }
    Ok(())
}

/// Maps a user/role/binding/channel-instance route's (non-2xx) response
/// status to an exit message. Unlike `registry_error_message`, a 403 here
/// can carry a body too: the shared escalation guard (A9/A10, `admin::
/// escalation::not_dominated`) reports the exact missing grant as text
/// (e.g. "actor does not hold invoke tool:y"), distinct from a bare missing-
/// admin-grant 403 (the access middleware's), which carries no body at all.
/// Showing the body when present, and falling back to a generic message
/// when it is empty, surfaces the escalation reason to the operator without
/// inventing text the server never sent.
fn rbac_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if let Some(message) = server_error(status, body) {
        return match status {
            reqwest::StatusCode::BAD_REQUEST => format!("rejected: {message}"),
            reqwest::StatusCode::FORBIDDEN => format!("not authorized: {message}"),
            reqwest::StatusCode::CONFLICT => format!("conflict: {message}"),
            _ => message,
        };
    }
    if status == reqwest::StatusCode::BAD_REQUEST {
        if body.is_empty() {
            "rejected".to_string()
        } else {
            format!("rejected: {body}")
        }
    } else if status == reqwest::StatusCode::FORBIDDEN {
        if body.is_empty() {
            "not authorized: this account lacks the required admin grant".to_string()
        } else {
            format!("not authorized: {body}")
        }
    } else if status == reqwest::StatusCode::CONFLICT {
        if body.is_empty() {
            "conflict".to_string()
        } else {
            format!("conflict: {body}")
        }
    } else if status == reqwest::StatusCode::NOT_FOUND {
        "not found".to_string()
    } else {
        authenticated_error_message(status, body)
    }
}

/// Counts the rows of an NDJSON audit export as it streams past, and remembers the last id (the `--after-id` of the next pull).
#[derive(Default)]
struct ExportTally {
    rows: u64,
    last_id: Option<i64>,
    /// The bytes of the line still being received.
    partial: Vec<u8>,
}

impl ExportTally {
    fn feed(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.partial.extend_from_slice(part);
            if part.last() != Some(&b'\n') {
                continue;
            }
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&self.partial) {
                self.rows += 1;
                self.last_id = v["id"].as_i64().or(self.last_id);
            }
            self.partial.clear();
        }
    }

    /// No row was left half-received.
    fn is_complete(&self) -> bool {
        self.partial.is_empty()
    }

    fn summary(&self) -> String {
        match self.last_id {
            Some(id) => format!("exported {} rows, last id {id}", self.rows),
            None => format!("exported {} rows, last id -", self.rows),
        }
    }
}

fn read_password_stdin() -> anyhow::Result<String> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(trim_trailing_newline(&buf).to_string())
}

/// Two secrets on stdin, one per line: the current and the new password (no trailing newline kept; neither may be empty).
fn read_two_passwords_stdin() -> anyhow::Result<(String, String)> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    split_two_passwords(&buf)
}

fn split_two_passwords(input: &str) -> anyhow::Result<(String, String)> {
    let mut lines = input.lines().map(|l| l.trim_end_matches('\r'));
    match (lines.next(), lines.next()) {
        (Some(current), Some(new)) if !current.is_empty() && !new.is_empty() => Ok((current.to_string(), new.to_string())),
        _ => anyhow::bail!("stdin must carry two lines: the current password, then the new password"),
    }
}

/// `GET /v1/session`: the session object of the credential, or the mapped error.
async fn get_session(client: &reqwest::Client, base: &str, token: &str) -> anyhow::Result<serde_json::Value> {
    let resp = client.get(join_url(base, "/v1/session")).bearer_auth(token).send().await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!(authenticated_error_message(status, &body));
    }
    Ok(resp.json().await?)
}

/// The key routes of a command: the caller's own (`/v1/api-keys`) without `--username`, an operator's (`/admin/users/<u>/api-keys`) with it.
/// `tail` is the path after `api-keys` (a key id).
fn api_key_url(base: &str, username: Option<&str>, tail: &[&str]) -> anyhow::Result<reqwest::Url> {
    match username {
        Some(u) => {
            let mut segs = vec!["users", u, "api-keys"];
            segs.extend_from_slice(tail);
            admin_url(base, &segs)
        }
        None => {
            let mut segs = vec!["api-keys"];
            segs.extend_from_slice(tail);
            v1_url(base, &segs)
        }
    }
}

fn read_id_token_stdin() -> anyhow::Result<String> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(buf.trim().to_string())
}

/// Ceiling on every request this CLI makes. `reqwest` applies no timeout by
/// default; `llm/anthropic.rs` and `auth/oidc.rs` both carry one for the
/// same reason, after an incident where an unbounded request stalled a
/// whole scheduler. An operator's CLI hanging forever against a wedged
/// coordinator is a milder failure but the same bug, and the fix is one
/// line.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Prints the error's own message and exits 1, rather than returning
/// `anyhow::Result` from `main`.
///
/// This is not cosmetic. Rust's `Termination` impl prints a returned error
/// as `Error: {:?}`, which for `anyhow` means a `Error: ` prefix and a
/// `Caused by:` chain. The mapped messages in `login_error_message` and
/// `authenticated_error_message` are deliberately exact and deliberately
/// uninformative -- wrapping them in Rust's debug formatting both uglifies
/// an operator-facing tool and means the process's stderr is no longer the
/// string those functions were so careful to construct.
#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}

/// One server-sent event of a run stream.
#[derive(Debug, PartialEq)]
struct SseFrame {
    id: Option<String>,
    event: String,
    data: serde_json::Value,
}

/// The most bytes of one incomplete frame the follower holds: a larger frame ends the command with an error.
const SSE_FRAME_MAX: usize = 1 << 20;

/// Accumulates the BYTES of an SSE body and yields its complete frames (comments such as `: keepalive` and frames without data are skipped).
/// Bytes, not text: a multi-byte character split across two chunks is only decoded once its frame is complete.
#[derive(Default)]
struct SseBuffer(Vec<u8>);

impl SseBuffer {
    fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<SseFrame>> {
        // A CR is never part of a UTF-8 multi-byte sequence, so CRLF line ends are normalised on the raw bytes.
        self.0.extend(chunk.iter().filter(|b| **b != b'\r'));
        let mut frames = Vec::new();
        while let Some(at) = self.0.windows(2).position(|w| w == b"\n\n") {
            let raw: Vec<u8> = self.0.drain(..at + 2).collect();
            let block = String::from_utf8_lossy(&raw);
            let field = |name: &str| block.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.trim().to_string());
            let Some(data) = field("data:") else { continue };
            let data = serde_json::from_str(&data).unwrap_or(serde_json::Value::String(data));
            frames.push(SseFrame { id: field("id:"), event: field("event:").unwrap_or_default(), data });
        }
        anyhow::ensure!(self.0.len() <= SSE_FRAME_MAX, "a stream frame is larger than {SSE_FRAME_MAX} bytes; giving up");
        Ok(frames)
    }
}

/// The NDJSON line of a frame.
fn frame_line(f: &SseFrame) -> String {
    serde_json::json!({"event": f.event, "id": f.id, "data": f.data}).to_string()
}

/// How a followed stream ends, if this frame ends it: `Some(true)` the run is over (its final `run.updated`, or `run.deleted`),
/// `Some(false)` the credential ended; `None` it goes on.
fn frame_ends(f: &SseFrame) -> Option<bool> {
    match f.event.as_str() {
        "run.updated" if run_is_terminal(&f.data) => Some(true),
        "run.deleted" => Some(true),
        "session_expired" => Some(false),
        _ => None,
    }
}

/// `run events` / `tool-call events`: writes every frame of the stream at `url` to `out` as one line of JSON until the run ends. An error
/// when the stream ends first, or the credential does.
async fn follow_events(client: &reqwest::Client, url: reqwest::Url, token: &str, out: &mut impl std::io::Write) -> anyhow::Result<()> {
    // The client's request timeout is for short calls; a run may take hours.
    let mut resp = client.get(url).bearer_auth(token).timeout(std::time::Duration::from_secs(7 * 86_400)).send().await?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(RunHttpError { status, message: rbac_error_message(status, &text) }.into());
    }
    let mut buffer = SseBuffer::default();
    while let Some(chunk) = resp.chunk().await? {
        for frame in buffer.push(&chunk)? {
            writeln!(out, "{}", frame_line(&frame))?;
            out.flush()?;
            match frame_ends(&frame) {
                Some(true) => return Ok(()),
                Some(false) => anyhow::bail!("the credential ended; the stream was closed by the server"),
                None => {}
            }
        }
    }
    anyhow::bail!("the stream ended before the run did (follow it again with the same command)")
}

/// The `run` commands (`/v1/agent-runs`): each prints the JSON view of the run.
async fn run_command(client: &reqwest::Client, base: &str, limit: Option<u32>, action: RunAction) -> anyhow::Result<()> {
    match action {
        RunAction::Start {
            profile,
            task,
            task_file,
            deadline_secs,
            approvals,
            idempotency_key,
            wait,
            token: TokenArg { token },
        } => {
            let task = run_task_text(task, task_file)?;
            let body = run_start_body(&profile, &task, deadline_secs, approvals);
            let (_, mut view) = run_request(
                client,
                reqwest::Method::POST,
                v1_url(base, &["agent-runs"])?,
                &token,
                Some(&body),
                idempotency_key.as_deref(),
            )
            .await?;
            if let (Some(wait), Some(id)) = (wait.filter(|w| *w > 0), view["id"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok())) {
                // The run exists now: show its id (stderr, so stdout stays the one final view) BEFORE waiting, so a failed wait does not
                // lose it.
                eprintln!("{}", render_manifest_json(&view));
                view = run_get_retrying(client, run_get_url(base, &id, wait)?, &token, None)
                    .await
                    .with_context(|| format!("waiting for run {id} (it was started; use `run get {id}`)"))?;
            }
            println!("{}", render_manifest_json(&view));
        }
        RunAction::List {
            status,
            profile,
            token: TokenArg { token },
        } => {
            let mut url = v1_url(base, &["agent-runs"])?;
            {
                let mut q = url.query_pairs_mut();
                for (k, v) in [("status", &status), ("profile", &profile)] {
                    if let Some(v) = v {
                        q.append_pair(k, v);
                    }
                }
            }
            let all = list_all(client, url, &token, limit, rbac_error_message).await?;
            println!("{}", render_manifest_json(&all));
        }
        RunAction::Get { id, wait, token: TokenArg { token } } => {
            let url = run_get_url(base, &id, wait.unwrap_or(0))?;
            let (_, view) = run_request(client, reqwest::Method::GET, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&view));
        }
        RunAction::Wait { id, timeout, token: TokenArg { token } } => {
            let started = std::time::Instant::now();
            let deadline = timeout.map(|t| started + std::time::Duration::from_secs(t));
            let view = loop {
                let remaining = timeout.map(|t| t.saturating_sub(started.elapsed().as_secs()));
                let Some(step) = run_wait_step(remaining) else {
                    // Out of time: the run as it is now.
                    let url = run_get_url(base, &id, 0)?;
                    break run_get_retrying(client, url, &token, deadline).await?;
                };
                let url = run_get_url(base, &id, step)?;
                let view = run_get_retrying(client, url, &token, deadline).await?;
                if run_is_terminal(&view) {
                    break view;
                }
            };
            println!("{}", render_manifest_json(&view));
            if view["status"].as_str() != Some("completed") {
                std::process::exit(1);
            }
        }
        RunAction::Events { id, token: TokenArg { token } } => {
            follow_events(client, v1_url(base, &["agent-runs", &id.to_string(), "events"])?, &token, &mut std::io::stdout()).await?;
        }
        RunAction::Approval { id, token: TokenArg { token } } => {
            let url = v1_url(base, &["agent-runs", &id.to_string(), "approval"])?;
            let (_, view) = run_request(client, reqwest::Method::GET, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&view));
        }
        RunAction::Cancel { id, token: TokenArg { token } } => {
            let url = v1_url(base, &["agent-runs", &id.to_string(), "cancel"])?;
            let (_, view) = run_request(client, reqwest::Method::POST, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&view));
        }
        RunAction::Delete { id, token: TokenArg { token } } => {
            let url = v1_url(base, &["agent-runs", &id.to_string()])?;
            run_request(client, reqwest::Method::DELETE, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&serde_json::json!({"id": id, "exists": false})));
        }
    }
    Ok(())
}

/// The `tool-call` commands (`/v1/tool-calls`): each prints the JSON view of the call.
async fn tool_call_command(client: &reqwest::Client, base: &str, limit: Option<u32>, action: ToolCallAction) -> anyhow::Result<()> {
    match action {
        ToolCallAction::Start { tool, arguments, deadline_secs, approvals, bound_task_capability, bound_task, idempotency_key, wait, token: TokenArg { token } } => {
            let bound = bound_task_capability.as_deref().zip(bound_task.as_deref());
            let body = tool_call_start_body(&tool, &arguments, deadline_secs, approvals, bound)?;
            let (_, mut view) =
                run_request(client, reqwest::Method::POST, v1_url(base, &["tool-calls"])?, &token, Some(&body), idempotency_key.as_deref()).await?;
            if let (Some(wait), Some(id)) = (wait.filter(|w| *w > 0), view["id"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok())) {
                // The call exists now: show its id (stderr, so stdout stays the one final view) BEFORE waiting.
                eprintln!("{}", render_manifest_json(&view));
                view = run_get_retrying(client, tool_call_get_url(base, &id, wait)?, &token, None)
                    .await
                    .with_context(|| format!("waiting for tool call {id} (it was started; use `tool-call get {id}`)"))?;
            }
            println!("{}", render_manifest_json(&view));
        }
        ToolCallAction::List { status, token: TokenArg { token } } => {
            let mut url = v1_url(base, &["tool-calls"])?;
            if let Some(v) = &status {
                url.query_pairs_mut().append_pair("status", v);
            }
            let all = list_all(client, url, &token, limit, rbac_error_message).await?;
            println!("{}", render_manifest_json(&all));
        }
        ToolCallAction::Get { id, wait, token: TokenArg { token } } => {
            let url = tool_call_get_url(base, &id, wait.unwrap_or(0))?;
            let (_, view) = run_request(client, reqwest::Method::GET, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&view));
        }
        ToolCallAction::Events { id, token: TokenArg { token } } => {
            follow_events(client, v1_url(base, &["tool-calls", &id.to_string(), "events"])?, &token, &mut std::io::stdout()).await?;
        }
        ToolCallAction::Approval { id, token: TokenArg { token } } => {
            let url = v1_url(base, &["tool-calls", &id.to_string(), "approval"])?;
            let (_, view) = run_request(client, reqwest::Method::GET, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&view));
        }
        ToolCallAction::Cancel { id, token: TokenArg { token } } => {
            let url = v1_url(base, &["tool-calls", &id.to_string(), "cancel"])?;
            let (_, view) = run_request(client, reqwest::Method::POST, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&view));
        }
        ToolCallAction::Delete { id, token: TokenArg { token } } => {
            let url = v1_url(base, &["tool-calls", &id.to_string()])?;
            run_request(client, reqwest::Method::DELETE, url, &token, None, None).await?;
            println!("{}", render_manifest_json(&serde_json::json!({"id": id, "exists": false})));
        }
    }
    Ok(())
}

/// `--url` is required for every command except `openapi --offline` (which gets an empty one it never uses).
fn require_url(url: Option<String>, offline: bool) -> Result<String, clap::Error> {
    match url {
        Some(u) if !u.is_empty() => Ok(u),
        _ if offline => Ok(String::new()),
        _ => Err(<Cli as clap::CommandFactory>::command().error(
            clap::error::ErrorKind::MissingRequiredArgument,
            "the following required argument was not provided: --url <URL> (or KUBECLAW_ADMIN_URL)",
        )),
    }
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // A usage error (exit 2, clap's message) before any client or CA setup.
    let offline = matches!(&cli.command, Command::Openapi(OpenapiArgs { offline: true, .. }));
    let base_url = require_url(cli.url.clone(), offline).unwrap_or_else(|e| e.exit());
    let mut builder = reqwest::Client::builder().tls_built_in_native_certs(false).timeout(REQUEST_TIMEOUT);
    if let Some(path) = &cli.ca_file {
        let pem = std::fs::read(path)
            .with_context(|| format!("reading KUBECLAW_ADMIN_CA_FILE {}", path.display()))?;
        let cert = reqwest::Certificate::from_pem(&pem)
            .with_context(|| format!("{} is not a PEM certificate", path.display()))?;
        builder = builder.add_root_certificate(cert);
    }
    let client = builder.build().context("building the HTTP client")?;

    match cli.command {
        Command::Openapi(args) => print_openapi(&client, &base_url, args).await?,
        Command::Login { username, password } => {
            let password = if password.password_stdin {
                read_password_stdin()?
            } else {
                password
                    .password
                    .expect("clap's required ArgGroup guarantees exactly one password source")
            };
            let body = local_credentials(&username, &password);
            login(&client, &base_url, &body).await?;
        }
        Command::LoginOidc => {
            let id_token = read_id_token_stdin()?;
            let body = oidc_credentials(&id_token);
            login(&client, &base_url, &body).await?;
        }
        Command::Logout(TokenArg { token }) => {
            let resp = client
                .delete(join_url(&base_url, "/v1/session"))
                .bearer_auth(&token)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!(authenticated_error_message(status, &body));
            }
            println!("logged out");
        }
        Command::Whoami(TokenArg { token }) => {
            let session = get_session(&client, &base_url, &token).await?;
            // The short form `{"id","username"}` of the session's `user`; `session show` prints the whole object.
            let who = serde_json::json!({"id": session["user"]["id"], "username": session["user"]["username"]});
            println!("{}", render_manifest_json(&who));
        }
        Command::Session(SessionArgs { action: SessionAction::Show { token: TokenArg { token } } }) => {
            let session = get_session(&client, &base_url, &token).await?;
            println!("{}", render_manifest_json(&session));
        }
        Command::Password(PasswordArgs { action: PasswordAction::Change { token: TokenArg { token } } }) => {
            let (current, new) = read_two_passwords_stdin()?;
            let resp = client
                .post(join_url(&base_url, "/v1/password"))
                .bearer_auth(&token)
                .json(&serde_json::json!({"current_password": current, "new_password": new}))
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!(rbac_error_message(status, &body));
            }
            println!("password changed; every session of yours has ended, log in again");
        }
        Command::Users(UsersArgs {
            action,
            token,
            api_key,
        }) => match action {
            None => {
                let token = api_key
                    .or(token)
                    .ok_or_else(|| anyhow::anyhow!("one of --token or --api-key is required"))?;
                let url = reqwest::Url::parse(&join_url(&base_url, "/admin/users"))
                    .with_context(|| format!("parsing --url {:?}", base_url))?;
                let all =
                    list_all(&client, url, &token, cli.limit, authenticated_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            Some(UsersAction::List {
                status,
                since,
                until,
                token: TokenArg { token },
            }) => {
                let mut url = reqwest::Url::parse(&join_url(&base_url, "/admin/users"))
                    .with_context(|| format!("parsing --url {:?}", base_url))?;
                {
                    let mut q = url.query_pairs_mut();
                    if let Some(s) = &status {
                        q.append_pair("status", s);
                    }
                    if let Some(c) = &since {
                        q.append_pair("since", c);
                    }
                    if let Some(c) = &until {
                        q.append_pair("until", c);
                    }
                }
                let all =
                    list_all(&client, url, &token, cli.limit, authenticated_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            Some(UsersAction::Approve {
                username,
                token: TokenArg { token },
            }) => {
                let resp = client
                    .post(admin_url(&base_url, &["users", &username, "approve"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                let user: serde_json::Value =
                    serde_json::from_str(&body).context("parsing approve response")?;
                println!("{}", render_manifest_json(&user));
            }
        },
        Command::Registration(RegistrationArgs { action }) => match action {
            RegistrationAction::Get {
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["registration"])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            RegistrationAction::Set {
                mode,
                allowed_group,
                allowed_email_domain,
                pending_max,
                token: TokenArg { token },
            } => {
                let resp = client
                    .put(admin_url(&base_url, &["registration"])?)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({
                        "mode": mode,
                        "allowed_groups": allowed_group,
                        "allowed_email_domains": allowed_email_domain,
                        "pending_max": pending_max,
                    }))
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                let policy: serde_json::Value =
                    serde_json::from_str(&body).context("parsing registration response")?;
                println!("{}", render_manifest_json(&policy));
            }
        },
        Command::LinkIdentity(LinkIdentityArgs {
            provider,
            subject,
            username,
            fingerprint,
            token: TokenArg { token },
        }) => {
            let mut body = serde_json::json!({
                "provider": provider,
                "subject": subject,
                "username": username,
            });
            if let Some(fp) = fingerprint {
                body["fingerprint"] = fp.into();
            }
            let resp = client
                .post(join_url(&base_url, "/admin/identities"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!(link_identity_error_message(status, &body));
            }
        }
        Command::UnlinkIdentity(UnlinkIdentityArgs {
            provider,
            subject,
            token: TokenArg { token },
        }) => {
            let resp = client
                .delete(admin_url(&base_url, &["identities", &provider, &subject])?)
                .bearer_auth(&token)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!(unlink_identity_error_message(status, &body));
            }
        }
        Command::Sandbox(SandboxArgs { action }) => match action {
            SandboxAction::Put(SandboxPutArgs { file, token: TokenArg { token } }) => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("reading sandbox file {}", file.display()))?;
                let body: serde_json::Value = serde_json::from_str(&raw)
                    .with_context(|| format!("{} was not valid JSON", file.display()))?;
                let name = body["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("sandbox file has no string \"name\" field"))?
                    .to_string();
                let resp = client
                    .put(admin_url(&base_url, &["sandboxes", &name])?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(sandbox_error_message(status, &response_body, Some(&name)));
                }
                for w in registry_put_warnings(&response_body) {
                    eprintln!("warning: {w}");
                }
            }
            SandboxAction::Get(SandboxNameArgs { name, token: TokenArg { token } }) => {
                let resp = client
                    .get(admin_url(&base_url, &["sandboxes", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(sandbox_error_message(status, &response_body, Some(&name)));
                }
                let parsed: serde_json::Value =
                    serde_json::from_str(&response_body).context("parsing sandbox GET response")?;
                println!("{}", render_manifest_json(&parsed));
            }
            SandboxAction::List(SandboxListArgs { token: TokenArg { token } }) => {
                let parsed = list_all(
                    &client,
                    admin_url(&base_url, &["sandboxes"])?,
                    &token,
                    cli.limit,
                    registry_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&parsed));
            }
            SandboxAction::Delete(SandboxNameArgs { name, token: TokenArg { token } }) => {
                let resp = client
                    .delete(admin_url(&base_url, &["sandboxes", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(sandbox_error_message(status, &response_body, Some(&name)));
                }
            }
        },
        Command::Volume(VolumeArgs { action }) => match action {
            VolumeAction::Orphans(VolumeOrphansArgs { action }) => match action {
                VolumeOrphansAction::List(VolumeListArgs { token: TokenArg { token } }) => {
                    let resp = client.get(admin_url(&base_url, &["volume-orphans"])?).bearer_auth(&token).send().await?;
                    let status = resp.status();
                    let response_body = resp.text().await.unwrap_or_default();
                    if !status.is_success() {
                        anyhow::bail!(volume_error_message(status, &response_body, None));
                    }
                    let parsed: serde_json::Value = serde_json::from_str(&response_body).context("parsing the orphan list response")?;
                    println!("{}", render_manifest_json(&parsed));
                }
                VolumeOrphansAction::Release(VolumeOrphansReleaseArgs { expected_orphans, expected_names_sha256, token: TokenArg { token } }) => {
                    let mut release_body = serde_json::json!({ "expected_orphans": expected_orphans });
                    if let Some(h) = expected_names_sha256 {
                        release_body["expected_names_sha256"] = serde_json::Value::String(h);
                    }
                    let resp = client
                        .post(admin_url(&base_url, &["volume-orphans", "release"])?)
                        .bearer_auth(&token)
                        .json(&release_body)
                        .send()
                        .await?;
                    let status = resp.status();
                    let response_body = resp.text().await.unwrap_or_default();
                    if !status.is_success() {
                        anyhow::bail!(volume_error_message(status, &response_body, None));
                    }
                    println!("{}", response_body.trim());
                }
            },
            VolumeAction::Put(VolumePutArgs { file, token: TokenArg { token } }) => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("reading volume class file {}", file.display()))?;
                let body: serde_json::Value = serde_json::from_str(&raw)
                    .with_context(|| format!("{} was not valid JSON", file.display()))?;
                let name = body["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("volume class file has no string \"name\" field"))?
                    .to_string();
                let resp = client
                    .put(admin_url(&base_url, &["volumes", &name])?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(volume_error_message(status, &response_body, Some(&name)));
                }
            }
            VolumeAction::Get(VolumeNameArgs { name, token: TokenArg { token } }) => {
                let resp = client
                    .get(admin_url(&base_url, &["volumes", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(volume_error_message(status, &response_body, Some(&name)));
                }
                let parsed: serde_json::Value =
                    serde_json::from_str(&response_body).context("parsing volume GET response")?;
                println!("{}", render_manifest_json(&parsed));
            }
            VolumeAction::List(VolumeListArgs { token: TokenArg { token } }) => {
                let parsed = list_all(&client, admin_url(&base_url, &["volumes"])?, &token, cli.limit, registry_error_message).await?;
                println!("{}", render_manifest_json(&parsed));
            }
            VolumeAction::Delete(VolumeNameArgs { name, token: TokenArg { token } }) => {
                let resp = client
                    .delete(admin_url(&base_url, &["volumes", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(volume_error_message(status, &response_body, Some(&name)));
                }
            }
            VolumeAction::Instances(VolumeInstancesArgs { name, erase, erase_all, token: TokenArg { token } }) => {
                if let Some(id) = erase {
                    let resp = client
                        .delete(admin_url(&base_url, &["volumes", &name, "instances", &id])?)
                        .bearer_auth(&token)
                        .send()
                        .await?;
                    let status = resp.status();
                    if !status.is_success() {
                        let response_body = resp.text().await.unwrap_or_default();
                        anyhow::bail!(volume_error_message(status, &response_body, Some(&name)));
                    }
                } else if erase_all {
                    let resp = client
                        .delete(admin_url(&base_url, &["volumes", &name, "instances"])?)
                        .bearer_auth(&token)
                        .send()
                        .await?;
                    let status = resp.status();
                    if !status.is_success() {
                        let response_body = resp.text().await.unwrap_or_default();
                        anyhow::bail!(volume_error_message(status, &response_body, Some(&name)));
                    }
                } else {
                    let parsed = list_all(
                        &client,
                        admin_url(&base_url, &["volumes", &name, "instances"])?,
                        &token,
                        cli.limit,
                        registry_error_message,
                    )
                    .await?;
                    println!("{}", render_manifest_json(&parsed));
                }
            }
        },
        Command::ToolOutputRule(ToolOutputRuleArgs { action }) => match action {
            ToolOutputRuleAction::Put(ToolOutputRulePutArgs { file, apply_to_nested, token: TokenArg { token } }) => {
                let body = read_tool_output_rule_file(&file, apply_to_nested)?;
                let name = body["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("tool output rule file has no string \"name\" field"))?
                    .to_string();
                let resp = client
                    .put(admin_url(&base_url, &["tool-output-rules", &name])?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(tool_output_rule_error_message(status, &response_body, Some(&name)));
                }
                for w in registry_put_warnings(&response_body) {
                    eprintln!("warning: {w}");
                }
            }
            ToolOutputRuleAction::Get(ToolOutputRuleNameArgs { name, token: TokenArg { token } }) => {
                let resp = client
                    .get(admin_url(&base_url, &["tool-output-rules", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(tool_output_rule_error_message(status, &response_body, Some(&name)));
                }
                let parsed: serde_json::Value =
                    serde_json::from_str(&response_body).context("parsing tool output rule GET response")?;
                println!("{}", render_manifest_json(&parsed));
            }
            ToolOutputRuleAction::Ls(ToolOutputRuleListArgs { token: TokenArg { token } }) => {
                let parsed = list_all(
                    &client,
                    admin_url(&base_url, &["tool-output-rules"])?,
                    &token,
                    cli.limit,
                    registry_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&parsed));
            }
            ToolOutputRuleAction::Delete(ToolOutputRuleNameArgs { name, token: TokenArg { token } }) => {
                let resp = client
                    .delete(admin_url(&base_url, &["tool-output-rules", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(tool_output_rule_error_message(status, &response_body, Some(&name)));
                }
            }
        },
        Command::Registry(RegistryArgs { action }) => match action {
            RegistryAction::Put(RegistryPutArgs {
                kind,
                file,
                token: TokenArg { token },
            }) => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("reading manifest file {}", file.display()))?;
                let body: serde_json::Value = serde_json::from_str(&raw)
                    .with_context(|| format!("{} was not valid JSON", file.display()))?;
                let id_field = kind.id_field();
                let id = body[id_field]
                    .as_str()
                    .ok_or_else(|| {
                        anyhow::anyhow!("manifest file has no string {id_field:?} field")
                    })?
                    .to_string();
                let resp = client
                    .put(registry_url(&base_url, kind.url_segment(), Some(&id))?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(registry_error_message(status, &response_body));
                }
                let response_body = resp.text().await.unwrap_or_default();
                for w in registry_put_warnings(&response_body) {
                    println!("warning: {w}");
                }
            }
            RegistryAction::Get(RegistryIdArgs {
                kind,
                name,
                token: TokenArg { token },
            }) => {
                let resp = client
                    .get(registry_url(&base_url, kind.url_segment(), Some(&name))?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(registry_error_message(status, &response_body));
                }
                let parsed: serde_json::Value = serde_json::from_str(&response_body)
                    .context("parsing registry GET response")?;
                println!("{}", render_manifest_json(&parsed));
            }
            RegistryAction::List(RegistryListArgs {
                kind,
                token: TokenArg { token },
            }) => {
                let parsed = list_all(
                    &client,
                    registry_url(&base_url, kind.url_segment(), None)?,
                    &token,
                    cli.limit,
                    registry_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&parsed));
            }
            RegistryAction::Delete(RegistryIdArgs {
                kind,
                name,
                token: TokenArg { token },
            }) => {
                let resp = client
                    .delete(registry_url(&base_url, kind.url_segment(), Some(&name))?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(registry_error_message(status, &response_body));
                }
            }
            RegistryAction::Tools(RegistryToolsArgs {
                name,
                token: TokenArg { token },
            }) => {
                let resp = client
                    .get(admin_url(&base_url, &["registry", "capabilities", &name, "tools"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(registry_error_message(status, &response_body));
                }
                let parsed: serde_json::Value =
                    serde_json::from_str(&response_body).context("parsing the tools response")?;
                print!("{}", render_tools_table(&parsed));
            }
        },
        Command::User(UserArgs { action }) => match action {
            UserAction::Create {
                username,
                password_stdin,
                token: TokenArg { token },
            } => {
                let password = if password_stdin {
                    Some(read_password_stdin()?)
                } else {
                    None
                };
                let resp = client
                    .post(admin_url(&base_url, &["users"])?)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({ "username": username, "password": password }))
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            UserAction::SetPassword {
                username,
                token: TokenArg { token },
            } => {
                let password = read_password_stdin()?;
                let resp = client
                    .post(admin_url(&base_url, &["users", &username, "password"])?)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({ "password": password }))
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            UserAction::Get {
                username,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["users", &username])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            UserAction::Permissions { username, channel_instance, token: TokenArg { token } } => user_permissions(&client, &base_url, &username, channel_instance, &token).await?,
            UserAction::Watchers { username, all, token: TokenArg { token } } => user_watchers(&client, &base_url, &username, all, &token).await?,
            UserAction::Disable {
                username,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["users", &username, "disable"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            UserAction::Enable {
                username,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["users", &username, "enable"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            UserAction::SetIntegration { username, state, token: TokenArg { token } } => {
                set_integration(&client, &base_url, &username, matches!(state, OnOff::On), &token).await?
            }
            UserAction::Erase {
                username,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["users", &username, "erase"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let st = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !st.is_success() {
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                match serde_json::from_str::<serde_json::Value>(&body) {
                    Ok(v) => println!("{}", render_manifest_json(&v)),
                    Err(_) => println!("erased {username}"),
                }
            }
        },
        Command::Role(RoleArgs { action }) => match action {
            RoleAction::Put {
                name,
                file,
                token: TokenArg { token },
            } => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("reading role file {}", file.display()))?;
                let body: serde_json::Value = serde_json::from_str(&raw)
                    .with_context(|| format!("{} was not valid JSON", file.display()))?;
                let resp = client
                    .put(admin_url(&base_url, &["roles", &name])?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &response_body));
                }
            }
            RoleAction::Get {
                name,
                token: TokenArg { token },
            } => {
                let resp = client
                    .get(admin_url(&base_url, &["roles", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
            RoleAction::List(TokenArg { token }) => {
                let all = list_all(
                    &client,
                    admin_url(&base_url, &["roles"])?,
                    &token,
                    cli.limit,
                    rbac_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&all));
            }
            RoleAction::Delete {
                name,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["roles", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
        },
        Command::Binding(BindingArgs { action }) => match action {
            BindingAction::Create {
                role,
                subject_kind,
                subject,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["bindings"])?)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({
                        "role": role, "subject_kind": subject_kind, "subject": subject
                    }))
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                // U5: an unverified-channel bind still succeeds, but may
                // narrow silently -- print any warnings so the operator
                // sees it at the moment they act.
                let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::json!({}));
                let ceiling = body.get("ceiling").and_then(|c| c.as_str());
                if let Some(warnings) = body.get("warnings").and_then(|w| w.as_array()) {
                    for w in warnings {
                        if let Some(w) = w.as_str() {
                            println!("{}", cap_warning_line(ceiling, w));
                        }
                    }
                }
            }
            BindingAction::Get {
                role,
                subject_kind,
                subject,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["bindings", &role, &subject_kind, &subject])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            BindingAction::Delete {
                role,
                subject_kind,
                subject,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(
                        &base_url,
                        &["bindings", &role, &subject_kind, &subject],
                    )?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            BindingAction::List {
                role,
                subject,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["bindings"])?;
                {
                    let mut q = url.query_pairs_mut();
                    if let Some(r) = &role {
                        q.append_pair("role", r);
                    }
                    if let Some(s) = &subject {
                        q.append_pair("subject", s);
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
        },
        Command::ChannelInstance(ChannelInstanceArgs { action }) => match action {
            ChannelInstanceAction::Put {
                file,
                token: TokenArg { token },
                credential_out,
            } => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("reading channel-instance file {}", file.display()))?;
                let body: serde_json::Value = serde_json::from_str(&raw)
                    .with_context(|| format!("{} was not valid JSON", file.display()))?;
                let id = body["id"]
                    .as_str()
                    .ok_or_else(|| {
                        anyhow::anyhow!("channel-instance file has no string \"id\" field")
                    })?
                    .to_string();
                let resp = client
                    .put(admin_url(&base_url, &["channel-instances", &id])?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &response_body));
                }
                // Advisory warnings (e.g. no role bound: the instance's users get no tools) go to stderr, on create and update.
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&response_body) {
                    for w in parsed["warnings"].as_array().into_iter().flatten() {
                        if let Some(w) = w.as_str() {
                            eprintln!("warning: {w}");
                        }
                    }
                }
                // Only a CREATE (201) mints a credential; an UPDATE (200) never carries one.
                if status == reqwest::StatusCode::CREATED {
                    let parsed: serde_json::Value = serde_json::from_str(&response_body)
                        .context("parsing channel-instance create response")?;
                    let credential = parsed["credential"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("create response carried no credential"))?;
                    output_credential(credential, &credential_out)?;
                }
            }
            ChannelInstanceAction::Get {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .get(admin_url(&base_url, &["channel-instances", &id])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
            ChannelInstanceAction::List(TokenArg { token }) => {
                let all = list_all(
                    &client,
                    admin_url(&base_url, &["channel-instances"])?,
                    &token,
                    cli.limit,
                    rbac_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&all));
            }
            ChannelInstanceAction::Delete {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["channel-instances", &id])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            ChannelInstanceAction::RotateCredential {
                id,
                token: TokenArg { token },
                credential_out,
            } => {
                let resp = client
                    .post(admin_url(
                        &base_url,
                        &["channel-instances", &id, "credential"],
                    )?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &response_body));
                }
                let parsed: serde_json::Value = serde_json::from_str(&response_body)
                    .context("parsing rotate-credential response")?;
                let credential = parsed["credential"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("rotate response carried no credential"))?;
                output_credential(credential, &credential_out)?;
            }
        },
        Command::ChannelToken(ChannelTokenArgs { action }) => match action {
            ChannelTokenAction::Mint {
                channel_type,
                entries,
                workload,
                principal,
                ttl_secs,
                token: TokenArg { token },
                credential_out,
            } => {
                let request =
                    channel_token_request(&channel_type, &workload, &principal, &entries, ttl_secs);
                let resp = client
                    .post(admin_url(&base_url, &["channel-tokens"])?)
                    .bearer_auth(&token)
                    .json(&request)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &response_body));
                }
                let parsed: serde_json::Value = serde_json::from_str(&response_body)
                    .context("parsing channel-token mint response")?;
                let minted = parsed["token"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("mint response carried no token"))?;
                output_credential(minted, &credential_out)?;
            }
        },
        Command::Capability(CapabilityArgs {
            action: CapabilityAction::ServiceToken(ServiceTokenArgs { action }),
        }) => {
            let (capability, ttl_secs, token, credential_out, rotate) = match action {
                ServiceTokenAction::Mint {
                    capability,
                    ttl_secs,
                    token: TokenArg { token },
                    credential_out,
                } => (capability, ttl_secs, token, credential_out, false),
                ServiceTokenAction::Rotate {
                    capability,
                    ttl_secs,
                    token: TokenArg { token },
                    credential_out,
                } => (capability, ttl_secs, token, credential_out, true),
            };
            let mut segments = vec![
                "registry",
                "capabilities",
                capability.as_str(),
                "service-token",
            ];
            if rotate {
                segments.push("rotate");
            }
            let resp = client
                .post(admin_url(&base_url, &segments)?)
                .bearer_auth(&token)
                .json(&service_token_request(ttl_secs))
                .send()
                .await?;
            let status = resp.status();
            let response_body = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                anyhow::bail!(rbac_error_message(status, &response_body));
            }
            let parsed: serde_json::Value =
                serde_json::from_str(&response_body).context("parsing service-token response")?;
            match service_token_output(&capability, &parsed)? {
                ServiceTokenOutput::Token(minted) => output_credential(&minted, &credential_out)?,
                ServiceTokenOutput::Notice(notice) => println!("{notice}"),
            }
        }
        Command::AgentProfile(AgentProfileArgs { action }) => match action {
            AgentProfileAction::Put {
                name,
                file,
                token: TokenArg { token },
            } => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("reading profile file {}", file.display()))?;
                let body: serde_json::Value = serde_json::from_str(&raw)
                    .with_context(|| format!("{} was not valid JSON", file.display()))?;
                let resp = client
                    .put(admin_url(&base_url, &["agent-profiles", &name])?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &response_body));
                }
                let stored: serde_json::Value =
                    serde_json::from_str(&response_body).context("parsing agent-profile response")?;
                for w in stored["warnings"].as_array().into_iter().flatten().filter_map(|w| w.as_str()) {
                    eprintln!("warning: {w}");
                }
                println!("{}", render_manifest_json(&stored));
            }
            AgentProfileAction::Get {
                name,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["agent-profiles", &name])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            AgentProfileAction::List(TokenArg { token }) => {
                let all = list_all(
                    &client,
                    admin_url(&base_url, &["agent-profiles"])?,
                    &token,
                    cli.limit,
                    rbac_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&all));
            }
            AgentProfileAction::Delete {
                name,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["agent-profiles", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
        },
        Command::AgentRun(AgentRunArgs { action }) => match action {
            AgentRunAction::List {
                user,
                conversation,
                status,
                profile,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["agent-runs"])?;
                {
                    let mut q = url.query_pairs_mut();
                    for (k, v) in [
                        ("user", &user),
                        ("conversation", &conversation),
                        ("status", &status),
                        ("profile", &profile),
                    ] {
                        if let Some(v) = v {
                            q.append_pair(k, v);
                        }
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            AgentRunAction::Get {
                id,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["agent-runs", &id.to_string()])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            AgentRunAction::Cancel {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["agent-runs", &id.to_string(), "cancel"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
        },
        Command::Run(RunArgs { action }) => run_command(&client, &base_url, cli.limit, action).await?,
        Command::ToolCall(ToolCallArgs { action }) => tool_call_command(&client, &base_url, cli.limit, action).await?,
        Command::Tools(ToolsArgs { action }) => tools_command(&client, &base_url, cli.limit, action).await?,
        Command::AgentProfiles(AgentProfilesArgs { action }) => agent_profiles_command(&client, &base_url, cli.limit, action).await?,
        Command::Authz(AuthzArgs { action }) => authz_command(&client, &base_url, action).await?,
        Command::Quota(QuotaArgs { action }) => match action {
            QuotaAction::Set {
                subject,
                kind,
                capacity,
                refill_per_second,
                token: TokenArg { token },
            } => {
                let resp = client
                    .put(admin_url(&base_url, &["quota"])?)
                    .bearer_auth(&token)
                    .json(&quota_subject_request(
                        &subject,
                        Some(&kind),
                        Some(capacity),
                        Some(refill_per_second),
                    ))
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            QuotaAction::List(TokenArg { token }) => {
                let all = list_all(
                    &client,
                    admin_url(&base_url, &["quota"])?,
                    &token,
                    cli.limit,
                    rbac_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&all));
            }
            QuotaAction::Get {
                subject,
                kind,
                token: TokenArg { token },
            } => {
                let [sk, s, k] = quota_item_segments(&subject, &kind);
                get_item(
                    &client,
                    admin_url(&base_url, &["quota", &sk, &s, &k])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            QuotaAction::Delete {
                subject,
                kind,
                token: TokenArg { token },
            } => {
                let [sk, s, k] = quota_item_segments(&subject, &kind);
                let resp = client
                    .delete(admin_url(&base_url, &["quota", &sk, &s, &k])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
        },
        Command::Usage(UsageArgs { action }) => match action {
            UsageAction::Report {
                from_date,
                to_date,
                group_by,
                user,
                group,
                channel_instance,
                model,
                source,
                json,
                token: TokenArg { token },
            } => {
                let group_by = Some(group_by.wire().to_string());
                let url = with_query(
                    admin_url(&base_url, &["usage"])?,
                    &[
                        ("from_date", &from_date),
                        ("to_date", &to_date),
                        ("group_by", &group_by),
                        ("user", &user),
                        ("group", &group),
                        ("channel_instance", &channel_instance),
                        ("model", &model),
                        ("source", &source),
                    ],
                );
                let body = get_json(&client, url, &token).await?;
                if json {
                    println!("{}", render_manifest_json(&body));
                } else {
                    println!("{}", render_usage_report(&body));
                }
            }
            UsageAction::Calls {
                since,
                until,
                user,
                channel_instance,
                model,
                source,
                json,
                token: TokenArg { token },
            } => {
                let url = with_query(
                    admin_url(&base_url, &["usage", "calls"])?,
                    &[
                        ("since", &since),
                        ("until", &until),
                        ("user", &user),
                        ("channel_instance", &channel_instance),
                        ("model", &model),
                        ("source", &source),
                    ],
                );
                // The ledger is large: without `--limit` show the newest 100 rather than every page.
                let all = list_all(
                    &client,
                    url,
                    &token,
                    Some(cli.limit.unwrap_or(100)),
                    rbac_error_message,
                )
                .await?;
                if json {
                    println!("{}", render_manifest_json(&all));
                } else {
                    println!("{}", render_usage_calls(&all));
                }
            }
            UsageAction::Budget(UsageBudgetArgs { action }) => match action {
                UsageBudgetAction::Set {
                    subject,
                    metric,
                    period,
                    max,
                    token: TokenArg { token },
                } => {
                    let resp = client
                        .put(admin_url(&base_url, &["usage", "budgets"])?)
                        .bearer_auth(&token)
                        .json(&usage_budget_body(&subject, metric, period, &max)?)
                        .send()
                        .await?;
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    if !status.is_success() {
                        anyhow::bail!(rbac_error_message(status, &body));
                    }
                    let b: serde_json::Value = serde_json::from_str(&body)?;
                    println!(
                        "{}\n{}",
                        if status == reqwest::StatusCode::CREATED {
                            "created"
                        } else {
                            "updated"
                        },
                        render_usage_budgets(&[b])
                    );
                }
                UsageBudgetAction::List {
                    json,
                    token: TokenArg { token },
                } => {
                    let all = list_all(
                        &client,
                        admin_url(&base_url, &["usage", "budgets"])?,
                        &token,
                        cli.limit,
                        rbac_error_message,
                    )
                    .await?;
                    if json {
                        println!("{}", render_manifest_json(&all));
                    } else {
                        println!(
                            "{}",
                            render_usage_budgets(
                                all.as_array().map(Vec::as_slice).unwrap_or_default()
                            )
                        );
                    }
                }
                UsageBudgetAction::Show {
                    subject,
                    metric,
                    period,
                    json,
                    token: TokenArg { token },
                } => {
                    let (kind, name) = usage_subject(&subject);
                    let url = admin_url(
                        &base_url,
                        &[
                            "usage",
                            "budgets",
                            kind,
                            &name,
                            metric.wire(),
                            period.wire(),
                        ],
                    )?;
                    let b = get_json(&client, url, &token).await?;
                    if json {
                        println!("{}", render_manifest_json(&b));
                    } else {
                        println!("{}", render_usage_budgets(&[b]));
                    }
                }
                UsageBudgetAction::Remove {
                    subject,
                    metric,
                    period,
                    token: TokenArg { token },
                } => {
                    let (kind, name) = usage_subject(&subject);
                    let resp = client
                        .delete(admin_url(
                            &base_url,
                            &[
                                "usage",
                                "budgets",
                                kind,
                                &name,
                                metric.wire(),
                                period.wire(),
                            ],
                        )?)
                        .bearer_auth(&token)
                        .send()
                        .await?;
                    let status = resp.status();
                    if !status.is_success() {
                        let body = resp.text().await.unwrap_or_default();
                        anyhow::bail!(rbac_error_message(status, &body));
                    }
                }
            },
        },
        Command::Secret(SecretArgs { action }) => match action {
            SecretAction::Set {
                name,
                source,
                token: TokenArg { token },
            } => {
                let value = read_secret_value(&source)?;
                let resp = client
                    .put(admin_url(&base_url, &["secrets", &name])?)
                    .bearer_auth(&token)
                    .json(&SecretValueBody {
                        value: value.as_str(),
                    })
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(secret_error_message(status, &body));
                }
                let parsed: serde_json::Value = serde_json::from_str(&body)?;
                println!("stored {name} version {}", parsed["version"]);
            }
            SecretAction::Register {
                name,
                external_ref,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["secrets"])?)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({ "name": name, "external_ref": external_ref }))
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(secret_error_message(status, &body));
                }
                println!("registered {name}");
            }
            SecretAction::Rm {
                name,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["secrets", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(secret_error_message(status, &body));
                }
            }
            SecretAction::Get {
                name,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["secrets", &name])?,
                    &token,
                    secret_error_message,
                )
                .await?;
            }
            SecretAction::Ls {
                kind,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["secrets"])?;
                if let Some(kind) = &kind {
                    url.query_pairs_mut().append_pair("kind", kind);
                }
                let all = list_all(&client, url, &token, cli.limit, secret_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
        },
        Command::Service(ServiceArgs { action }) => match action {
            ServiceAction::Add {
                name,
                url,
                auth,
                credential,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["services"])?)
                    .bearer_auth(&token)
                    .json(&service_add_request(
                        &name,
                        &url,
                        &auth,
                        credential.secret.as_deref(),
                        credential.per_user,
                    ))
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
            ServiceAction::Ls {
                user,
                operator,
                status,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["services"])?;
                {
                    let mut q = url.query_pairs_mut();
                    if let Some(u) = &user {
                        q.append_pair("user", u);
                    }
                    if operator {
                        q.append_pair("operator", "true");
                    }
                    if let Some(s) = &status {
                        q.append_pair("status", s);
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            ServiceAction::Get {
                id,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["services", &id.to_string()])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            ServiceAction::Rm {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["services", &id.to_string()])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if status == reqwest::StatusCode::ACCEPTED {
                    println!("deleting (the secret backend is unavailable; the coordinator keeps retrying)");
                } else if status.is_success() {
                    println!("deleted");
                } else {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            ServiceAction::Approve {
                id,
                token: TokenArg { token },
            } => {
                service_transition(&client, &base_url, &token, id, "approve").await?;
            }
            ServiceAction::Reject {
                id,
                token: TokenArg { token },
            } => {
                service_transition(&client, &base_url, &token, id, "reject").await?;
            }
            ServiceAction::Disable {
                id,
                token: TokenArg { token },
            } => {
                service_transition(&client, &base_url, &token, id, "disable").await?;
            }
        },
        Command::Group(GroupArgs { action }) => match action {
            GroupAction::Create {
                name,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["groups"])?)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({ "name": name }))
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            GroupAction::List(TokenArg { token }) => {
                let all = list_all(
                    &client,
                    admin_url(&base_url, &["groups"])?,
                    &token,
                    cli.limit,
                    rbac_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&all));
            }
            GroupAction::Get {
                name,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["groups", &name])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            GroupAction::Delete {
                name,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["groups", &name])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            GroupAction::Members {
                name,
                token: TokenArg { token },
            } => {
                let all = list_all(
                    &client,
                    admin_url(&base_url, &["groups", &name, "members"])?,
                    &token,
                    cli.limit,
                    rbac_error_message,
                )
                .await?;
                println!("{}", render_manifest_json(&all));
            }
            GroupAction::AddMember {
                group,
                username,
                token: TokenArg { token },
            } => {
                let resp = client
                    .put(admin_url(
                        &base_url,
                        &["groups", &group, "members", &username],
                    )?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
            GroupAction::RemoveMember {
                group,
                username,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(
                        &base_url,
                        &["groups", &group, "members", &username],
                    )?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
            }
        },
        Command::EgressEvents(EgressEventsArgs { action }) => match action {
            EgressEventsAction::List { user, turn, tool, reason, source, since, token: TokenArg { token } } => {
                let mut url = admin_url(&base_url, &["egress-events"])?;
                {
                    let mut q = url.query_pairs_mut();
                    for (k, v) in [("user", &user), ("turn", &turn), ("tool", &tool), ("reason", &reason), ("source", &source), ("since", &since)] {
                        if let Some(v) = v {
                            q.append_pair(k, v);
                        }
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
        },
        Command::Audit(AuditArgs { action }) => match action {
            AuditAction::Authz {
                user,
                verdict,
                resource,
                since,
                until,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["audit", "authz"])?;
                {
                    let mut q = url.query_pairs_mut();
                    if let Some(u) = &user {
                        q.append_pair("user", u);
                    }
                    if let Some(v) = &verdict {
                        q.append_pair("verdict", v);
                    }
                    if let Some(r) = &resource {
                        q.append_pair("resource", r);
                    }
                    if let Some(s) = &since {
                        q.append_pair("since", s);
                    }
                    if let Some(u) = &until {
                        q.append_pair("until", u);
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            AuditAction::Mine { verdict, resource, since, until, token: TokenArg { token } } => {
                let mut url = v1_url(&base_url, &["audit"])?;
                {
                    let mut q = url.query_pairs_mut();
                    for (k, v) in [("verdict", &verdict), ("resource", &resource), ("since", &since), ("until", &until)] {
                        if let Some(v) = v {
                            q.append_pair(k, v);
                        }
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            AuditAction::Export { user, verdict, resource, since, until, after_id, token: TokenArg { token } } => {
                let mut url = admin_url(&base_url, &["audit", "authz", "export"])?;
                {
                    let mut q = url.query_pairs_mut();
                    for (k, v) in [("user", &user), ("verdict", &verdict), ("resource", &resource), ("since", &since), ("until", &until)] {
                        if let Some(v) = v {
                            q.append_pair(k, v);
                        }
                    }
                    if let Some(n) = after_id {
                        q.append_pair("after_id", &n.to_string());
                    }
                }
                // An export has no overall deadline (it runs as long as the log is long); only connecting is bounded.
                let mut builder = reqwest::Client::builder().tls_built_in_native_certs(false).connect_timeout(REQUEST_TIMEOUT);
                if let Some(path) = &cli.ca_file {
                    let pem = std::fs::read(path).with_context(|| format!("reading KUBECLAW_ADMIN_CA_FILE {}", path.display()))?;
                    builder = builder.add_root_certificate(
                        reqwest::Certificate::from_pem(&pem).with_context(|| format!("{} is not a PEM certificate", path.display()))?,
                    );
                }
                let stream_client = builder.build().context("building the HTTP client")?;
                let resp = stream_client.get(url).bearer_auth(&token).send().await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                let mut tally = ExportTally::default();
                let mut out = std::io::stdout().lock();
                let mut body = resp.bytes_stream();
                while let Some(chunk) = futures::StreamExt::next(&mut body).await {
                    let chunk = chunk.context("the audit export stream broke; resume with --after-id")?;
                    tally.feed(&chunk);
                    std::io::Write::write_all(&mut out, &chunk)?;
                }
                std::io::Write::flush(&mut out)?;
                anyhow::ensure!(tally.is_complete(), "the audit export ended in the middle of a row; resume with --after-id");
                eprintln!("{}", tally.summary());
            }
        },
        Command::ApiKey(ApiKeyArgs { action }) => match action {
            ApiKeyAction::Create {
                username,
                name,
                expires_in_secs,
                approvals,
                tool,
                token: TokenArg { token },
            } => {
                let mut body = api_key_create_body(&name, expires_in_secs, approvals);
                if !tool.is_empty() {
                    body["tools"] = serde_json::json!(tool);
                }
                let resp = client
                    .post(api_key_url(&base_url, username.as_deref(), &[])?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                let v: serde_json::Value = serde_json::from_str(&body)?;
                let key = v["key"]
                    .as_str()
                    .context("create response carried no key")?;
                eprintln!(
                    "created API key {} ({}); it is shown once -- store it now",
                    v["id"].as_str().unwrap_or("?"),
                    v["name"].as_str().unwrap_or("?")
                );
                println!("{key}");
            }
            ApiKeyAction::List {
                username,
                token: TokenArg { token },
            } => {
                let url = api_key_url(&base_url, username.as_deref(), &[])?;
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            ApiKeyAction::Revoke {
                username,
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(api_key_url(&base_url, username.as_deref(), &[&id.to_string()])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("revoked {id}");
            }
            ApiKeyAction::RevokeAll {
                username,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["users", &username, "api-keys"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("revoked every API key of {username}");
            }
        },
        Command::Schedule(ScheduleArgs { action }) => match action {
            ScheduleAction::List {
                user,
                include_cancelled,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["schedules"])?;
                {
                    let mut q = url.query_pairs_mut();
                    if let Some(u) = &user {
                        q.append_pair("user", u);
                    }
                    if include_cancelled {
                        q.append_pair("include_cancelled", "true");
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            ScheduleAction::Get {
                id,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["schedules", &id.to_string()])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            ScheduleAction::Cancel {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["schedules", &id.to_string(), "cancel"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
        },
        Command::Identity(IdentityArgs { action }) => match action {
            IdentityAction::List {
                needs_relink,
                channel_instance,
                token: TokenArg { token },
            } => {
                let url = identity_list_url(&base_url, needs_relink, channel_instance.as_deref())?;
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            IdentityAction::Get {
                provider,
                subject,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["identities", &provider, &subject])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            IdentityAction::ClearRelink {
                channel_instance,
                native_identity,
                token: TokenArg { token },
            } => {
                let mut req = serde_json::json!({ "channel_instance": channel_instance });
                if let Some(n) = native_identity {
                    req["native_identity"] = n.into();
                }
                let resp = client
                    .post(admin_url(&base_url, &["identity-relinks", "clear"])?)
                    .bearer_auth(&token)
                    .json(&req)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                let parsed: serde_json::Value = serde_json::from_str(&body)?;
                eprintln!("{CLEAR_RELINK_WARNING}");
                println!("cleared: {}", parsed["cleared"]);
            }
        },
        Command::Turn(TurnArgs { action }) => match action {
            TurnAction::Get {
                id,
                token: TokenArg { token },
            } => {
                get_item(
                    &client,
                    admin_url(&base_url, &["turns", &id.to_string()])?,
                    &token,
                    rbac_error_message,
                )
                .await?;
            }
            TurnAction::List {
                user,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["turns"])?;
                if let Some(u) = &user {
                    url.query_pairs_mut().append_pair("user", u);
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            TurnAction::Cancel {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["turns", &id.to_string(), "cancel"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(rbac_error_message(status, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
        },
        Command::Task(TaskArgs { action }) => match action {
            TaskAction::List {
                user,
                status,
                capability,
                token: TokenArg { token },
            } => {
                let url = task_list_url(
                    &base_url,
                    user.as_deref(),
                    status.as_deref(),
                    capability.as_deref(),
                )?;
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            TaskAction::Tree {
                id,
                token: TokenArg { token },
            } => println!("{}", task_tree(&client, &base_url, id, &token).await?),
            TaskAction::Get {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .get(admin_url(&base_url, &["tasks", &id.to_string()])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let st = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !st.is_success() {
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
            TaskAction::Cancel {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["tasks", &id.to_string(), "cancel"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let st = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !st.is_success() {
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
        },
        Command::Approval(ApprovalArgs { action }) => match action {
            ApprovalAction::List {
                user,
                status,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["approvals"])?;
                {
                    let mut q = url.query_pairs_mut();
                    if let Some(u) = &user {
                        q.append_pair("user", u);
                    }
                    if let Some(s) = &status {
                        q.append_pair("status", s);
                    }
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                println!("{}", render_manifest_json(&all));
            }
            ApprovalAction::Get {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .get(admin_url(&base_url, &["approvals", &id.to_string()])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let st = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !st.is_success() {
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
            ApprovalAction::Deny {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .post(admin_url(&base_url, &["approvals", &id.to_string(), "deny"])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let st = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !st.is_success() {
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                println!("{}", render_manifest_json(&serde_json::from_str(&body)?));
            }
        },
        Command::Conversation(ConversationArgs { action }) => match action {
            ConversationAction::Ls {
                channel_instance,
                user,
                unowned,
                conversation_ref,
                token: TokenArg { token },
            } => {
                let mut url = admin_url(&base_url, &["conversations"])?;
                let q = conversation_ls_query(
                    channel_instance.as_deref(),
                    user.as_deref(),
                    unowned,
                    conversation_ref.as_deref(),
                    None,
                );
                if !q.is_empty() {
                    url.set_query(Some(&q));
                }
                let all = list_all(&client, url, &token, cli.limit, rbac_error_message).await?;
                let rows = render_conversation_rows(&all);
                if !rows.is_empty() {
                    println!("{rows}");
                }
            }
            ConversationAction::Get {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .get(admin_url(&base_url, &["conversations", &id])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let st = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !st.is_success() {
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                let row = serde_json::from_str::<serde_json::Value>(&body)?;
                println!("{}", render_conversation_rows(&serde_json::json!([row])));
            }
            ConversationAction::Rm {
                id,
                token: TokenArg { token },
            } => {
                let resp = client
                    .delete(admin_url(&base_url, &["conversations", &id])?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let st = resp.status();
                if !st.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                println!("erased {id}");
            }
            ConversationAction::SetOwner {
                id,
                username,
                token: TokenArg { token },
            } => {
                let resp = client
                    .put(admin_url(&base_url, &["conversations", &id, "owner"])?)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({ "username": username }))
                    .send()
                    .await?;
                let st = resp.status();
                if !st.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(rbac_error_message(st, &body));
                }
                println!("conversation {id} is now owned by {username}");
            }
            ConversationAction::Hold { id, token: TokenArg { token } } => set_hold(&client, &base_url, &id, true, &token).await?,
            ConversationAction::Unhold { id, token: TokenArg { token } } => set_hold(&client, &base_url, &id, false, &token).await?,
        },
        Command::AccessGrant(args) => access_grant_command(&client, &base_url, cli.limit, args).await?,
        Command::Retention(RetentionArgs { action }) => match action {
            RetentionAction::Conversations { days, channel_instance, token: TokenArg { token } } => {
                let days = days.map(|d| d.to_string());
                let url = with_query(
                    admin_url(&base_url, &["retention", "conversations", "preview"])?,
                    &[("days", &days), ("channel_instance", &channel_instance)],
                );
                let body = get_json(&client, url, &token).await?;
                println!("{}", render_manifest_json(&body));
            }
        },
    }

    Ok(())
}

/// `tools mine`: every page of `GET /v1/tools`.
async fn tools_command(client: &reqwest::Client, base: &str, limit: Option<u32>, action: ToolsAction) -> anyhow::Result<()> {
    let ToolsAction::Mine { name, token: TokenArg { token } } = action;
    let url = with_query(v1_url(base, &["tools"])?, &[("name", &name)]);
    println!("{}", render_manifest_json(&list_all(client, url, &token, limit, rbac_error_message).await?));
    Ok(())
}

/// `agent-profiles mine`: every page of `GET /v1/agent-profiles`.
async fn agent_profiles_command(client: &reqwest::Client, base: &str, limit: Option<u32>, action: AgentProfilesAction) -> anyhow::Result<()> {
    let AgentProfilesAction::Mine(TokenArg { token }) = action;
    let url = v1_url(base, &["agent-profiles"])?;
    println!("{}", render_manifest_json(&list_all(client, url, &token, limit, rbac_error_message).await?));
    Ok(())
}

/// `authz check`: `POST /admin/authz/check`; prints the answer.
async fn authz_command(client: &reqwest::Client, base: &str, action: AuthzAction) -> anyhow::Result<()> {
    let AuthzAction::Check { user, verb, resource, channel_instance, token: TokenArg { token } } = action;
    let body = authz_check_body(&user, &verb, &resource, channel_instance.as_deref());
    let resp = client.post(admin_url(base, &["authz", "check"])?).bearer_auth(&token).json(&body).send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(rbac_error_message(status, &text));
    }
    println!("{}", render_manifest_json(&serde_json::from_str(&text)?));
    Ok(())
}

/// `user permissions`: `GET /admin/users/:username/effective-permissions`.
async fn user_permissions(client: &reqwest::Client, base: &str, username: &str, channel_instance: Option<String>, token: &str) -> anyhow::Result<()> {
    let url = with_query(admin_url(base, &["users", username, "effective-permissions"])?, &[("channel_instance", &channel_instance)]);
    get_item(client, url, token, rbac_error_message).await
}

/// `user watchers`: the report `GET /admin/users/:username/watchers` (delegates and operators), grants in force unless `all`.
async fn user_watchers(client: &reqwest::Client, base: &str, username: &str, all: bool, token: &str) -> anyhow::Result<()> {
    let all = all.then(|| "true".to_string());
    let url = with_query(admin_url(base, &["users", username, "watchers"])?, &[("all", &all)]);
    get_item(client, url, token, rbac_error_message).await
}

/// The `POST /admin/authz/check` body (`channel_instance` only when given).
fn authz_check_body(user: &str, verb: &str, resource: &str, channel_instance: Option<&str>) -> serde_json::Value {
    let mut body = serde_json::json!({ "user": user, "verb": verb, "resource": resource });
    if let Some(c) = channel_instance {
        body["channel_instance"] = serde_json::json!(c);
    }
    body
}

/// The `POST /admin/access-grants` body. `expires` is validated as RFC 3339 here (failing before the request); `ttl_hours` counts from `now`.
fn access_grant_create_body(
    delegate: &str,
    target: &str,
    scopes: &[String],
    reason: &str,
    expires: Option<&str>,
    ttl_hours: Option<u64>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<serde_json::Value> {
    let mut body = serde_json::json!({ "delegate": delegate, "target": target, "scopes": scopes, "reason": reason });
    let at = match (expires, ttl_hours) {
        (Some(e), _) => Some(chrono::DateTime::parse_from_rfc3339(e).with_context(|| format!("--expires {e:?} is not an RFC 3339 timestamp"))?.with_timezone(&chrono::Utc)),
        (None, Some(h)) => {
            let hours = i64::try_from(h).ok().and_then(chrono::Duration::try_hours);
            Some(hours.and_then(|d| now.checked_add_signed(d)).context("--ttl-hours is too large")?)
        }
        (None, None) => None,
    };
    if let Some(at) = at {
        body["expires_at"] = serde_json::json!(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    }
    Ok(body)
}

/// `access-grant create|list|revoke` (`/admin/access-grants`).
async fn access_grant_command(client: &reqwest::Client, base: &str, limit: Option<u32>, args: AccessGrantArgs) -> anyhow::Result<()> {
    match args.action {
        AccessGrantAction::Create { delegate, target, scope, reason, expires, ttl_hours, token: TokenArg { token } } => {
            let body = access_grant_create_body(&delegate, &target, &scope, &reason, expires.as_deref(), ttl_hours, chrono::Utc::now())?;
            let resp = client.post(admin_url(base, &["access-grants"])?).bearer_auth(&token).json(&body).send().await?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                anyhow::bail!(rbac_error_message(status, &text));
            }
            println!("{}", render_manifest_json(&serde_json::from_str(&text)?));
        }
        AccessGrantAction::List { delegate, target, all, token: TokenArg { token } } => {
            let active = (!all).then(|| "true".to_string());
            let url = with_query(admin_url(base, &["access-grants"])?, &[("delegate", &delegate), ("target", &target), ("active", &active)]);
            // Every page is fetched unless the global `--limit` caps the rows, as for the other list commands.
            let all = list_all(client, url, &token, limit, rbac_error_message).await?;
            println!("{}", render_manifest_json(&all));
        }
        AccessGrantAction::Revoke { id, token: TokenArg { token } } => {
            let resp = client.delete(admin_url(base, &["access-grants", &id.to_string()])?).bearer_auth(&token).send().await?;
            let status = resp.status();
            if !status.is_success() {
                anyhow::bail!(rbac_error_message(status, &resp.text().await.unwrap_or_default()));
            }
            println!("revoked access grant {id}");
        }
    }
    Ok(())
}

/// `user set-integration`: `PUT /admin/users/:username/integration`; prints the user.
async fn set_integration(client: &reqwest::Client, base: &str, username: &str, on: bool, token: &str) -> anyhow::Result<()> {
    let resp = client
        .put(admin_url(base, &["users", username, "integration"])?)
        .bearer_auth(token)
        .json(&serde_json::json!({ "integration": on }))
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(rbac_error_message(status, &text));
    }
    println!("{}", render_manifest_json(&serde_json::from_str(&text)?));
    Ok(())
}

/// `conversation hold|unhold`: `PUT /admin/conversations/:id/hold`.
async fn set_hold(client: &reqwest::Client, base: &str, id: &str, hold: bool, token: &str) -> anyhow::Result<()> {
    let resp = client
        .put(admin_url(base, &["conversations", id, "hold"])?)
        .bearer_auth(token)
        .json(&serde_json::json!({ "hold": hold }))
        .send()
        .await?;
    let st = resp.status();
    if !st.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!(rbac_error_message(st, &body));
    }
    println!("conversation {id} retention hold: {}", if hold { "on" } else { "off" });
    Ok(())
}

/// Shared tail of `login`/`login-oidc`: POST the credentials body, print
/// the bare token on success (nothing else, so `TOKEN=$(kubeclaw-admin
/// login ...)` works), or exit non-zero with the mapped error message.
async fn login(
    client: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
) -> anyhow::Result<()> {
    let resp = client
        .post(join_url(url, "/v1/session"))
        .json(body)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let response_body = resp.text().await.unwrap_or_default();
        anyhow::bail!(login_error_message(status, &response_body));
    }
    let parsed: serde_json::Value = resp.json().await?;
    let token = parsed["token"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no 'token' field in the /v1/session response"))?;
    println!("{token}");
    Ok(())
}

/// `POST /admin/services/<id>/<verb>`: prints `<name> <status>` on success.
async fn service_transition(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    id: uuid::Uuid,
    verb: &str,
) -> anyhow::Result<()> {
    let resp = client
        .post(admin_url(base, &["services", &id.to_string(), verb])?)
        .bearer_auth(token)
        .send()
        .await?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(rbac_error_message(status, &body));
    }
    let v: serde_json::Value = serde_json::from_str(&body)?;
    println!(
        "{} {}",
        v["name"].as_str().unwrap_or("?"),
        v["status"].as_str().unwrap_or("?")
    );
    Ok(())
}

/// U5/spec section 4 consumer 8: the warning names the cap the response says applied; an older coordinator sends no `ceiling`.
fn cap_warning_line(ceiling: Option<&str>, permission: &str) -> String {
    match ceiling {
        Some("attested-ceiling") => format!(
            "warning: channel is adapter-attested; attested-ceiling does not permit {permission}"
        ),
        _ => format!(
            "warning: channel is unverified; unverified-ceiling does not permit {permission}"
        ),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_cli_warning_names_the_ceiling_the_response_names() {
        assert_eq!(
            cap_warning_line(Some("attested-ceiling"), "invoke tool:x"),
            "warning: channel is adapter-attested; attested-ceiling does not permit invoke tool:x"
        );
        assert_eq!(
            cap_warning_line(Some("unverified-ceiling"), "invoke tool:x"),
            "warning: channel is unverified; unverified-ceiling does not permit invoke tool:x"
        );
        assert_eq!(
            cap_warning_line(None, "invoke tool:x"),
            "warning: channel is unverified; unverified-ceiling does not permit invoke tool:x",
            "an older coordinator"
        );
    }

    use super::*;

    #[test]
    fn secret_ls_takes_only_the_two_kinds() {
        let parse = |kind: &[&str]| {
            let mut a = vec![
                "kubeclaw-admin",
                "--url",
                "http://x",
                "secret",
                "ls",
                "--token",
                "t",
            ];
            a.extend(kind);
            Cli::try_parse_from(a).is_ok()
        };
        assert!(parse(&[]) && parse(&["--kind", "shared"]) && parse(&["--kind", "per_user"]));
        assert!(!parse(&["--kind", "bogus"]) && !parse(&["--kind", ""]));
    }

    #[test]
    fn identity_list_parses_with_or_without_needs_relink_and_link_identity_takes_a_fingerprint() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "identity",
            "list",
            "--needs-relink",
            "--channel-instance",
            "dev",
            "--token",
            "t"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "identity",
            "clear-relink",
            "--channel-instance",
            "dev",
            "--token",
            "t"
        ])
        .is_ok());
        assert!(
            Cli::try_parse_from([
                "kubeclaw-admin",
                "--url",
                "http://x",
                "identity",
                "clear-relink",
                "--token",
                "t"
            ])
            .is_err(),
            "--instance is required"
        );
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "link-identity",
            "--provider",
            "channel:d",
            "--subject",
            "s",
            "--username",
            "u",
            "--fingerprint",
            "fp",
            "--token",
            "t"
        ])
        .is_ok());
        let url = identity_list_url("http://h", true, Some("dev")).unwrap();
        assert_eq!(
            url.as_str(),
            "http://h/admin/identities?needs_relink=true&channel_instance=dev"
        );
        assert_eq!(
            identity_list_url("http://h", true, None).unwrap().query(),
            Some("needs_relink=true")
        );
        assert_eq!(
            identity_list_url("http://h", false, Some("dev"))
                .unwrap()
                .query(),
            Some("channel_instance=dev"),
            "without --needs-relink every link is listed"
        );
    }

    /// Item URLs: every segment is one percent-encoded path segment, so a Matrix id (`@`, `:`) or a subject containing `/` cannot
    /// escape its position; the body-less DELETE routes depend on it.
    #[test]
    fn item_urls_encode_each_subject_as_one_segment() {
        let url = admin_url(
            "http://h",
            &["identities", "channel:matrix", "@a/b:example.org"],
        )
        .unwrap();
        assert_eq!(
            url.path(),
            "/admin/identities/channel:matrix/@a%2Fb:example.org"
        );
        let q = quota_item_segments(
            &QuotaSubjectArg {
                user: Some("alice".into()),
                channel_instance: None,
            },
            "llm_turn",
        );
        assert_eq!(q, ["user", "alice", "llm_turn"]);
        let q = quota_item_segments(
            &QuotaSubjectArg {
                user: None,
                channel_instance: Some("irc-1".into()),
            },
            "llm_turn",
        );
        assert_eq!(q, ["channel_instance", "irc-1", "llm_turn"]);
    }

    #[test]
    fn get_subcommands_parse() {
        let id = "0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11";
        for args in [
            vec!["user", "get", "alice"],
            vec!["group", "get", "ops"],
            vec!["service", "get", id],
            vec!["schedule", "get", id],
            vec!["turn", "get", id],
            vec!["turn", "list", "--user", "alice"],
            vec!["secret", "get", "acme"],
            vec![
                "binding",
                "get",
                "--role",
                "r",
                "--subject-kind",
                "user",
                "--subject",
                "alice",
            ],
            vec!["quota", "get", "--user", "alice", "--kind", "llm_turn"],
            vec![
                "identity",
                "get",
                "--provider",
                "channel:x",
                "--subject",
                "s",
            ],
        ] {
            let mut full = vec!["kubeclaw-admin", "--url", "http://x"];
            full.extend(args.iter());
            full.extend(["--token", "t"]);
            assert!(Cli::try_parse_from(full).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn quota_set_accepts_the_embedding_call_kind() {
        let parsed = Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "quota",
            "set",
            "--user",
            "alice",
            "--kind",
            "embedding_call",
            "--capacity",
            "5",
            "--refill-per-second",
            "1",
            "--token",
            "t",
        ]);
        assert!(parsed.is_ok());
        let body = quota_subject_request(
            &QuotaSubjectArg {
                user: Some("alice".into()),
                channel_instance: None,
            },
            Some("embedding_call"),
            Some(5.0),
            Some(1.0),
        );
        assert_eq!(body["kind"], "embedding_call");
    }

    #[test]
    fn turn_list_and_cancel_parse() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "turn",
            "list",
            "--token",
            "t"
        ])
        .is_ok());
        let id = "0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11";
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "turn",
            "cancel",
            id,
            "--token",
            "t"
        ])
        .is_ok());
        // A non-UUID id is refused client-side; so is a missing one.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "turn",
            "cancel",
            "nope",
            "--token",
            "t"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "turn",
            "cancel",
            "--token",
            "t"
        ])
        .is_err());
    }

    #[tokio::test]
    async fn list_all_follows_cursors_and_refuses_a_cursor_that_does_not_advance() {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;
        async fn paged(Query(q): Query<HashMap<String, String>>) -> Json<serde_json::Value> {
            match q.get("cursor").map(String::as_str) {
                None => Json(serde_json::json!({"items": [1], "next_cursor": "b"})),
                Some("b") => Json(serde_json::json!({"items": [2], "next_cursor": null})),
                _ => unreachable!(),
            }
        }
        async fn stuck() -> Json<serde_json::Value> {
            Json(serde_json::json!({"items": [1], "next_cursor": "same"}))
        }
        let app = Router::new()
            .route("/paged", get(paged))
            .route("/stuck", get(stuck));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let url = |p: &str| reqwest::Url::parse(&format!("http://{addr}{p}")).unwrap();
        let ok = list_all(&client, url("/paged"), "t", None, rbac_error_message)
            .await
            .unwrap();
        assert_eq!(ok, serde_json::json!([1, 2]));
        let err = list_all(&client, url("/stuck"), "t", None, rbac_error_message)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("same next_cursor"), "{err}");
        // `--limit` stops before the loop matters.
        let capped = list_all(&client, url("/stuck"), "t", Some(1), rbac_error_message)
            .await
            .unwrap();
        assert_eq!(capped, serde_json::json!([1]));
    }

    async fn recording_server(
        answer: (axum::http::StatusCode, String),
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>, Option<String>)>>>,
    ) {
        use axum::{extract::State, http::Request, routing::get, Router};
        type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>, Option<String>)>>>;
        let seen: Seen = Default::default();
        let app = Router::new()
            .fallback(get(
                |State((seen, answer)): State<(Seen, (axum::http::StatusCode, String))>,
                 req: Request<axum::body::Body>| async move {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    seen.lock().unwrap().push((
                        req.uri().path().to_string(),
                        req.uri().query().map(str::to_string),
                        auth,
                    ));
                    answer
                },
            ))
            .with_state((seen.clone(), answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, seen)
    }

    #[tokio::test]
    async fn task_list_sends_the_capability_key() {
        let page = r#"{"items":[],"next_cursor":null}"#.to_string();
        let (addr, seen) = recording_server((axum::http::StatusCode::OK, page)).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        for (u, s, c) in [
            (None, None, Some("echo")),
            (Some("u"), Some("running"), Some("echo")),
            (None, None, None),
            (Some("u"), None, None),
            (None, None, Some("a&b=c")),
        ] {
            let url = task_list_url(&base, u, s, c).unwrap();
            list_all(&client, url, "t", None, rbac_error_message)
                .await
                .unwrap();
        }
        let q: Vec<Option<String>> = seen.lock().unwrap().iter().map(|r| r.1.clone()).collect();
        assert_eq!(q[0].as_deref(), Some("capability=echo"));
        assert_eq!(
            q[1].as_deref(),
            Some("user=u&status=running&capability=echo")
        );
        // The same URL as before this flag existed (an empty query, as `query_pairs_mut` leaves it).
        assert_eq!(q[2].as_deref().unwrap_or(""), "");
        assert_eq!(q[3].as_deref(), Some("user=u"));
        let parsed = reqwest::Url::parse(&format!("http://x/?{}", q[4].as_deref().unwrap())).unwrap();
        let pairs: Vec<_> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs, vec![("capability".to_string(), "a&b=c".to_string())]);
    }

    #[tokio::test]
    async fn tree_prints_the_route_answer_as_json() {
        let tree = serde_json::json!({
            "task": {"id": "x", "progress": "a\u{202e}b\u{1b}[31m"},
            "children": [], "runs": []
        });
        let (addr, _) = recording_server((axum::http::StatusCode::OK, tree.to_string())).await;
        let id = uuid::Uuid::nil();
        let out = task_tree(&reqwest::Client::new(), &format!("http://{addr}"), id, "t")
            .await
            .unwrap();
        assert_eq!(out, render_manifest_json(&tree));
        // Bidi characters pass through as data (no outline is printed); controls are escaped by serde.
        assert!(out.contains('\u{202e}'));
        assert!(!out.contains('\u{1b}'));
    }

    #[tokio::test]
    async fn tree_surfaces_core_s_403_message() {
        let (addr, _) = recording_server((
            axum::http::StatusCode::FORBIDDEN,
            "missing read on admin:agent_runs".to_string(),
        ))
        .await;
        let err = task_tree(
            &reqwest::Client::new(),
            &format!("http://{addr}"),
            uuid::Uuid::nil(),
            "t",
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            rbac_error_message(
                reqwest::StatusCode::FORBIDDEN,
                "missing read on admin:agent_runs"
            )
        );
        assert!(err.to_string().contains("missing read on admin:agent_runs"));
    }

    #[tokio::test]
    async fn tree_path_is_admin_tasks_id_tree() {
        let (addr, seen) =
            recording_server((axum::http::StatusCode::OK, "{}".to_string())).await;
        let id = uuid::Uuid::parse_str("0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11").unwrap();
        task_tree(&reqwest::Client::new(), &format!("http://{addr}"), id, "tok")
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0].0,
            "/admin/tasks/0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11/tree"
        );
        assert_eq!(seen[0].2.as_deref(), Some("Bearer tok"));
    }

    #[test]
    fn schedule_list_and_cancel_parse() {
        let list = Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "schedule",
            "list",
            "--user",
            "alice",
            "--include-cancelled",
            "--limit",
            "5",
            "--token",
            "t",
        ]);
        assert!(list.is_ok());
        let id = "0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11";
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "schedule",
            "cancel",
            id,
            "--token",
            "t"
        ])
        .is_ok());
        // A non-UUID id is refused client-side.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "schedule",
            "cancel",
            "nope",
            "--token",
            "t"
        ])
        .is_err());
        // Missing id.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "schedule",
            "cancel",
            "--token",
            "t"
        ])
        .is_err());
    }

    #[test]
    fn registry_put_warnings_are_extracted_from_the_response_body() {
        assert_eq!(
            registry_put_warnings(r#"{"warnings":["w1","w2"]}"#),
            vec!["w1".to_string(), "w2".to_string()]
        );
        assert!(
            registry_put_warnings("").is_empty(),
            "an empty body (no warnings) prints nothing"
        );
        assert!(registry_put_warnings("not json").is_empty());
        assert!(registry_put_warnings(r#"{"other":1}"#).is_empty());
    }

    #[test]
    fn join_url_collapses_a_trailing_slash_on_the_base() {
        assert_eq!(
            join_url("http://host:9002/", "/admin/users"),
            "http://host:9002/admin/users"
        );
        assert_eq!(
            join_url("http://host:9002", "/admin/users"),
            "http://host:9002/admin/users"
        );
    }

    /// R-g regression: a manifest name containing '/' or "../" must stay a
    /// single, opaque, percent-encoded path segment under `tools/` -- never
    /// interpreted as extra path separators or a parent-directory hop that
    /// could reach `/admin/registry/capabilities/...` from a `tools`-only
    /// request. Mutation that must make this fail: revert `registry_url` to
    /// building the path with `format!("/admin/registry/{segment}/{name}")`.
    #[test]
    fn registry_url_keeps_a_slash_or_dotdot_containing_name_as_one_encoded_segment() {
        let url = registry_url("http://host:9002", "tools", Some("evil/../capabilities/x"))
            .expect("valid base url");
        let segments: Vec<&str> = url.path_segments().expect("url is a base").collect();
        assert_eq!(
            segments,
            ["admin", "registry", "tools", "evil%2F..%2Fcapabilities%2Fx"],
            "the name must remain exactly one segment after 'tools', not be split or normalised: {url}"
        );

        // Positive control: an ordinary name is unaffected.
        let ok = registry_url("http://host:9002", "tools", Some("http_get")).unwrap();
        assert_eq!(
            ok.as_str(),
            "http://host:9002/admin/registry/tools/http_get"
        );
    }

    #[test]
    fn registry_url_with_no_name_builds_the_list_route() {
        let url = registry_url("http://host:9002", "capabilities", None).unwrap();
        assert_eq!(url.as_str(), "http://host:9002/admin/registry/capabilities");
    }

    #[test]
    fn registration_get_and_set_parse_and_set_needs_a_mode() {
        for argv in [
            vec!["kubeclaw-admin", "--url", "http://x", "registration", "get", "--token", "t"],
            vec![
                "kubeclaw-admin", "--url", "http://x", "registration", "set", "--mode", "closed",
                "--allowed-group", "a", "--allowed-group", "b", "--allowed-email-domain", "c.com",
                "--pending-max", "5", "--token", "t",
            ],
            vec!["kubeclaw-admin", "--url", "http://x", "registration", "set", "--mode", "open", "--api-key", "kcak_x"],
        ] {
            assert!(Cli::try_parse_from(argv.clone()).is_ok(), "{argv:?}");
        }
        assert!(
            Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "registration", "set", "--token", "t"]).is_err(),
            "set needs --mode"
        );
        assert!(
            Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "registration", "get"]).is_err(),
            "get needs a credential"
        );
    }

    #[test]
    fn users_keeps_its_bare_form_and_gains_list_and_approve() {
        for argv in [
            vec![
                "kubeclaw-admin",
                "--url",
                "http://x",
                "users",
                "--token",
                "t",
            ],
            vec![
                "kubeclaw-admin",
                "--url",
                "http://x",
                "users",
                "list",
                "--status",
                "pending",
                "--since",
                "2026-01-01T00:00:00Z",
                "--token",
                "t",
            ],
            vec![
                "kubeclaw-admin",
                "--url",
                "http://x",
                "users",
                "approve",
                "alice",
                "--token",
                "t",
            ],
            vec![
                "kubeclaw-admin",
                "--url",
                "http://x",
                "users",
                "list",
                "--api-key",
                "kcak_x",
            ],
        ] {
            assert!(Cli::try_parse_from(argv.clone()).is_ok(), "{argv:?}");
        }
        assert!(
            Cli::try_parse_from([
                "kubeclaw-admin",
                "--url",
                "http://x",
                "users",
                "approve",
                "--token",
                "t"
            ])
            .is_err(),
            "approve needs a username"
        );
        assert!(
            Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "users", "list"]).is_err(),
            "list without a credential is refused"
        );
    }

    #[test]
    fn render_manifest_json_keeps_user_and_whoami_fields_and_order() {
        let users = serde_json::json!([
            {"id": "id-1", "username": "alice", "status": "active"},
            {"id": "id-2", "username": "oidc:https://idp.example:sub-9", "status": "disabled"},
        ]);
        let back: serde_json::Value = serde_json::from_str(&render_manifest_json(&users)).unwrap();
        assert_eq!(back, users);
        assert_eq!(render_manifest_json(&serde_json::json!([])), "[]");
    }

    #[test]
    fn stdin_password_trimming_strips_exactly_one_trailing_newline() {
        assert_eq!(trim_trailing_newline("hunter2\n"), "hunter2");
        assert_eq!(trim_trailing_newline("hunter2"), "hunter2");
        // Inner whitespace and any newline beyond the single trailing one
        // must survive untouched.
        assert_eq!(trim_trailing_newline("hun ter2\n\n"), "hun ter2\n");
    }

    #[test]
    fn login_requires_exactly_one_password_source() {
        // Neither flag: parse error.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "login",
            "--username",
            "u",
        ])
        .is_err());

        // Both flags: parse error.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "login",
            "--username",
            "u",
            "--password",
            "p",
            "--password-stdin",
        ])
        .is_err());

        // Exactly one: parses.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "login",
            "--username",
            "u",
            "--password",
            "p",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "login",
            "--username",
            "u",
            "--password-stdin",
        ])
        .is_ok());
    }

    #[test]
    fn a_401_on_the_login_path_maps_to_exactly_authentication_failed_and_never_names_the_username()
    {
        // The attempted username never even reaches this function -- it
        // takes no such parameter -- so there is nothing for it to leak.
        // This would fail if a future edit started interpolating a
        // username into the message.
        let msg = login_error_message(reqwest::StatusCode::UNAUTHORIZED, "");
        assert_eq!(msg, "authentication failed");
    }

    #[test]
    fn a_429_on_login_says_throttled_and_reveals_nothing_else() {
        let msg = login_error_message(reqwest::StatusCode::TOO_MANY_REQUESTS, "ignored");
        assert!(msg.contains("throttled") && !msg.contains("ignored"));
    }

    #[test]
    fn logout_parses_with_a_token_and_requires_one() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "logout",
            "--token",
            "t"
        ])
        .is_ok());
        std::env::remove_var("KUBECLAW_ADMIN_TOKEN");
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "logout"]).is_err());
    }

    #[test]
    fn a_403_on_an_authenticated_command_names_the_missing_grant_not_the_body() {
        let msg = authenticated_error_message(reqwest::StatusCode::FORBIDDEN, "ignored");
        assert_eq!(
            msg,
            "not authorized: this account lacks the required admin grant"
        );
    }

    #[test]
    fn a_401_on_an_authenticated_command_names_the_token_problem() {
        let msg = authenticated_error_message(reqwest::StatusCode::UNAUTHORIZED, "ignored");
        assert_eq!(msg, "not authenticated: token missing, invalid or expired");
    }

    #[test]
    fn the_local_credentials_body_matches_the_servers_credentials_enum_exactly() {
        // `Credentials` is `#[serde(tag = "type", rename_all =
        // "snake_case")]` with a `Local { username, password }` variant, so
        // these three keys and the `"local"` tag are the contract. Nothing
        // in the type system holds this literal to it -- this test does.
        assert_eq!(
            local_credentials("alice", "hunter2"),
            serde_json::json!({
                "type": "local",
                "username": "alice",
                "password": "hunter2",
            })
        );
    }

    #[test]
    fn the_oidc_credentials_body_matches_the_servers_credentials_enum_exactly() {
        assert_eq!(
            oidc_credentials("a.b.c"),
            serde_json::json!({
                "type": "oidc",
                "id_token": "a.b.c",
            })
        );
    }

    #[test]
    fn service_token_request_carries_ttl_only_when_given() {
        assert_eq!(
            service_token_request(Some(60)),
            serde_json::json!({"ttl_secs": 60})
        );
        assert_eq!(service_token_request(None), serde_json::json!({}));
    }

    /// Spec delta #6 / requirement 1: omitting `--entry` entirely must
    /// produce a request body with NO `"entries"` key at all, never
    /// `"entries": []` -- those mean different things server-side (B8: an
    /// explicit empty list is refused outright, an absent field defaults to
    /// the whole allow-list). This is the direct, route-body-level
    /// assertion of that property; the CLI-level version lives in
    /// `admin_cli.rs`'s channel-token mint test.
    #[test]
    fn channel_token_request_omits_the_entries_key_entirely_when_entry_was_never_given() {
        let body = channel_token_request(
            "signal",
            "channel-local-1",
            "channel:signal-1",
            &[],
            Some(86400),
        );
        assert!(
            body.get("entries").is_none(),
            "an empty entries slice must omit the key, not send an empty array: {body}"
        );
    }

    /// Positive control for the test above: one or more `--entry` flags
    /// produce a present `"entries"` key carrying exactly those values, in
    /// order.
    #[test]
    fn channel_token_request_carries_entries_verbatim_when_entry_was_given() {
        let entries = vec!["tunnel-echo".to_string(), "tunnel-echo-2".to_string()];
        let body = channel_token_request(
            "signal",
            "channel-local-1",
            "channel:signal-1",
            &entries,
            Some(86400),
        );
        assert_eq!(
            body["entries"],
            serde_json::json!(["tunnel-echo", "tunnel-echo-2"]),
            "a non-empty entries slice must reach the body exactly: {body}"
        );
    }

    #[test]
    fn registry_kind_maps_to_the_right_url_segment_and_id_field() {
        assert_eq!(RegistryKind::Tool.url_segment(), "tools");
        assert_eq!(RegistryKind::Tool.id_field(), "name");
        assert_eq!(RegistryKind::Capability.url_segment(), "capabilities");
        assert_eq!(RegistryKind::Capability.id_field(), "name");
        assert_eq!(RegistryKind::Channel.url_segment(), "channels");
        // The property under test: channel's id field is "type", not
        // "name" -- the one place the three kinds genuinely differ.
        assert_eq!(RegistryKind::Channel.id_field(), "type");
    }

    #[test]
    fn a_400_on_a_registry_command_surfaces_the_response_body_not_a_generic_message() {
        let msg = registry_error_message(reqwest::StatusCode::BAD_REQUEST, "name: reserved prefix");
        assert!(
            msg.contains("name: reserved prefix"),
            "the validation failure text must reach the operator: {msg}"
        );
    }

    #[test]
    fn a_409_on_a_registry_delete_names_the_in_use_reason() {
        // The coordinator's delete-channel InUse 409 has an empty body.
        let msg = registry_error_message(reqwest::StatusCode::CONFLICT, "");
        assert!(msg.contains("channel_instance"));
        let msg = registry_error_message(reqwest::StatusCode::CONFLICT, "  \n");
        assert!(msg.contains("channel_instance"));
    }

    #[test]
    fn a_non_empty_409_body_is_shown_verbatim_trimmed() {
        let msg = registry_error_message(reqwest::StatusCode::CONFLICT, " some other conflict\n");
        assert_eq!(msg, "some other conflict");
    }

    #[test]
    fn a_409_naming_a_taken_workload_pair_surfaces_the_body_not_the_channel_in_use_text() {
        let body = kubeclaw_coordinator::admin::WORKLOAD_TAKEN_MSG;
        let msg = registry_error_message(reqwest::StatusCode::CONFLICT, body);
        assert_eq!(msg, body);
    }

    #[test]
    fn registry_put_requires_kind_file_and_a_token_source() {
        assert!(
            Cli::try_parse_from([
                "kubeclaw-admin",
                "--url",
                "http://x",
                "registry",
                "put",
                "tool",
                "--file",
                "manifest.json",
            ])
            .is_err(),
            "no token source at all must fail to parse"
        );

        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "registry",
            "put",
            "tool",
            "--file",
            "manifest.json",
            "--token",
            "t",
        ])
        .is_ok());
    }

    #[test]
    fn admin_url_keeps_a_slash_or_dotdot_containing_id_as_one_encoded_segment() {
        let url = admin_url("http://host:9002", &["roles", "evil/../users/x"]).expect("valid base");
        let segments: Vec<&str> = url.path_segments().expect("url is a base").collect();
        assert_eq!(
            segments,
            ["admin", "roles", "evil%2F..%2Fusers%2Fx"],
            "the id must remain exactly one segment after 'roles', not be split or normalised: {url}"
        );

        // Positive control: an ordinary id is unaffected.
        let ok = admin_url("http://host:9002", &["channel-instances", "http-1"]).unwrap();
        assert_eq!(
            ok.as_str(),
            "http://host:9002/admin/channel-instances/http-1"
        );
    }

    #[test]
    fn api_key_flag_authenticates_in_place_of_token() {
        let cli = Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "whoami",
            "--api-key",
            "kcak_abc",
        ])
        .expect("--api-key alone satisfies the credential requirement");
        let Command::Whoami(TokenArg { token }) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(token, "kcak_abc");
    }

    #[test]
    fn a_credential_is_still_required() {
        // (Skipped if the ambient environment supplies one.)
        if std::env::var_os("KUBECLAW_ADMIN_TOKEN").is_some()
            || std::env::var_os("KUBECLAW_ADMIN_API_KEY").is_some()
        {
            return;
        }
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "whoami"]).is_err());
    }

    #[test]
    fn api_key_subcommands_parse_and_the_create_body_omits_absent_expiry() {
        let cli = Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "api-key",
            "create",
            "--username",
            "alice",
            "--name",
            "ci",
            "--expires-in-secs",
            "3600",
            "--token",
            "t",
        ])
        .unwrap();
        assert!(matches!(cli.command, Command::ApiKey(_)));
        assert_eq!(
            api_key_create_body("ci", Some(3600), false),
            serde_json::json!({"name": "ci", "expires_in_secs": 3600})
        );
        assert_eq!(
            api_key_create_body("ci", None, false),
            serde_json::json!({"name": "ci"})
        );
        assert_eq!(
            api_key_create_body("ci", None, true),
            serde_json::json!({"name": "ci", "approvals": true})
        );
        let with_flag = Cli::try_parse_from([
            "kubeclaw-admin", "--url", "http://x", "api-key", "create", "--username", "alice", "--name", "ci",
            "--approvals", "--token", "t",
        ])
        .unwrap();
        assert!(matches!(
            with_flag.command,
            Command::ApiKey(ApiKeyArgs { action: ApiKeyAction::Create { approvals: true, .. } })
        ));
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "api-key",
            "revoke",
            "--username",
            "alice",
            "--id",
            "not-a-uuid",
            "--token",
            "t",
        ])
        .is_err());
    }

    #[test]
    fn api_key_revoke_all_parses_and_needs_a_username() {
        let cli = Cli::try_parse_from([
            "kubeclaw-admin", "--url", "http://x", "api-key", "revoke-all", "--username", "alice", "--token", "t",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::ApiKey(ApiKeyArgs { action: ApiKeyAction::RevokeAll { .. } })
        ));
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "api-key", "revoke-all", "--token", "t"]).is_err());
    }

    #[test]
    fn approval_subcommands_parse() {
        let list = Cli::try_parse_from([
            "kubeclaw-admin", "--url", "http://x", "approval", "list", "--user", "alice", "--status", "pending",
            "--token", "t",
        ])
        .unwrap();
        assert!(matches!(
            list.command,
            Command::Approval(ApprovalArgs { action: ApprovalAction::List { user: Some(_), status: Some(_), .. } })
        ));
        let id = uuid::Uuid::new_v4().to_string();
        for sub in ["get", "deny"] {
            let cli = Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "approval", sub, &id, "--token", "t"]).unwrap();
            assert!(matches!(cli.command, Command::Approval(_)));
        }
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "approval", "get", "nope", "--token", "t"]).is_err());
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "approval", "approve", &id, "--token", "t"]).is_err());
    }

    #[test]
    fn the_key_routes_are_the_own_ones_without_a_username_and_the_operators_with_one() {
        assert_eq!(api_key_url("http://h:1", None, &[]).unwrap().as_str(), "http://h:1/v1/api-keys");
        assert_eq!(api_key_url("http://h:1", None, &["i"]).unwrap().as_str(), "http://h:1/v1/api-keys/i");
        assert_eq!(api_key_url("http://h:1", Some("alice"), &[]).unwrap().as_str(), "http://h:1/admin/users/alice/api-keys");
        assert_eq!(api_key_url("http://h:1", Some("a"), &["i"]).unwrap().as_str(), "http://h:1/admin/users/a/api-keys/i");
    }

    #[test]
    fn two_passwords_come_from_two_lines_and_nothing_else_is_accepted() {
        assert_eq!(split_two_passwords("old pass\nnew pass\n").unwrap(), ("old pass".to_string(), "new pass".to_string()));
        assert_eq!(split_two_passwords("a\r\nb").unwrap(), ("a".to_string(), "b".to_string()));
        for bad in ["", "only one\n", "\nnew\n", "old\n\n"] {
            assert!(split_two_passwords(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn server_error_names_the_field_when_the_answer_has_one() {
        use reqwest::StatusCode as S;
        let body = r#"{"code":"invalid_manifest","message":"has more than 16 items","field":"credentials"}"#;
        assert_eq!(
            server_error(S::BAD_REQUEST, body).unwrap(),
            "has more than 16 items (invalid_manifest, field: credentials)"
        );
        assert_eq!(
            server_error(S::NOT_FOUND, r#"{"code":"not_found","message":"no such user","field":"user"}"#).unwrap(),
            "not found: no such user (not_found, field: user)"
        );
        assert_eq!(
            server_error(S::BAD_REQUEST, "{\"message\":\"m\",\"field\":\"a\\u001bb\"}").unwrap(),
            "m (field: ab)"
        );
    }

    #[test]
    fn admin_url_with_no_extra_segments_builds_the_bare_admin_route() {
        let url = admin_url("http://host:9002", &["bindings"]).unwrap();
        assert_eq!(url.as_str(), "http://host:9002/admin/bindings");
    }

    #[test]
    fn admin_url_supports_multiple_segments_after_the_id_like_set_password() {
        let url = admin_url("http://host:9002", &["users", "alice", "password"]).unwrap();
        assert_eq!(url.as_str(), "http://host:9002/admin/users/alice/password");
    }

    #[test]
    fn output_credential_with_no_out_arg_is_a_noop_error_free_path() {
        // stdout printing has no observable return value to assert on
        // here; this just proves it doesn't error with no file given.
        let out = CredentialOutArg {
            credential_out: None,
        };
        assert!(output_credential("abc123", &out).is_ok());
    }

    #[test]
    fn output_credential_writes_to_the_given_file_with_owner_only_permissions() {
        let path = std::env::temp_dir().join(format!(
            "kubeclaw-admin-cred-out-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let out = CredentialOutArg {
            credential_out: Some(path.clone()),
        };
        output_credential("the-plaintext-credential", &out).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.trim(), "the-plaintext-credential");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "credential file must be owner-read/write only");
        }

        let _ = std::fs::remove_file(&path);
    }

    /// Fix round 1 regression: `--credential-out` pointed at a file that
    /// ALREADY EXISTS with a world-readable mode (the normal `rotate-
    /// credential --credential-out <same file>` workflow, rotating into a
    /// path a previous `put`/`rotate` created). `OpenOptionsExt::mode`
    /// only applies when `open()` itself creates the inode, so without an
    /// explicit re-chmod after opening, the new credential would land in a
    /// file still readable by everyone. Mutation that must make this fail:
    /// remove the `f.set_permissions(..0o600..)` call this test guards.
    #[cfg(unix)]
    #[test]
    fn output_credential_forces_an_existing_world_readable_file_down_to_0600() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "kubeclaw-admin-cred-out-preexisting-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "stale junk content from a previous run").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let out = CredentialOutArg {
            credential_out: Some(path.clone()),
        };
        output_credential("the-freshly-rotated-credential", &out).unwrap();

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents.trim(),
            "the-freshly-rotated-credential",
            "the stale junk must be gone, replaced by exactly the new credential"
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "a pre-existing file's mode must be forced to 0600, not left at whatever it was"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rbac_error_message_400_surfaces_the_response_body() {
        let msg = rbac_error_message(reqwest::StatusCode::BAD_REQUEST, "\"invoke\" is not valid");
        assert!(msg.contains("\"invoke\" is not valid"), "{msg}");
    }

    #[test]
    fn rbac_error_message_403_with_a_body_surfaces_the_missing_grant() {
        // The escalation guard's own 403 body, e.g. from role/binding PUT
        // or set-password -- distinct from a bare missing-admin-grant 403,
        // which carries no body at all.
        let msg = rbac_error_message(
            reqwest::StatusCode::FORBIDDEN,
            "actor does not hold invoke tool:y",
        );
        assert!(msg.contains("actor does not hold invoke tool:y"), "{msg}");
    }

    #[test]
    fn rbac_error_message_403_with_no_body_is_the_generic_missing_grant_message() {
        let msg = rbac_error_message(reqwest::StatusCode::FORBIDDEN, "");
        assert_eq!(
            msg,
            "not authorized: this account lacks the required admin grant"
        );
    }

    #[test]
    fn rbac_error_message_409_surfaces_the_response_body_when_present() {
        let msg = rbac_error_message(reqwest::StatusCode::CONFLICT, "binding already exists");
        assert!(msg.contains("binding already exists"), "{msg}");
    }

    #[test]
    fn user_create_has_no_argv_password_flag_only_password_stdin() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "user",
            "create",
            "--username",
            "alice",
            "--token",
            "t",
        ])
        .is_ok());

        // The property under test: no `--password` flag exists on this
        // subcommand at all -- a password arrives only via stdin, matching
        // `kubeclaw-store seed`'s posture. This must be a parse error, not
        // merely ignored.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "user",
            "create",
            "--username",
            "alice",
            "--password",
            "hunter2",
            "--token",
            "t",
        ])
        .is_err());
    }

    #[test]
    fn user_create_requires_a_username_and_a_token() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "user",
            "create",
            "--username",
            "alice",
            "--token",
            "t",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "user",
            "create",
            "--token",
            "t",
        ])
        .is_err());
    }

    #[test]
    fn channel_instance_put_and_rotate_accept_credential_out() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "channel-instance",
            "put",
            "--file",
            "instance.json",
            "--token",
            "t",
            "--credential-out",
            "/tmp/cred",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "channel-instance",
            "rotate-credential",
            "inst-a",
            "--token",
            "t",
            "--credential-out",
            "/tmp/cred",
        ])
        .is_ok());
    }

    #[test]
    fn binding_create_requires_role_subject_kind_subject_and_a_token() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "binding",
            "create",
            "--role",
            "r",
            "--subject-kind",
            "user",
            "--subject",
            "s",
            "--token",
            "t",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "binding",
            "create",
            "--role",
            "r",
            "--token",
            "t",
        ])
        .is_err());
    }

    /// The clap-level half of "exactly one subject" (S3-T1): `set` requires
    /// exactly one of `--user`/`--channel-instance`, mirroring
    /// `login_requires_exactly_one_password_source`'s three-case shape.
    #[test]
    fn quota_set_requires_exactly_one_of_user_or_channel_instance() {
        // Neither: parse error.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "quota",
            "set",
            "--kind",
            "llm_turn",
            "--capacity",
            "10",
            "--refill-per-second",
            "1",
            "--token",
            "t",
        ])
        .is_err());

        // Both: parse error.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "quota",
            "set",
            "--user",
            "alice",
            "--channel-instance",
            "http-1",
            "--kind",
            "llm_turn",
            "--capacity",
            "10",
            "--refill-per-second",
            "1",
            "--token",
            "t",
        ])
        .is_err());

        // Exactly one: parses.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "quota",
            "set",
            "--user",
            "alice",
            "--kind",
            "llm_turn",
            "--capacity",
            "10",
            "--refill-per-second",
            "1",
            "--token",
            "t",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "quota",
            "set",
            "--channel-instance",
            "http-1",
            "--kind",
            "llm_turn",
            "--capacity",
            "10",
            "--refill-per-second",
            "1",
            "--token",
            "t",
        ])
        .is_ok());
    }

    /// Same clap group, exercised through `delete` -- `capacity`/
    /// `refill-per-second` are not delete's flags at all, so this also pins
    /// that `delete` needs only `subject`+`kind`+`token`.
    #[test]
    fn quota_delete_requires_exactly_one_of_user_or_channel_instance() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "quota",
            "delete",
            "--kind",
            "llm_turn",
            "--token",
            "t",
        ])
        .is_err());

        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "quota",
            "delete",
            "--user",
            "anonymous",
            "--kind",
            "llm_turn",
            "--token",
            "t",
        ])
        .is_ok());
    }

    /// `quota_subject_request` is the one place the CLI's two `Option<
    /// String>` flags become the server's wire shape -- pins that both keys
    /// are always present (one `Some`, one `null`), never omitted, and that
    /// `kind`/`capacity`/`refill_per_second` are included only when given
    /// (the `delete` call site passes `None` for the latter two).
    #[test]
    fn quota_subject_request_carries_both_subject_keys_and_only_the_given_optional_fields() {
        let user_subject = QuotaSubjectArg {
            user: Some("alice".to_string()),
            channel_instance: None,
        };
        let set_body =
            quota_subject_request(&user_subject, Some("llm_turn"), Some(10.0), Some(1.0));
        assert_eq!(
            set_body,
            serde_json::json!({
                "subject": {"user": "alice", "channel_instance": null},
                "kind": "llm_turn",
                "capacity": 10.0,
                "refill_per_second": 1.0,
            })
        );

        let channel_subject = QuotaSubjectArg {
            user: None,
            channel_instance: Some("http-1".to_string()),
        };
        let delete_body = quota_subject_request(&channel_subject, Some("llm_turn"), None, None);
        assert_eq!(
            delete_body,
            serde_json::json!({
                "subject": {"user": null, "channel_instance": "http-1"},
                "kind": "llm_turn",
            })
        );
    }

    #[test]
    fn conversation_ls_rm_set_owner_and_user_erase_parse() {
        let id = "3f2c1d0e-0000-0000-0000-000000000000";
        let ok = |a: &[&str]| {
            let mut full = vec!["kubeclaw-admin", "--url", "http://x"];
            full.extend(a);
            Cli::try_parse_from(full).is_ok()
        };
        let c = Cli::try_parse_from([
            "kubeclaw-admin", "--url", "http://x", "conversation", "ls", "--unowned", "--channel-instance",
            "web", "--limit", "5", "--token", "t",
        ])
        .unwrap();
        assert!(matches!(c.command, Command::Conversation(_)));
        assert_eq!(c.limit, Some(5));
        assert!(!ok(&["conversation", "ls", "--unowned", "--user", "alice", "--token", "t"]));
        assert!(ok(&["conversation", "rm", id, "--token", "t"]));
        assert!(ok(&["conversation", "set-owner", id, "alice", "--token", "t"]));
        assert!(ok(&["user", "erase", "alice", "--token", "t"]));
        assert!(!ok(&["conversation", "set-owner", id, "--token", "t"]));
    }

    #[test]
    fn conversation_ls_query_encodes_unowned_as_unowned_true() {
        assert_eq!(
            conversation_ls_query(Some("web"), None, true, None, Some(5)),
            "channel_instance=web&unowned=true&limit=5"
        );
        assert_eq!(
            conversation_ls_query(None, Some("alice"), false, Some("r e"), None),
            "user=alice&ref=r%20e"
        );
    }

    #[test]
    fn every_formatter_prefixes_a_404_and_appends_its_code() {
        use reqwest::StatusCode as S;
        let b = r#"{"code":"not_found","message":"gone"}"#;
        let want = "not found: gone (not_found)";
        assert_eq!(registry_error_message(S::NOT_FOUND, b), want);
        assert_eq!(secret_error_message(S::NOT_FOUND, b), want);
        assert_eq!(link_identity_error_message(S::NOT_FOUND, b), want);
        assert_eq!(unlink_identity_error_message(S::NOT_FOUND, b), want);
        assert_eq!(authenticated_error_message(S::NOT_FOUND, b), want);
        assert_eq!(rbac_error_message(S::NOT_FOUND, b), want);
    }

    #[test]
    fn conversation_get_parses_and_a_404_names_the_code() {
        use clap::Parser;
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "conversation",
            "get",
            "11111111-1111-1111-1111-111111111111",
            "--token",
            "t",
        ])
        .is_ok());
        assert_eq!(
            rbac_error_message(
                reqwest::StatusCode::NOT_FOUND,
                r#"{"code":"not_found","message":"no conversation `x`"}"#
            ),
            "not found: no conversation `x` (not_found)"
        );
    }

    #[test]
    fn a_409_shows_its_code_and_a_codeless_error_is_unchanged() {
        assert_eq!(
            rbac_error_message(
                reqwest::StatusCode::CONFLICT,
                r#"{"code":"cannot_erase_self","message":"cannot erase your own account"}"#
            ),
            "conflict: cannot erase your own account (cannot_erase_self)"
        );
        assert_eq!(
            rbac_error_message(reqwest::StatusCode::CONFLICT, r#"{"message":"m"}"#),
            "conflict: m"
        );
    }

    #[test]
    fn conversation_rows_render_dash_for_a_missing_owner() {
        let items = serde_json::json!([{"id":"i","channel_instance":"web","ref":"r","user":null,"created_at":"t"}]);
        assert_eq!(render_conversation_rows(&items), "i\tweb\tr\t-\tt");
    }

    #[test]
    fn conversation_rows_mark_a_held_conversation() {
        let items = serde_json::json!([{"id":"i","channel_instance":"web","ref":"r","user":null,"created_at":"t","retention_hold":true},
                                       {"id":"j","channel_instance":"web","ref":"r","user":null,"created_at":"t","retention_hold":false}]);
        assert_eq!(render_conversation_rows(&items), "i\tweb\tr\t-\tt\theld\nj\tweb\tr\t-\tt");
    }

    #[test]
    fn conversation_hold_unhold_and_retention_conversations_parse() {
        let id = "0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11";
        let ok = |a: &[&str]| {
            let mut v = vec!["kubeclaw-admin", "--url", "http://x"];
            v.extend(a);
            v.extend(["--token", "t"]);
            Cli::try_parse_from(v).is_ok()
        };
        assert!(ok(&["conversation", "hold", id]) && ok(&["conversation", "unhold", id]));
        assert!(!ok(&["conversation", "hold"]));
        assert!(ok(&["retention", "conversations"]));
        assert!(ok(&["retention", "conversations", "--days", "30", "--channel-instance", "web"]));
        assert!(!ok(&["retention", "conversations", "--days", "abc"]));
        assert!(!ok(&["retention", "conversations", "--days", "-1"]));
        assert!(!ok(&["retention"]));
    }

    #[test]
    fn conversation_rows_strip_control_characters_from_adapter_text() {
        let items = serde_json::json!([{"id":"i","channel_instance":"web","ref":"a\tb\nc\u{1b}[31mx","user":{"id":"u","username":"o\r","integration":false},"created_at":"t"}]);
        let out = render_conversation_rows(&items);
        assert_eq!(out, "i\tweb\tabc[31mx\to\tt");
        assert_eq!(out.lines().count(), 1);
        assert!(!out.contains('\u{1b}'));
    }

    #[test]
    fn task_list_get_and_cancel_parse() {
        let id = "0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11";
        for args in [
            vec!["task", "list", "--token", "t"],
            vec![
                "task", "list", "--user", "alice", "--status", "running", "--limit", "5",
                "--token", "t",
            ],
            vec!["task", "get", id, "--token", "t"],
            vec!["task", "cancel", id, "--token", "t"],
        ] {
            let mut full = vec!["kubeclaw-admin", "--url", "http://x"];
            full.extend(args.clone());
            assert!(Cli::try_parse_from(full).is_ok(), "{args:?}");
        }
        // A non-UUID id and a missing id are refused client-side (positive controls above).
        for args in [
            vec!["task", "cancel", "nope", "--token", "t"],
            vec!["task", "get", "--token", "t"],
            vec!["task", "cancel", "--token", "t"],
        ] {
            let mut full = vec!["kubeclaw-admin", "--url", "http://x"];
            full.extend(args.clone());
            assert!(Cli::try_parse_from(full).is_err(), "{args:?}");
        }
    }

    #[test]
    fn service_token_output_distinguishes_a_token_from_the_workload_rotate_notice() {
        assert_eq!(
            service_token_output("docs", &serde_json::json!({"token": "abc"})).unwrap(),
            ServiceTokenOutput::Token("abc".into())
        );
        assert_eq!(
            service_token_output("docs", &serde_json::json!({"rotated": true, "epoch": 4}))
                .unwrap(),
            ServiceTokenOutput::Notice(
                "rotated svc:docs to epoch 4; the workload re-exchanges for a fresh token".into()
            )
        );
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"rotated": true}),
            serde_json::json!({"rotated": false, "epoch": 1}),
            serde_json::json!({"token": 5}),
        ] {
            assert!(service_token_output("docs", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn secret_set_takes_the_value_only_from_stdin_or_a_file_never_argv() {
        // Exactly one source.
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "set",
            "acme-key",
            "--from-stdin",
            "--token",
            "t",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "set",
            "acme-key",
            "--from-file",
            "/tmp/v",
            "--token",
            "t",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "set",
            "acme-key",
            "--token",
            "t",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "set",
            "acme-key",
            "--from-stdin",
            "--from-file",
            "/tmp/v",
            "--token",
            "t",
        ])
        .is_err());
        // There is no way to put the value in argv.
        for flag in ["--value", "--secret", "--password"] {
            assert!(
                Cli::try_parse_from([
                    "kubeclaw-admin",
                    "--url",
                    "http://x",
                    "secret",
                    "set",
                    "acme-key",
                    flag,
                    "sk-1",
                    "--token",
                    "t",
                ])
                .is_err(),
                "{flag}"
            );
        }
    }

    #[test]
    fn read_bounded_stops_at_the_cap_on_an_endless_source() {
        // `repeat` never ends: reading it unbounded would hang or exhaust memory.
        let err = read_bounded(std::io::repeat(b'a')).unwrap_err();
        assert!(err.to_string().contains("longer than 8192 bytes"), "{err}");
        // Exactly the limit, with and without the trailing CRLF, is accepted.
        let mut at_limit = vec![b'a'; MAX_SECRET_VALUE_BYTES];
        assert!(read_bounded(&at_limit[..]).is_ok());
        at_limit.extend_from_slice(b"\r\n");
        assert!(read_bounded(&at_limit[..]).is_ok());
        at_limit.push(b'x');
        assert!(read_bounded(&at_limit[..]).is_err());
    }

    #[test]
    fn secret_register_rm_and_ls_parse() {
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "register",
            "db",
            "--ref",
            "k8s:a#b",
            "--token",
            "t",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "register",
            "db",
            "--token",
            "t",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "rm",
            "db",
            "--token",
            "t"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "secret",
            "ls",
            "--token",
            "t"
        ])
        .is_ok());
    }

    #[test]
    fn secret_value_trims_exactly_one_trailing_newline_and_keeps_inner_whitespace() {
        assert_eq!(secret_value_from("abc\n").unwrap().as_str(), "abc");
        assert_eq!(secret_value_from("abc\r\n").unwrap().as_str(), "abc");
        assert_eq!(secret_value_from("abc\n\n").unwrap().as_str(), "abc\n");
        assert_eq!(
            secret_value_from("-----BEGIN-----\nline\n-----END-----\n")
                .unwrap()
                .as_str(),
            "-----BEGIN-----\nline\n-----END-----"
        );
        assert_eq!(secret_value_from(" a b ").unwrap().as_str(), " a b ");
        assert!(secret_value_from("").is_err());
        assert!(secret_value_from("\n").is_err());
        assert!(secret_value_from(&"a".repeat(8193)).is_err());
        assert!(secret_value_from(&"a".repeat(8192)).is_ok());
    }

    #[test]
    fn secret_error_messages_name_the_cause_and_never_echo_a_body_verbatim() {
        let ro = secret_error_message(reqwest::StatusCode::CONFLICT, "backend_read_only");
        assert!(ro.contains("read-only"), "{ro}");
        assert!(ro.contains("register"), "{ro}");
        let down = secret_error_message(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            "secret_store_unavailable",
        );
        assert!(down.contains("unavailable"), "{down}");
        // Anything else falls through to the shared mapping.
        assert_eq!(
            secret_error_message(reqwest::StatusCode::NOT_FOUND, ""),
            rbac_error_message(reqwest::StatusCode::NOT_FOUND, "")
        );
    }

    #[test]
    fn service_add_needs_exactly_one_of_secret_or_per_user() {
        let base = [
            "kubeclaw-admin",
            "--url",
            "http://x",
            "service",
            "add",
            "acme",
            "--url",
            "https://a.acme.test",
            "--auth",
            "bearer",
            "--token",
            "t",
        ];
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--secret", "k"])).is_ok());
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--per-user"])).is_ok());
        assert!(Cli::try_parse_from(base).is_err());
        assert!(
            Cli::try_parse_from(base.iter().copied().chain(["--secret", "k", "--per-user"]))
                .is_err()
        );
    }

    #[test]
    fn service_ls_rm_and_transitions_parse() {
        let id = "6f1c0e52-0000-4000-8000-000000000001";
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "service",
            "ls",
            "--user",
            "alice",
            "--status",
            "pending",
            "--token",
            "t"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "kubeclaw-admin",
            "--url",
            "http://x",
            "service",
            "ls",
            "--operator",
            "--token",
            "t"
        ])
        .is_ok());
        for verb in ["rm", "approve", "reject", "disable"] {
            assert!(
                Cli::try_parse_from([
                    "kubeclaw-admin",
                    "--url",
                    "http://x",
                    "service",
                    verb,
                    id,
                    "--token",
                    "t"
                ])
                .is_ok(),
                "{verb}"
            );
            assert!(
                Cli::try_parse_from([
                    "kubeclaw-admin",
                    "--url",
                    "http://x",
                    "service",
                    verb,
                    "not-a-uuid",
                    "--token",
                    "t"
                ])
                .is_err(),
                "{verb}"
            );
        }
    }

    #[test]
    fn service_add_request_omits_the_secret_key_for_a_template() {
        let shared = service_add_request("acme", "https://a.acme.test", "bearer", Some("k"), false);
        assert_eq!(
            shared,
            serde_json::json!({ "name": "acme", "url": "https://a.acme.test", "auth": "bearer", "secret": "k", "per_user": false })
        );
        let tmpl =
            service_add_request("crm", "https://c.acme.test", "header:X-Api-Key", None, true);
        assert_eq!(
            tmpl,
            serde_json::json!({ "name": "crm", "url": "https://c.acme.test", "auth": "header:X-Api-Key", "per_user": true })
        );
    }
    #[test]
    fn volume_errors_show_the_field_the_conflict_and_the_name() {
        use reqwest::StatusCode as S;
        let body = r#"{"code":"invalid_volume","message":"size_mib 5 must be between 64 and 10240","field":"size_mib"}"#;
        assert_eq!(volume_error_message(S::BAD_REQUEST, body, Some("v")), "volume rejected: size_mib: size_mib 5 must be between 64 and 10240");
        let body = r#"{"code":"volume_in_use","message":"the class is named by tool:t"}"#;
        assert_eq!(volume_error_message(S::CONFLICT, body, Some("v")), "conflict: the class is named by tool:t");
        assert_eq!(volume_error_message(S::NOT_FOUND, "", Some("v")), "not found: no volume class named `v`");
        let body = r#"{"code":"volumes_unavailable","message":"try later"}"#;
        assert_eq!(volume_error_message(S::SERVICE_UNAVAILABLE, body, None), "unavailable: try later");
    }

    #[test]
    fn sandbox_errors_show_the_field_and_the_name() {
        use reqwest::StatusCode as S;
        let body = r#"{"code":"invalid_sandbox","message":"limits.cpu \"99\" exceeds the maximum of 64 cores","field":"limits.cpu"}"#;
        assert_eq!(
            sandbox_error_message(S::BAD_REQUEST, body, Some("box")),
            "sandbox rejected: limits.cpu: limits.cpu \"99\" exceeds the maximum of 64 cores"
        );
        assert_eq!(sandbox_error_message(S::NOT_FOUND, "", Some("box")), "not found: no sandbox named `box`");
        assert!(sandbox_error_message(S::BAD_REQUEST, "oops", Some("box")).starts_with("manifest rejected"));
    }

    #[test]
    fn server_error_prints_the_json_message_and_ignores_other_shapes() {
        use reqwest::StatusCode as S;
        let body = r#"{"code":"not_found","message":"no role named `ops`"}"#;
        assert_eq!(
            server_error(S::NOT_FOUND, body).unwrap(),
            "not found: no role named `ops` (not_found)"
        );
        assert_eq!(
            rbac_error_message(S::NOT_FOUND, body),
            "not found: no role named `ops` (not_found)",
            "the server's message replaces the CLI's generic text"
        );
        let bad = r#"{"code":"invalid_verb","message":"\"x\" is not a valid verb"}"#;
        assert_eq!(
            rbac_error_message(S::BAD_REQUEST, bad),
            "rejected: \"x\" is not a valid verb (invalid_verb)"
        );
        assert_eq!(
            registry_error_message(S::BAD_REQUEST, bad),
            "manifest rejected: \"x\" is not a valid verb (invalid_verb)"
        );
        assert_eq!(
            rbac_error_message(S::CONFLICT, r#"{"code":"c","message":"taken"}"#),
            "conflict: taken (c)"
        );
        let forbidden = r#"{"code":"forbidden","message":"requires `admin:roles`","required_permission":"admin:roles"}"#;
        assert_eq!(
            authenticated_error_message(S::FORBIDDEN, forbidden),
            "not authorized: requires `admin:roles` (forbidden)"
        );
        assert_eq!(
            rbac_error_message(S::FORBIDDEN, forbidden),
            "not authorized: requires `admin:roles` (forbidden)"
        );
        // 401 keeps the CLI's own re-login hint; non-JSON bodies fall through to the old text.
        assert_eq!(server_error(S::UNAUTHORIZED, body), None);
        assert_eq!(server_error(S::NOT_FOUND, "plain text"), None);
        assert_eq!(rbac_error_message(S::NOT_FOUND, ""), "not found");
        // Control characters never reach the terminal.
        let hostile = "{\"message\":\"bad\\u001b[2Jthing\"}";
        assert_eq!(
            server_error(S::BAD_REQUEST, hostile).unwrap(),
            "bad[2Jthing"
        );
    }

    #[test]
    fn sanitize_terminal_replaces_controls_bidi_and_ansi_with_question_marks() {
        assert_eq!(sanitize_terminal("plain text é"), "plain text é");
        assert_eq!(sanitize_terminal("a\u{1b}[31mred\u{1b}[0m"), "a?[31mred?[0m", "ESC is replaced, so no escape sequence survives");
        assert_eq!(sanitize_terminal("x\u{0}\u{7}\u{8}\r\n\ty"), "x??????y");
        assert_eq!(sanitize_terminal("c1\u{85}\u{9b}"), "c1??", "C1 controls, including CSI");
        assert_eq!(sanitize_terminal("\u{7f}"), "?");
        assert_eq!(
            sanitize_terminal("a\u{202e}b\u{2066}c\u{2069}d\u{200e}\u{200f}e\u{2028}\u{2029}"),
            "a?b?c?d??e??",
            "bidi controls and line separators"
        );
        assert_eq!(sanitize_terminal("a\u{61c}b\u{200b}c\u{200d}d\u{2060}e\u{feff}f"), "a?b?c?d?e?f", "Arabic letter mark, zero-width, word joiner, BOM");
    }

    #[test]
    fn render_tools_table_prints_full_sha256_sanitised_cells_and_the_header_facts() {
        let sha = "ab".repeat(32);
        let body = serde_json::json!({
            "checked_at": "2026-11-09T10:00:30Z", "changed_at": "2026-11-09T09:12:00Z", "partial": true,
            "tools": [
                {"name": "echo", "sha256": sha, "status": "admitted", "reason": null, "description": "Echo\u{1b}[31m the text."},
                {"name": "ev\u{202e}il", "sha256": sha, "status": "dropped", "reason": "not_allowed", "description": "x".repeat(300)}
            ]
        });
        let out = render_tools_table(&body);
        assert!(out.contains("checked_at: 2026-11-09T10:00:30Z") && out.contains("changed_at: 2026-11-09T09:12:00Z"), "{out}");
        assert!(out.contains("partial: true"), "{out}");
        assert!(out.contains(&sha), "the full sha256 is printed so it can be pasted into pins: {out}");
        assert!(out.contains("Echo?[31m the text."), "{out}");
        assert!(out.contains("ev?il") && !out.contains('\u{202e}') && !out.contains('\u{1b}'), "{out}");
        assert!(out.contains("not_allowed") && out.contains("admitted"), "{out}");
        assert!(!out.contains(&"x".repeat(300)), "long descriptions are cut for display: {out}");
        let empty = render_tools_table(&serde_json::json!({"checked_at": null, "changed_at": null, "partial": false, "tools": []}));
        assert!(empty.contains("checked_at: -") && empty.contains("(no tools recorded"), "{empty}");
    }

    #[test]
    fn the_tools_subcommand_is_capability_only_and_parses_a_positional_name() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "registry", "tools", "capability-echo", "--token", "T"]).expect("parses");
        match cli.command {
            Command::Registry(RegistryArgs { action: RegistryAction::Tools(a) }) => assert_eq!(a.name, "capability-echo"),
            _ => panic!("expected registry tools"),
        }
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "registry", "tools", "--token", "T"]).is_err(), "the name is required");
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut v = vec!["kubeclaw-admin", "--url", "http://x"];
        v.extend_from_slice(args);
        v.extend_from_slice(&["--token", "t"]);
        Cli::try_parse_from(v)
    }

    #[test]
    fn openapi_parses_with_and_without_a_server() {
        assert!(Cli::try_parse_from(["kubeclaw-admin", "openapi", "--offline"]).is_ok());
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "openapi", "--token", "t"]).is_ok());
        assert!(Cli::try_parse_from(["kubeclaw-admin", "openapi", "--bogus"]).is_err());
    }

    #[test]
    fn usage_subcommands_parse() {
        for args in [
            &["usage", "report"][..],
            &[
                "usage",
                "report",
                "--group-by",
                "channel-instance",
                "--from-date",
                "2026-12-01",
                "--to-date",
                "2026-12-02",
                "--json",
            ],
            &[
                "usage",
                "report",
                "--user",
                "u",
                "--group",
                "g",
                "--channel-instance",
                "c",
                "--model",
                "m",
                "--source",
                "turn",
            ],
            &["usage", "calls", "--limit", "5", "--source", "gateway"],
            &[
                "usage", "budget", "set", "--group", "eng", "--metric", "cost-usd", "--period",
                "month", "--max", "25.50",
            ],
            &[
                "usage", "budget", "set", "--user", "alice", "--metric", "tokens", "--period",
                "day", "--max", "100000",
            ],
            &["usage", "budget", "list", "--json"],
            &[
                "usage",
                "budget",
                "show",
                "--channel-instance",
                "c1",
                "--metric",
                "tokens",
                "--period",
                "day",
            ],
            &[
                "usage", "budget", "remove", "--user", "svc:docs", "--metric", "tokens",
                "--period", "month",
            ],
        ] {
            assert!(parse(args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn usage_subcommands_reject_bad_shapes() {
        for args in [
            &[
                "usage", "budget", "set", "--metric", "tokens", "--period", "day", "--max", "1",
            ][..],
            &[
                "usage", "budget", "set", "--user", "a", "--group", "g", "--metric", "tokens",
                "--period", "day", "--max", "1",
            ],
            &[
                "usage", "budget", "set", "--user", "a", "--metric", "bytes", "--period", "day",
                "--max", "1",
            ],
            &[
                "usage", "budget", "set", "--user", "a", "--metric", "tokens", "--period", "week",
                "--max", "1",
            ],
            &["usage", "report", "--group-by", "channel_instance"],
            &[
                "usage", "budget", "remove", "--user", "a", "--metric", "tokens",
            ],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn usage_budget_body_carries_an_integer_or_a_decimal_string() {
        let subject = UsageSubjectArg {
            user: None,
            group: Some("eng".into()),
            channel_instance: None,
        };
        let b =
            usage_budget_body(&subject, UsageMetric::CostUsd, UsagePeriod::Month, "25.50").unwrap();
        assert_eq!(
            b,
            serde_json::json!({"subject": {"group": "eng"}, "metric": "cost_usd", "period": "month", "limit": "25.50"})
        );
        let b = usage_budget_body(&subject, UsageMetric::Tokens, UsagePeriod::Day, "1000").unwrap();
        assert_eq!(b["limit"], serde_json::json!(1000));
        assert!(usage_budget_body(&subject, UsageMetric::Tokens, UsagePeriod::Day, "1.5").is_err());
    }

    #[test]
    fn usage_budget_url_segments_are_percent_encoded() {
        let subject = UsageSubjectArg {
            user: Some("svc:docs".into()),
            group: None,
            channel_instance: None,
        };
        let (kind, name) = usage_subject(&subject);
        let url = admin_url(
            "http://h:1",
            &["usage", "budgets", kind, &name, "tokens", "day"],
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "http://h:1/admin/usage/budgets/user/svc:docs/tokens/day"
        );
        let (_, evil) = usage_subject(&UsageSubjectArg {
            user: Some("a/b".into()),
            group: None,
            channel_instance: None,
        });
        let url = admin_url(
            "http://h:1",
            &["usage", "budgets", "user", &evil, "tokens", "day"],
        )
        .unwrap();
        assert!(url.as_str().ends_with("/user/a%2Fb/tokens/day"), "{url}");
    }

    #[test]
    fn usage_tables_show_names_and_clean_control_characters() {
        let budget = serde_json::json!({
            "subject": {"group": "en\u{1b}g"}, "metric": "cost_usd", "period": "month",
            "limit": "25.50", "spent": "1.20", "unpriced_calls": 3, "resets_at": "2027-01-01T00:00:00Z"
        });
        let out = render_usage_budgets(&[budget]);
        assert!(out.starts_with("SUBJECT"), "{out}");
        assert!(out.contains("group eng"), "{out}");
        assert!(
            out.contains("$1.20") && out.contains("$25.50") && out.contains("2027-01-01T00:00:00Z"),
            "{out}"
        );
        assert!(!out.contains('\u{1b}'));
        let report = serde_json::json!({"from_date": "2026-12-01", "to_date": "2026-12-02", "group_by": "user", "rows": [
            {"key": "alice", "tokens": 10, "input_tokens": 4, "cache_creation_tokens": 1, "cache_read_tokens": 7,
             "output_tokens": 5, "cost_usd": "0.01", "calls": 2, "unpriced_calls": 0}]});
        let out = render_usage_report(&report);
        assert!(out.starts_with("2026-12-01 to 2026-12-02\nUSER"), "{out}");
        assert!(out.contains("alice") && out.contains("$0.01"), "{out}");
    }
    #[test]
    fn audit_export_and_volume_orphans_parse() {
        let base = ["kubeclaw-admin", "--url", "http://x"];
        let parse = |tail: &[&str]| {
            let mut a = base.to_vec();
            a.extend(tail);
            Cli::try_parse_from(a).is_ok()
        };
        assert!(parse(&["audit", "export", "--token", "t"]));
        assert!(parse(&[
            "audit", "export", "--user", "u", "--verdict", "deny", "--resource", "tool:x", "--since", "2026-01-01T00:00:00Z",
            "--until", "2026-02-01T00:00:00Z", "--after-id", "42", "--token", "t"
        ]));
        assert!(!parse(&["audit", "export", "--after-id", "x", "--token", "t"]));
        assert!(parse(&["audit", "authz", "--until", "2026-02-01T00:00:00Z", "--token", "t"]));
        assert!(parse(&["egress-events", "list", "--user", "u", "--turn", "t", "--tool", "x", "--reason", "deny_list", "--source", "broker", "--since", "2026-01-01T00:00:00Z", "--token", "t"]));
        assert!(!parse(&["egress-events", "list", "--bogus", "x", "--token", "t"]));
        assert!(parse(&["volume", "orphans", "list", "--token", "t"]));
        assert!(parse(&["volume", "orphans", "release", "--expected-orphans", "3", "--token", "t"]));
        assert!(parse(&["volume", "orphans", "release", "--expected", "0", "--token", "t"]));
        assert!(!parse(&["volume", "orphans", "release", "--token", "t"]));
        assert!(!parse(&["volume", "orphans", "release", "--expected-orphans", "-1", "--token", "t"]));
    }

    #[test]
    fn export_tally_counts_rows_across_chunk_boundaries_and_detects_a_cut_row() {
        let mut t = ExportTally::default();
        t.feed(b"{\"id\":1}\n{\"id\"");
        assert!(!t.is_complete());
        t.feed(b":2}\n{\"id\":7}\n");
        assert!(t.is_complete());
        assert_eq!(t.summary(), "exported 3 rows, last id 7");
        assert_eq!(ExportTally::default().summary(), "exported 0 rows, last id -");
        let mut cut = ExportTally::default();
        cut.feed(b"{\"id\":1}\n{\"id\":2");
        assert!(!cut.is_complete());
    }

    // ---- `run` (the external agent-run API) ----

    fn parse_run(args: &[&str]) -> RunAction {
        let mut argv = vec!["kubeclaw-admin", "--url", "http://x", "run"];
        argv.extend_from_slice(args);
        argv.extend_from_slice(&["--token", "t"]);
        match Cli::try_parse_from(argv).expect("parses").command {
            Command::Run(RunArgs { action }) => action,
            _ => panic!("not the run command"),
        }
    }

    const ID: &str = "6f1c1a52-3b0e-4a41-9d0a-0c5f4d2a9b11";

    #[test]
    fn run_start_parses_every_flag() {
        let RunAction::Start { profile, task, task_file, deadline_secs, approvals, idempotency_key, wait, token } = parse_run(&[
            "start", "--profile", "general", "--task", "find it", "--deadline-secs", "600", "--approvals",
            "--idempotency-key", "k-1", "--wait", "25",
        ]) else {
            panic!("not start");
        };
        assert_eq!((profile.as_str(), task.as_deref(), task_file), ("general", Some("find it"), None));
        assert_eq!((deadline_secs, approvals, idempotency_key.as_deref(), wait), (Some(600), true, Some("k-1"), Some(25)));
        assert_eq!(token.token, "t");
        let RunAction::Start { task, task_file, approvals, wait, .. } = parse_run(&["start", "--profile", "p", "--task-file", "-"]) else {
            panic!("not start");
        };
        assert_eq!((task, task_file.as_deref(), approvals, wait), (None, Some("-"), false, None));
    }

    #[test]
    fn run_start_needs_exactly_one_task_source_and_a_wait_of_at_most_25() {
        let try_start = |extra: &[&str]| {
            let mut argv = vec!["kubeclaw-admin", "--url", "http://x", "run", "start", "--profile", "p", "--token", "t"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        assert!(try_start(&[]).is_err(), "no task");
        assert!(try_start(&["--task", "a", "--task-file", "f"]).is_err(), "both");
        assert!(try_start(&["--task", "a", "--wait", "26"]).is_err(), "wait over 25");
        assert!(try_start(&["--task", "a", "--wait", "0"]).is_ok());
    }

    #[test]
    fn run_list_get_wait_cancel_delete_parse() {
        let RunAction::List { status, profile, .. } = parse_run(&["list", "--status", "running", "--profile", "g"]) else {
            panic!("not list");
        };
        assert_eq!((status.as_deref(), profile.as_deref()), (Some("running"), Some("g")));
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "run", "list", "--cursor", "abc", "--token", "t"]).is_err(), "list follows every page itself");
        let cli = Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "run", "list", "--limit", "5", "--token", "t"]).unwrap();
        assert_eq!(cli.limit, Some(5), "the global --limit pages the list");
        let id: uuid::Uuid = ID.parse().unwrap();
        let RunAction::Get { id: got, wait, .. } = parse_run(&["get", ID, "--wait", "7"]) else { panic!("not get") };
        assert_eq!((got, wait), (id, Some(7)));
        let RunAction::Wait { id: got, timeout, .. } = parse_run(&["wait", ID, "--timeout", "90"]) else { panic!("not wait") };
        assert_eq!((got, timeout), (id, Some(90)));
        assert!(matches!(parse_run(&["cancel", ID]), RunAction::Cancel { .. }));
        assert!(matches!(parse_run(&["delete", ID]), RunAction::Delete { .. }));
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "run", "get", "not-a-uuid", "--token", "t"]).is_err());
        assert!(matches!(parse_run(&["events", ID]), RunAction::Events { .. }));
        assert!(matches!(parse_run(&["approval", ID]), RunAction::Approval { .. }));
        assert!(Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "run", "events", "not-a-uuid", "--token", "t"]).is_err());
    }

    #[test]
    fn run_api_key_authenticates_in_place_of_token() {
        let cli = Cli::try_parse_from(["kubeclaw-admin", "--url", "http://x", "run", "get", ID, "--api-key", "kcak_abc"]).unwrap();
        let Command::Run(RunArgs { action: RunAction::Get { token, .. } }) = cli.command else { panic!("not run get") };
        assert_eq!(token.token, "kcak_abc");
    }

    #[test]
    fn the_event_follower_reads_frames_across_chunks_skips_comments_and_stops_at_the_end() {
        let mut buf = SseBuffer::default();
        assert!(buf.push(b": keepalive\n\nid: e-1\nevent: snap").unwrap().is_empty(), "an incomplete frame waits");
        let frames = buf.push(b"shot\ndata: {\"id\":\"r\",\"terminal\":false}\n\nevent: reset\ndata: {\"reason\":\"lagged\"}\r\n\r\n").unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].id.as_deref(), frames[0].event.as_str()), (Some("e-1"), "snapshot"));
        assert_eq!(frames[1].id, None, "a control frame has no id");
        assert_eq!(frame_line(&frames[1]), r#"{"data":{"reason":"lagged"},"event":"reset","id":null}"#);
        assert_eq!(frame_ends(&frames[0]), None);
        let end = |event: &str, data: serde_json::Value| frame_ends(&SseFrame { id: None, event: event.into(), data });
        assert_eq!(end("run.updated", serde_json::json!({"terminal": false})), None);
        assert_eq!(end("run.updated", serde_json::json!({"terminal": true})), Some(true));
        assert_eq!(end("run.deleted", serde_json::json!({})), Some(true));
        assert_eq!(end("session_expired", serde_json::json!({})), Some(false));
        assert_eq!(end("approval.created", serde_json::json!({"terminal": true})), None, "only a run update ends it");
    }

    #[test]
    fn a_multi_byte_character_split_across_chunks_is_not_corrupted_and_a_huge_frame_is_refused() {
        let frame = "event: run.updated\ndata: {\"note\":\"caf\u{e9} \u{1f600}\"}\n\n".as_bytes();
        // Split inside the two-byte e-acute and inside the four-byte emoji.
        let e = frame.iter().position(|b| *b == 0xC3).unwrap();
        let smile = frame.iter().position(|b| *b == 0xF0).unwrap();
        let mut buf = SseBuffer::default();
        let mut got = Vec::new();
        for part in [&frame[..e + 1], &frame[e + 1..smile + 2], &frame[smile + 2..]] {
            got.extend(buf.push(part).unwrap());
        }
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data["note"], "caf\u{e9} \u{1f600}");
        let mut huge = SseBuffer::default();
        let err = huge.push(&vec![b'a'; SSE_FRAME_MAX + 1]).unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
    }

    #[test]
    fn run_and_tool_call_events_and_approval_parse() {
        assert!(matches!(parse_tool_call(&["events", ID]), ToolCallAction::Events { .. }));
        assert!(matches!(parse_tool_call(&["approval", ID]), ToolCallAction::Approval { .. }));
    }

    // ---- `tool-call` (direct tool calls) and tool-call keys ----

    fn parse_tool_call(args: &[&str]) -> ToolCallAction {
        let mut argv = vec!["kubeclaw-admin", "--url", "http://x", "tool-call"];
        argv.extend_from_slice(args);
        argv.extend_from_slice(&["--token", "t"]);
        match Cli::try_parse_from(argv).expect("parses").command {
            Command::ToolCall(ToolCallArgs { action }) => action,
            _ => panic!("not the tool-call command"),
        }
    }

    #[test]
    fn tool_call_commands_parse() {
        let ToolCallAction::Start { tool, arguments, deadline_secs, approvals, idempotency_key, wait, .. } = parse_tool_call(&[
            "start", "--tool", "http_get", "--arguments", r#"{"path":"/get"}"#, "--deadline-secs", "60", "--approvals", "--idempotency-key", "k", "--wait", "25",
        ]) else {
            panic!("not start");
        };
        assert_eq!((tool.as_str(), arguments.as_str(), deadline_secs, approvals), ("http_get", r#"{"path":"/get"}"#, Some(60), true));
        assert_eq!((idempotency_key.as_deref(), wait), (Some("k"), Some(25)));
        let ToolCallAction::Start { arguments, approvals, wait, .. } = parse_tool_call(&["start", "--tool", "t"]) else { panic!("not start") };
        assert_eq!((arguments.as_str(), approvals, wait), ("{}", false, None));
        assert!(matches!(parse_tool_call(&["list", "--status", "waiting"]), ToolCallAction::List { status: Some(s), .. } if s == "waiting"));
        assert!(matches!(parse_tool_call(&["get", ID, "--wait", "5"]), ToolCallAction::Get { wait: Some(5), .. }));
        assert!(matches!(parse_tool_call(&["cancel", ID]), ToolCallAction::Cancel { .. }));
        assert!(matches!(parse_tool_call(&["delete", ID]), ToolCallAction::Delete { .. }));
        let bad = |extra: &[&str]| {
            let mut argv = vec!["kubeclaw-admin", "--url", "http://x", "tool-call", "start", "--token", "t"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv).is_err()
        };
        assert!(bad(&[]), "no tool");
        assert!(bad(&["--tool", "t", "--wait", "26"]), "wait over 25");
        assert!(bad(&["--tool", "t", "--bound-task", "E-1"]), "a bound task needs its capability");
        assert!(bad(&["--tool", "t", "--bound-task-capability", "echo"]), "a capability needs the bound task");
        let ToolCallAction::Start { bound_task_capability, bound_task, .. } =
            parse_tool_call(&["start", "--tool", "t", "--bound-task-capability", "echo", "--bound-task", "E-1"])
        else {
            panic!("not start")
        };
        assert_eq!((bound_task_capability.as_deref(), bound_task.as_deref()), (Some("echo"), Some("E-1")));
    }

    #[test]
    fn tool_call_start_body_takes_an_object_and_omits_absent_options() {
        assert_eq!(tool_call_start_body("t", "{}", None, false, None).unwrap(), serde_json::json!({"tool": "t", "arguments": {}}));
        assert_eq!(
            tool_call_start_body("t", r#"{"a":1}"#, Some(90), true, None).unwrap(),
            serde_json::json!({"tool": "t", "arguments": {"a": 1}, "deadline_secs": 90, "approvals": true})
        );
        assert_eq!(
            tool_call_start_body("t", "{}", None, false, Some(("echo", "Eng-1"))).unwrap(),
            serde_json::json!({"tool": "t", "arguments": {}, "bound_task": {"capability": "echo", "external_id": "Eng-1"}})
        );
        for not_an_object in ["[1]", "\"x\"", "not json"] {
            assert!(tool_call_start_body("t", not_an_object, None, false, None).is_err(), "{not_an_object}");
        }
        assert_eq!(tool_call_get_url("http://x", &ID.parse().unwrap(), 0).unwrap().as_str(), format!("http://x/v1/tool-calls/{ID}"));
        assert_eq!(tool_call_get_url("http://x", &ID.parse().unwrap(), 7).unwrap().as_str(), format!("http://x/v1/tool-calls/{ID}?wait=7"));
    }

    #[test]
    fn api_key_create_takes_repeated_tools_and_never_with_approvals() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["kubeclaw-admin", "--url", "http://x", "api-key", "create", "--username", "u", "--name", "n", "--token", "t"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        let Command::ApiKey(ApiKeyArgs { action: ApiKeyAction::Create { tool, approvals, .. } }) = parse(&["--tool", "a", "--tool", "b"]).unwrap().command else {
            panic!("not api-key create");
        };
        assert_eq!((tool, approvals), (vec!["a".to_string(), "b".to_string()], false));
        assert!(parse(&["--tool", "a", "--approvals"]).is_err(), "a scope and approvals conflict");
        assert!(parse(&[]).is_ok());
    }

    #[test]
    fn run_start_body_omits_absent_options() {
        assert_eq!(run_start_body("general", "do it", None, false), serde_json::json!({"profile": "general", "task": "do it"}));
        assert_eq!(
            run_start_body("general", "do it", Some(300), true),
            serde_json::json!({"profile": "general", "task": "do it", "deadline_secs": 300, "approvals": true})
        );
    }

    #[test]
    fn v1_urls_are_encoded_segments_under_v1() {
        assert_eq!(v1_url("http://x:9002", &["agent-runs"]).unwrap().as_str(), "http://x:9002/v1/agent-runs");
        assert_eq!(
            v1_url("http://x:9002/", &["agent-runs", ID, "cancel"]).unwrap().as_str(),
            format!("http://x:9002/v1/agent-runs/{ID}/cancel")
        );
        assert_eq!(v1_url("http://x", &["agent-runs", "../x"]).unwrap().path(), "/v1/agent-runs/..%2Fx");
        let id: uuid::Uuid = ID.parse().unwrap();
        assert_eq!(run_get_url("http://x", &id, 0).unwrap().as_str(), format!("http://x/v1/agent-runs/{ID}"));
        assert_eq!(run_get_url("http://x", &id, 25).unwrap().as_str(), format!("http://x/v1/agent-runs/{ID}?wait=25"));
    }

    #[test]
    fn run_wait_steps_and_terminal_statuses() {
        assert_eq!(run_wait_step(None), Some(25));
        assert_eq!(run_wait_step(Some(90)), Some(25));
        assert_eq!(run_wait_step(Some(7)), Some(7));
        assert_eq!(run_wait_step(Some(0)), None);
        for s in ["pending", "running", "waiting"] {
            assert!(!run_is_terminal(&serde_json::json!({"status": s, "terminal": false})), "{s}");
        }
        // The flag decides, not the status text: a status this client has never heard of ends the wait when the server says so.
        for s in ["completed", "max_iterations", "context_exhausted", "timed_out", "cancelled", "failed", "a_future_status"] {
            assert!(run_is_terminal(&serde_json::json!({"status": s, "terminal": true})), "{s}");
        }
        // Without the flag every status but the three live ones is final, so a wait never polls forever.
        assert!(run_is_terminal(&serde_json::json!({"status": "completed"})));
        assert!(run_is_terminal(&serde_json::json!({"status": "a_future_status"})));
        for s in ["pending", "running", "waiting"] {
            assert!(!run_is_terminal(&serde_json::json!({"status": s})), "{s}");
        }
    }

    #[test]
    fn run_retries_429_and_5xx_and_transport_errors_only() {
        let http = |code: u16| anyhow::Error::new(RunHttpError { status: reqwest::StatusCode::from_u16(code).unwrap(), message: "m".into() });
        for code in [429, 500, 502, 503, 504] {
            assert!(run_error_is_retryable(&http(code)), "{code}");
        }
        for code in [400, 401, 403, 404, 409] {
            assert!(!run_error_is_retryable(&http(code)), "{code}");
        }
        assert!(!run_error_is_retryable(&anyhow::anyhow!("a parse error")));
        assert_eq!(http(429).to_string(), "m", "the message is the server's");
    }

    #[test]
    fn run_retry_stops_at_the_overall_deadline() {
        let now = std::time::Instant::now();
        assert!(!run_retry_past(None, 7));
        assert!(!run_retry_past(Some(now + std::time::Duration::from_secs(60)), 0));
        assert!(run_retry_past(Some(now + std::time::Duration::from_millis(100)), 0), "the 500 ms pause would pass it");
        assert!(run_retry_past(Some(now), 0));
    }

    #[tokio::test]
    async fn run_transport_errors_retry_connect_but_not_builder_errors() {
        // A refused connection is retryable; an invalid method/URL builder error is not.
        let client = reqwest::Client::new();
        let refused = client.get("http://127.0.0.1:1/").send().await.unwrap_err();
        assert!(run_transport_error_is_retryable(&refused), "{refused}");
        let builder = client.get("http://127.0.0.1:1/").header("bad\nname", "v").send().await.unwrap_err();
        assert!(builder.is_builder() && !run_transport_error_is_retryable(&builder), "{builder}");
    }

    #[test]
    fn run_retry_pause_doubles_to_a_ceiling() {
        let ms: Vec<u128> = (0..8).map(|a| run_retry_pause(a).as_millis()).collect();
        assert_eq!(ms, vec![500, 1000, 2000, 4000, 5000, 5000, 5000, 5000]);
    }

    #[test]
    fn run_task_text_takes_one_source_and_drops_one_trailing_newline() {
        assert_eq!(run_task_text(Some("a\n".into()), None).unwrap(), "a\n", "--task is verbatim");
        let path = std::env::temp_dir().join(format!("kc-run-task-{}.txt", std::process::id()));
        std::fs::write(&path, "from a file\n").unwrap();
        assert_eq!(run_task_text(None, Some(path.to_string_lossy().into_owned())).unwrap(), "from a file");
        std::fs::remove_file(&path).unwrap();
        assert!(run_task_text(None, Some("/nonexistent/kc-task".into())).is_err());
        assert!(run_task_text(None, None).is_err());
    }

    #[test]
    fn access_grant_create_parses_scopes_and_builds_the_body() {
        let cli = parse(&["access-grant", "create", "--delegate", "a", "--target", "b", "--scope", "usage_read", "--scope", "activity", "--reason", "r", "--ttl-hours", "2"]).unwrap();
        let Command::AccessGrant(AccessGrantArgs { action: AccessGrantAction::Create { scope, ttl_hours, expires, .. } }) = cli.command else { panic!() };
        assert_eq!((scope.clone(), ttl_hours, expires), (vec!["usage_read".to_string(), "activity".to_string()], Some(2), None));
        let now: chrono::DateTime<chrono::Utc> = "2026-12-05T10:00:00Z".parse().unwrap();
        let b = access_grant_create_body("a", "b", &scope, "r", None, Some(2), now).unwrap();
        assert_eq!(b, serde_json::json!({"delegate": "a", "target": "b", "scopes": ["usage_read", "activity"], "reason": "r", "expires_at": "2026-12-05T12:00:00Z"}));
        let b = access_grant_create_body("a", "b", &scope, "r", Some("2027-01-01T00:00:00+01:00"), None, now).unwrap();
        assert_eq!(b["expires_at"], "2026-12-31T23:00:00Z");
        assert!(access_grant_create_body("a", "b", &scope, "r", None, None, now).unwrap().get("expires_at").is_none());
        assert!(access_grant_create_body("a", "b", &scope, "r", Some("tomorrow"), None, now).is_err());
        assert!(access_grant_create_body("a", "b", &scope, "r", None, Some(u64::MAX), now).is_err());
    }

    #[test]
    fn access_grant_flags_are_required_and_expiry_forms_conflict() {
        assert!(parse(&["access-grant", "create", "--delegate", "a", "--target", "b", "--reason", "r"]).is_err(), "a scope is required");
        assert!(parse(&["access-grant", "create", "--delegate", "a", "--target", "b", "--scope", "x", "--reason", "r", "--expires", "2027-01-01T00:00:00Z", "--ttl-hours", "1"]).is_err());
        assert!(matches!(parse(&["access-grant", "list", "--all", "--delegate", "a"]).unwrap().command, Command::AccessGrant(AccessGrantArgs { action: AccessGrantAction::List { all: true, .. } })));
        assert!(parse(&["access-grant", "revoke", "not-a-uuid"]).is_err());
        assert!(parse(&["access-grant", "revoke", "00000000-0000-0000-0000-000000000000"]).is_ok());
    }

    #[test]
    fn discovery_and_permission_commands_parse() {
        assert!(matches!(parse(&["tools", "mine"]).unwrap().command, Command::Tools(ToolsArgs { action: ToolsAction::Mine { name: None, .. } })));
        assert!(matches!(parse(&["tools", "mine", "--name", "echo"]).unwrap().command, Command::Tools(ToolsArgs { action: ToolsAction::Mine { name: Some(_), .. } })));
        assert!(matches!(parse(&["agent-profiles", "mine"]).unwrap().command, Command::AgentProfiles(_)));
        let cli = parse(&["user", "permissions", "alice", "--channel-instance", "chan-1"]).unwrap();
        let Command::User(UserArgs { action: UserAction::Permissions { username, channel_instance, .. } }) = cli.command else { panic!() };
        assert_eq!((username.as_str(), channel_instance.as_deref()), ("alice", Some("chan-1")));
        assert!(matches!(parse(&["user", "watchers", "alice", "--all"]).unwrap().command, Command::User(UserArgs { action: UserAction::Watchers { all: true, .. } })));
        assert!(parse(&["authz", "check", "--user", "a", "--verb", "invoke"]).is_err(), "a resource is required");
        let cli = parse(&["authz", "check", "--user", "a", "--verb", "invoke", "--resource", "tool:x", "--channel-instance", "c"]).unwrap();
        let Command::Authz(AuthzArgs { action: AuthzAction::Check { user, verb, resource, channel_instance, .. } }) = cli.command else { panic!() };
        assert_eq!(
            authz_check_body(&user, &verb, &resource, channel_instance.as_deref()),
            serde_json::json!({"user": "a", "verb": "invoke", "resource": "tool:x", "channel_instance": "c"})
        );
        assert!(authz_check_body("a", "read", "admin:users", None).get("channel_instance").is_none());
    }

    #[test]
    fn user_set_integration_takes_on_or_off() {
        for (arg, want) in [("on", true), ("off", false)] {
            let cli = parse(&["user", "set-integration", "bot", arg]).unwrap();
            let Command::User(UserArgs { action: UserAction::SetIntegration { username, state, .. } }) = cli.command else { panic!() };
            assert_eq!((username.as_str(), matches!(state, OnOff::On)), ("bot", want));
        }
        assert!(parse(&["user", "set-integration", "bot", "maybe"]).is_err());
    }
}
