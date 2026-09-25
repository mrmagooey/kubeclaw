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
//! a client has no business coupling to it. The `/authenticate` request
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
    #[arg(long, env = "KUBECLAW_ADMIN_URL")]
    url: String,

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
    /// Print the identity of the caller the given session token belongs to.
    Whoami(TokenArg),
    /// List local accounts. Requires the `admin:users` grant.
    Users(TokenArg),
    /// Link a channel identity (e.g. a Matrix user id) to an existing
    /// local account. Requires the `admin:users` grant. Create-only (spec
    /// M15): an already-linked `(provider, subject)` fails, even if it is
    /// already linked to this same user -- `unlink-identity` first.
    LinkIdentity(LinkIdentityArgs),
    /// Unlink a channel identity. Requires the `admin:users` grant.
    UnlinkIdentity(UnlinkIdentityArgs),
    /// Register (PUT, upsert by name/type), inspect (GET/LIST) or remove
    /// (DELETE) a tool, capability or channel manifest (registry cycle 1).
    /// Requires the matching admin:{tools,capabilities,channels} grant.
    Registry(RegistryArgs),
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

#[derive(Args)]
struct TokenArg {
    /// Session token from a prior `login`/`login-oidc`.
    ///
    /// Prefer the KUBECLAW_ADMIN_TOKEN environment variable over this flag
    /// for the same argv-leak reason `--password` carries above: a token
    /// on the command line is readable via `ps` / `/proc/<pid>/cmdline` /
    /// `kubectl describe pod`.
    #[arg(long, env = "KUBECLAW_ADMIN_TOKEN")]
    token: String,
}

/// Joins `base` and `path`, collapsing exactly one trailing slash on `base`
/// so `.../` + `/authenticate` never produces a double slash.
fn join_url(base: &str, path: &str) -> String {
    format!("{}{}", base.strip_suffix('/').unwrap_or(base), path)
}

/// Builds `{base}/admin/registry/{segment}[/{name}]`, appending `segment`
/// and (if given) `name` via `Url::path_segments_mut().push(..)` instead of
/// string interpolation.
///
/// `name` comes from a manifest's own `"name"`/`"type"` field (registry
/// `put`) or an operator's `--name` flag (`get`/`list`/`delete`) -- both are
/// attacker-reachable strings, not path syntax, so they must never be
/// spliced into a URL path directly. `push()` percent-encodes whatever it's
/// given as a single opaque segment ('/' becomes `%2F`) and never
/// special-cases `.`/`..` the way `Url::parse`'s own path normalisation
/// does, so a name like `"../capabilities/evil"` stays one segment under
/// `segment`'s own route -- it can never reach a sibling kind's route or
/// escape `/admin/registry` entirely.
fn registry_url(base: &str, segment: &str, name: Option<&str>) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base).with_context(|| format!("parsing --url {base:?}"))?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("--url {base:?} cannot be a base for a path"))?;
        segments.push("admin").push("registry").push(segment);
        if let Some(name) = name {
            segments.push(name);
        }
    }
    Ok(url)
}

/// Trims exactly one trailing newline, matching `kubeclaw-store`'s
/// `--admin-password-stdin` handling: `"x\n"` -> `"x"`, `"x"` -> `"x"`,
/// `"x\n\n"` -> `"x\n"` (only the last newline goes).
fn trim_trailing_newline(s: &str) -> &str {
    s.strip_suffix('\n').unwrap_or(s)
}

/// Renders a `GET /admin/users` response body as one `id\tusername\tstatus`
/// line per entry, in the order given (the server already sorts by
/// username -- this must not re-sort). An empty slice renders no lines and
/// must not panic.
fn render_users(users: &[UserSummary]) -> String {
    users
        .iter()
        .map(|u| format!("{}\t{}\t{}\n", u.id, u.username, u.status))
        .collect()
}

/// Pretty-prints a manifest (or list of manifests) response body as
/// indented JSON -- there is no fixed column set to tabulate the way
/// `render_users` does (three different shapes across the three kinds), so
/// this is the honest rendering.
fn render_manifest_json(body: &serde_json::Value) -> String {
    serde_json::to_string_pretty(body).unwrap_or_else(|_| body.to_string())
}

/// The `POST /authenticate` body for a local account. A function, not an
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

/// The `POST /authenticate` body for an OIDC ID token. Same reasoning as
/// `local_credentials` above.
fn oidc_credentials(id_token: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "oidc",
        "id_token": id_token,
    })
}

#[derive(serde::Deserialize)]
struct UserSummary {
    id: String,
    username: String,
    status: String,
}

#[derive(serde::Deserialize)]
struct WhoamiResponse {
    id: String,
    username: String,
}

/// Maps `/authenticate`'s response status to an exit message that reveals
/// nothing the server didn't. Deliberately takes no username/password
/// parameter -- there is nothing here to interpolate even by mistake.
fn login_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        "authentication failed".to_string()
    } else if status.is_server_error() {
        format!("{status}: {body}")
    } else {
        status.to_string()
    }
}

/// Maps an authenticated command's (non-2xx) response status to an exit
/// message that reveals nothing the server didn't.
fn authenticated_error_message(status: reqwest::StatusCode, body: &str) -> String {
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
    if status == reqwest::StatusCode::NOT_FOUND {
        "no such link".to_string()
    } else if status == reqwest::StatusCode::BAD_REQUEST {
        INVALID_IDENTITY_REQUEST_MESSAGE.to_string()
    } else {
        authenticated_error_message(status, body)
    }
}

/// Maps a registry route's (non-2xx) response status to an exit message.
/// 400's body IS the useful part (the schema/semantic validation failure
/// naming exactly what was wrong with the manifest), unlike every other
/// mapped message in this file, which is deliberately generic.
fn registry_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if status == reqwest::StatusCode::BAD_REQUEST {
        format!("manifest rejected: {body}")
    } else if status == reqwest::StatusCode::CONFLICT {
        "in use: a channel_instance still references this channel manifest; delete it first"
            .to_string()
    } else if status == reqwest::StatusCode::NOT_FOUND {
        "not found".to_string()
    } else {
        authenticated_error_message(status, body)
    }
}

fn read_password_stdin() -> anyhow::Result<String> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(trim_trailing_newline(&buf).to_string())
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

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("reqwest client with only a timeout set cannot fail to build");

    match cli.command {
        Command::Login { username, password } => {
            let password = if password.password_stdin {
                read_password_stdin()?
            } else {
                password
                    .password
                    .expect("clap's required ArgGroup guarantees exactly one password source")
            };
            let body = local_credentials(&username, &password);
            login(&client, &cli.url, &body).await?;
        }
        Command::LoginOidc => {
            let id_token = read_id_token_stdin()?;
            let body = oidc_credentials(&id_token);
            login(&client, &cli.url, &body).await?;
        }
        Command::Whoami(TokenArg { token }) => {
            let resp = client
                .get(join_url(&cli.url, "/admin/whoami"))
                .bearer_auth(&token)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!(authenticated_error_message(status, &body));
            }
            let who: WhoamiResponse = resp.json().await?;
            // id first, matching `render_users`' `id\tusername\tstatus`.
            // An operator scripting against both commands should not have
            // to remember that the columns swap between them.
            println!("{}\t{}", who.id, who.username);
        }
        Command::Users(TokenArg { token }) => {
            let resp = client
                .get(join_url(&cli.url, "/admin/users"))
                .bearer_auth(&token)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!(authenticated_error_message(status, &body));
            }
            let users: Vec<UserSummary> = resp.json().await?;
            print!("{}", render_users(&users));
        }
        Command::LinkIdentity(LinkIdentityArgs {
            provider,
            subject,
            username,
            token: TokenArg { token },
        }) => {
            let resp = client
                .post(join_url(&cli.url, "/admin/identities"))
                .bearer_auth(&token)
                .json(&serde_json::json!({
                    "provider": provider,
                    "subject": subject,
                    "username": username,
                }))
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
                .delete(join_url(&cli.url, "/admin/identities"))
                .bearer_auth(&token)
                .json(&serde_json::json!({
                    "provider": provider,
                    "subject": subject,
                }))
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!(unlink_identity_error_message(status, &body));
            }
        }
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
                    .put(registry_url(&cli.url, kind.url_segment(), Some(&id))?)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(registry_error_message(status, &response_body));
                }
            }
            RegistryAction::Get(RegistryIdArgs {
                kind,
                name,
                token: TokenArg { token },
            }) => {
                let resp = client
                    .get(registry_url(&cli.url, kind.url_segment(), Some(&name))?)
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
                let resp = client
                    .get(registry_url(&cli.url, kind.url_segment(), None)?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                let response_body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(registry_error_message(status, &response_body));
                }
                let parsed: serde_json::Value = serde_json::from_str(&response_body)
                    .context("parsing registry LIST response")?;
                println!("{}", render_manifest_json(&parsed));
            }
            RegistryAction::Delete(RegistryIdArgs {
                kind,
                name,
                token: TokenArg { token },
            }) => {
                let resp = client
                    .delete(registry_url(&cli.url, kind.url_segment(), Some(&name))?)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let response_body = resp.text().await.unwrap_or_default();
                    anyhow::bail!(registry_error_message(status, &response_body));
                }
            }
        },
    }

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
        .post(join_url(url, "/authenticate"))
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
        .ok_or_else(|| anyhow::anyhow!("no 'token' field in /authenticate response"))?;
    println!("{token}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn render_users_emits_one_tab_separated_line_per_entry_in_order() {
        let users = vec![
            UserSummary {
                id: "id-1".into(),
                username: "alice".into(),
                status: "active".into(),
            },
            UserSummary {
                id: "id-2".into(),
                username: "bob".into(),
                status: "active".into(),
            },
        ];
        assert_eq!(
            render_users(&users),
            "id-1\talice\tactive\nid-2\tbob\tactive\n"
        );
    }

    #[test]
    fn render_users_on_an_empty_list_renders_no_lines_and_does_not_panic() {
        assert_eq!(render_users(&[]), "");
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
        let msg = registry_error_message(reqwest::StatusCode::CONFLICT, "ignored");
        assert!(msg.contains("channel_instance"));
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
}
