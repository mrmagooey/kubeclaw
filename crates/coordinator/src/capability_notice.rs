//! The `/notices` chat command (docs/specs/2026-12-27-v2-capability-notices.md 4.2 and 4.3): a user turns capability notices on
//! or off, or lists them. The message is consumed before the model (never a turn, never in history, never logged as text), so no
//! model, tool or capability can create a grant. Parsing and the texts live here; the SQL is in `kubeclaw_store::notice_grant`.

use chrono::{DateTime, Utc};
use kubeclaw_policy::{Decision, Verb};
use kubeclaw_store::notice_grant::{self, GrantKind};
use kubeclaw_store::{registry, ChannelInstanceId, PrincipalId, ANONYMOUS_PRINCIPAL};

use crate::turn::TurnDeps;

/// A longer message is never scanned: it is ordinary text. The longest valid form is 139 bytes.
pub const MAX_COMMAND_BYTES: usize = 160;
/// Every refusal of the command is an `Error` reply with this code.
pub const NOTICE_REFUSED_CODE: &str = "notices_refused";

const COMMAND: &str = "/notices";
const MAX_BOT_NAME: usize = 64;
/// The most lines the list shows before the remainder count.
const LIST_MAX_LINES: usize = 20;

pub const ON_NEW: &str = "Notices from {cap} are on. It may now send you short messages in this conversation without you writing first, and may start at once. This lasts until {date} (UTC). Send /notices on {cap} again to renew it, or /notices off {cap} to stop.";
pub const ON_RENEWED: &str = "Notices from {cap} were already on in this conversation. They now last until {date} (UTC). Send /notices off {cap} to stop.";
pub const ON_MOVED: &str = "Notices from {cap} now go to this conversation, and the one you chose before is replaced. The time starts again and ends on {date} (UTC). Send /notices off {cap} to stop.";
pub const OFF_ONE: &str = "Notices from {cap} are off.";
pub const OFF_ALL: &str = "All notices are off.";
pub const LIST_HEAD: &str = "Notices you have turned on:";
pub const LIST_LINE_HERE: &str = "{cap}: until {date} (UTC), sent here";
pub const LIST_LINE_ELSEWHERE: &str = "{cap}: until {date} (UTC), sent to another conversation";
pub const LIST_MORE: &str = "...and {n} more. Send /notices off all to turn every notice off.";
pub const LIST_NONE: &str =
    "You have no notices turned on. Send /notices on <capability> to turn one on.";
pub const USAGE: &str = "Send /notices to see your notices, /notices on <capability> to turn one on, /notices off <capability> to turn one off, or /notices off all to turn them all off.";
pub const REFUSED_ON_NOT_DIRECT: &str = "Turn notices on in a direct conversation with me.";
pub const REFUSED_LIST_NOT_DIRECT: &str = "Ask me in a direct conversation.";
pub const REFUSED_UNVERIFIED: &str = "Your identity on this channel is not verified well enough to use notices here. Ask an operator.";
pub const REFUSED_NAME: &str =
    "Notices from that name cannot be turned on. Check the name, or ask an operator.";

/// A parsed command. The capability name is already lower-cased and a valid slug (`On("all")` is possible: it is refused later).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    List,
    On(String),
    Off(String),
    OffAll,
    /// The command word with a tail that is none of the four forms.
    Usage,
}

/// Parses the whole trimmed message. `None` is ordinary text: not the command word (a word glued to other characters, such as
/// `/noticesfoo`, is not), or longer than [`MAX_COMMAND_BYTES`].
pub fn parse_command(text: &str) -> Option<Command> {
    let t = text.trim();
    if t.len() > MAX_COMMAND_BYTES {
        return None;
    }
    let (head, rest) = match t.find(|c: char| c.is_ascii_whitespace()) {
        Some(i) => (&t[..i], &t[i..]),
        None => (t, ""),
    };
    let word = head.as_bytes().get(..COMMAND.len())?;
    if !word.eq_ignore_ascii_case(COMMAND.as_bytes()) {
        return None;
    }
    match head[COMMAND.len()..].strip_prefix('@') {
        None if head.len() != COMMAND.len() => return None,
        None => {}
        Some(name) => {
            let ok = !name.is_empty()
                && name.len() <= MAX_BOT_NAME
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !ok {
                return None;
            }
        }
    }
    let words: Vec<&str> = rest
        .split(|c: char| c.is_ascii_whitespace())
        .filter(|w| !w.is_empty())
        .collect();
    Some(match words.as_slice() {
        [] => Command::List,
        [verb, cap] if verb.eq_ignore_ascii_case("on") => {
            slug(cap).map_or(Command::Usage, Command::On)
        }
        [verb, all] if verb.eq_ignore_ascii_case("off") && all.eq_ignore_ascii_case("all") => {
            Command::OffAll
        }
        [verb, cap] if verb.eq_ignore_ascii_case("off") => {
            slug(cap).map_or(Command::Usage, Command::Off)
        }
        _ => Command::Usage,
    })
}

fn slug(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    crate::agent_names::valid_capability_name(&lower).then_some(lower)
}

/// What `prepare` knew when it consumed the message: never the text.
#[derive(Debug, Clone)]
pub struct NoticesAttempt {
    principal: PrincipalId,
    weak_sender: Option<String>,
    weak: bool,
    direct: bool,
    idem: Option<String>,
    command: Command,
    /// The user's status read failed when the command was consumed: the handler answers `identity_unavailable` and does nothing.
    status_failed: bool,
    /// Whether an admitted message of this conversation would claim ownership of a new row, and the adapter's conversation kind: the
    /// same two values the ordinary admission path hands to `claim_or_load` and `record_kind`.
    claim: bool,
    kind: i32,
}

impl NoticesAttempt {
    pub fn new(
        principal: PrincipalId,
        weak_sender: Option<String>,
        weak: bool,
        direct: bool,
        idem: Option<String>,
        command: Command,
    ) -> Self {
        Self {
            principal,
            weak_sender,
            weak,
            direct,
            idem,
            command,
            status_failed: false,
            claim: false,
            kind: 0,
        }
    }

    /// The conversation facts of the admitted message (see the field docs).
    pub fn with_conversation(mut self, claim: bool, kind: i32) -> Self {
        self.claim = claim;
        self.kind = kind;
        self
    }

    /// Marks the attempt as consumed after a failed status read.
    pub fn with_status_failed(mut self) -> Self {
        self.status_failed = true;
        self
    }

    pub fn idem(&self) -> &Option<String> {
        &self.idem
    }
}

/// What the channel path sends back; mapped to `Reply::Ack` / `Reply::Error` in `channel/mod.rs`.
#[derive(Debug, PartialEq, Eq)]
pub enum NoticesReply {
    Ack(String),
    /// A refusal: `Reply::Error` with `notices_refused`.
    Refused(&'static str),
    /// A store or policy failure: the generic `identity_unavailable` error.
    Unavailable,
}

/// The expiry as the replies show it: `YYYY-MM-DD`, UTC.
pub fn expiry_date(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

fn fill(template: &str, cap: &str, date: &str) -> String {
    template.replace("{cap}", cap).replace("{date}", date)
}

/// What the admission path knows about the conversation of the message: whether it is direct, whether it would claim ownership of a
/// new row, and the adapter's raw conversation kind.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConversationFacts {
    pub direct: bool,
    pub claim: bool,
    pub kind: i32,
}

/// Whether the interception applies: a command and a user that is not disabled. A failed status read still intercepts, and the
/// handler answers `identity_unavailable`, so the command never falls through to the model on a database error.
pub(crate) async fn intercept(
    deps: &TurnDeps,
    effective: &str,
    principal: PrincipalId,
    weak_sender: Option<String>,
    weak: bool,
    idem: Option<String>,
    conversation: ConversationFacts,
) -> Option<NoticesAttempt> {
    let command = parse_command(effective)?;
    let active =
        kubeclaw_store::rbac::user_active_status(&deps.pool, &principal.0.to_string()).await;
    let failed = match gate(&active) {
        Gate::Skip => return None,
        Gate::Intercept { status_failed } => status_failed,
    };
    let attempt = NoticesAttempt::new(
        principal,
        weak_sender,
        weak,
        conversation.direct,
        idem,
        command,
    )
    .with_conversation(conversation.claim, conversation.kind);
    Some(if failed {
        attempt.with_status_failed()
    } else {
        attempt
    })
}

/// What the user's status read decides for a recognised command.
#[derive(Debug, PartialEq, Eq)]
enum Gate {
    /// Disabled, erased or unknown: the message takes the ordinary path.
    Skip,
    Intercept {
        status_failed: bool,
    },
}

fn gate(active: &anyhow::Result<Option<bool>>) -> Gate {
    match active {
        Ok(Some(true)) => Gate::Intercept {
            status_failed: false,
        },
        Err(_) => Gate::Intercept {
            status_failed: true,
        },
        Ok(_) => Gate::Skip,
    }
}

/// The identity rule of `on` and the list: a human, not anonymous, and on a weak channel a linked identity.
async fn identity_ok(deps: &TurnDeps, a: &NoticesAttempt) -> anyhow::Result<bool> {
    let user = a.principal.0;
    if user == ANONYMOUS_PRINCIPAL || (a.weak && a.weak_sender.is_none()) {
        return Ok(false);
    }
    Ok(kubeclaw_store::rbac::user_is_human(&deps.pool, user).await?)
}

/// Whether `on <name>` may proceed: a registered capability that declares `uses.notices`, and the user's `invoke` on it allowed on this
/// channel instance. One answer, so the three failures cannot be told apart.
async fn nameable(
    deps: &TurnDeps,
    a: &NoticesAttempt,
    instance: &str,
    name: &str,
) -> anyhow::Result<bool> {
    if name == "all" {
        return Ok(false);
    }
    match registry::get_capability(&deps.pool, name).await? {
        Some(m) if m.uses.notices => {}
        _ => return Ok(false),
    }
    let ctx = deps
        .policy
        .decision_context(a.principal, Some(&ChannelInstanceId(instance.to_string())))
        .await?;
    let eval = ctx.evaluate(Verb::Invoke, &format!("capability:{name}"));
    Ok(eval.principal_active && matches!(eval.decision, Decision::Allow))
}

/// The conversation row of the destination, created or loaded exactly as an admitted message does it (`claim_or_load`, then the
/// kind). False when another principal owns it or this one is no longer active: nothing is granted then.
async fn ensure_conversation(
    deps: &TurnDeps,
    instance_id: &str,
    conversation_ref: &str,
    a: &NoticesAttempt,
) -> anyhow::Result<bool> {
    use kubeclaw_store::conversation::{claim_or_load, record_kind, Claimed};
    match claim_or_load(
        &deps.pool,
        instance_id,
        conversation_ref,
        a.principal.0,
        a.claim,
    )
    .await?
    {
        Claimed::Owned(row) => {
            if let Err(e) = record_kind(&deps.pool, row.id, a.kind).await {
                tracing::warn!(error = %e, "recording the conversation kind failed; the claim stays conservative");
            }
            Ok(true)
        }
        Claimed::NotOwned | Claimed::PrincipalInactive => Ok(false),
    }
}

/// Runs the command (spec 4.2, in order). Nothing is written by a refusal.
pub async fn handle(
    deps: &TurnDeps,
    instance_id: &str,
    conversation_ref: &str,
    a: &NoticesAttempt,
) -> NoticesReply {
    if a.status_failed {
        tracing::warn!("a capability notice command was consumed after a failed user status read");
        return NoticesReply::Unavailable;
    }
    match run(deps, instance_id, conversation_ref, a).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "a capability notice command failed");
            NoticesReply::Unavailable
        }
    }
}

async fn run(
    deps: &TurnDeps,
    instance_id: &str,
    conversation_ref: &str,
    a: &NoticesAttempt,
) -> anyhow::Result<NoticesReply> {
    let user = a.principal.0;
    match &a.command {
        Command::Usage => Ok(NoticesReply::Ack(USAGE.to_string())),
        Command::Off(cap) => {
            if user != ANONYMOUS_PRINCIPAL {
                notice_grant::revoke(&deps.pool, user, Some(cap), "self").await?;
            }
            Ok(NoticesReply::Ack(fill(OFF_ONE, cap, "")))
        }
        Command::OffAll => {
            if user != ANONYMOUS_PRINCIPAL {
                notice_grant::revoke(&deps.pool, user, None, "self").await?;
            }
            Ok(NoticesReply::Ack(OFF_ALL.to_string()))
        }
        Command::List => {
            if !a.direct {
                return Ok(NoticesReply::Refused(REFUSED_LIST_NOT_DIRECT));
            }
            if !identity_ok(deps, a).await? {
                return Ok(NoticesReply::Refused(REFUSED_UNVERIFIED));
            }
            list(deps, user, instance_id, conversation_ref).await
        }
        Command::On(cap) => {
            if !a.direct {
                return Ok(NoticesReply::Refused(REFUSED_ON_NOT_DIRECT));
            }
            if !identity_ok(deps, a).await? {
                return Ok(NoticesReply::Refused(REFUSED_UNVERIFIED));
            }
            if !nameable(deps, a, instance_id, cap).await? {
                return Ok(NoticesReply::Refused(REFUSED_NAME));
            }
            // A command consumed before the model creates no conversation of its own, and a grant to a conversation that has no row
            // is unusable (the route and the worker both need the row): make it exist, as the admitted-message path does, and only
            // now that every refusal has passed.
            if !ensure_conversation(deps, instance_id, conversation_ref, a).await? {
                return Ok(NoticesReply::Unavailable);
            }
            let (kind, expires) =
                match notice_grant::grant(&deps.pool, user, cap, instance_id, conversation_ref)
                    .await
                {
                    Ok(done) => done,
                    Err(e)
                        if e.downcast_ref::<notice_grant::PrincipalInactive>()
                            .is_some() =>
                    {
                        return Ok(NoticesReply::Unavailable);
                    }
                    Err(e) => return Err(e),
                };
            let template = match kind {
                GrantKind::New => ON_NEW,
                GrantKind::Renewed => ON_RENEWED,
                GrantKind::Moved => ON_MOVED,
            };
            Ok(NoticesReply::Ack(fill(
                template,
                cap,
                &expiry_date(expires),
            )))
        }
    }
}

async fn list(
    deps: &TurnDeps,
    user: uuid::Uuid,
    instance_id: &str,
    conversation_ref: &str,
) -> anyhow::Result<NoticesReply> {
    let grants = notice_grant::list_active(&deps.pool, user).await?;
    let lines: Vec<(String, bool, String)> = grants
        .iter()
        .map(|g| {
            (
                g.capability.clone(),
                g.channel_instance == instance_id && g.conversation_ref == conversation_ref,
                expiry_date(g.expires_at),
            )
        })
        .collect();
    Ok(NoticesReply::Ack(render_list(&lines)))
}

/// The list text from `(capability, sent here, date)` lines in name order: at most 20 lines, then the remainder count.
fn render_list(lines: &[(String, bool, String)]) -> String {
    if lines.is_empty() {
        return LIST_NONE.to_string();
    }
    let mut out = String::from(LIST_HEAD);
    for (cap, here, date) in lines.iter().take(LIST_MAX_LINES) {
        out.push('\n');
        out.push_str(&fill(
            if *here {
                LIST_LINE_HERE
            } else {
                LIST_LINE_ELSEWHERE
            },
            cap,
            date,
        ));
    }
    if lines.len() > LIST_MAX_LINES {
        out.push('\n');
        out.push_str(&LIST_MORE.replace("{n}", &(lines.len() - LIST_MAX_LINES).to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(s: &str) -> Option<Command> {
        parse_command(s)
    }

    #[test]
    fn parse_command_table() {
        assert_eq!(cmd("/notices"), Some(Command::List));
        assert_eq!(cmd("  /notices \n"), Some(Command::List));
        assert_eq!(cmd("/NOTICES"), Some(Command::List));
        assert_eq!(cmd("/notices on echo"), Some(Command::On("echo".into())));
        assert_eq!(cmd("/Notices ON Echo"), Some(Command::On("echo".into())));
        assert_eq!(cmd("/notices off echo"), Some(Command::Off("echo".into())));
        assert_eq!(cmd("/notices off all"), Some(Command::OffAll));
        assert_eq!(cmd("/notices OFF ALL"), Some(Command::OffAll));
        assert_eq!(cmd("/notices on all"), Some(Command::On("all".into())));
        // Tabs and runs of spaces separate words.
        assert_eq!(
            cmd("/notices\ton \t  echo"),
            Some(Command::On("echo".into()))
        );
        // The bot suffix: 1 and 64 characters pass, 65 and an empty one are ordinary text.
        assert_eq!(cmd("/notices@b"), Some(Command::List));
        assert_eq!(
            cmd(&format!("/notices@{}", "a".repeat(64))),
            Some(Command::List)
        );
        assert_eq!(cmd(&format!("/notices@{}", "a".repeat(65))), None);
        assert_eq!(cmd("/notices@"), None);
        assert_eq!(
            cmd("/notices@bot on echo"),
            Some(Command::On("echo".into()))
        );
        assert_eq!(cmd("/notices@bo-t"), None);
        // Bad tails get the usage text.
        for bad in [
            "/notices on",
            "/notices off",
            "/notices on echo please",
            "/notices on echo.",
            "/notices on Bad_",
            "/notices on a__b",
            "/notices list",
            "/notices off all now",
        ] {
            assert_eq!(cmd(bad), Some(Command::Usage), "{bad}");
        }
        // 160 bytes is consumed, 161 is ordinary text.
        let pad = |n: usize| format!("/notices on {}", "x".repeat(n - 12));
        assert_eq!(cmd(&pad(160)), Some(Command::Usage));
        assert_eq!(cmd(&pad(161)), None);
        // Lookalikes are ordinary text, or usage when no separator splits the words.
        assert_eq!(cmd("/noticesfoo"), None);
        assert_eq!(cmd("/notices-on echo"), None);
        assert_eq!(cmd("/notice"), None);
        assert_eq!(cmd("hello /notices"), None);
        assert_eq!(cmd("/notices\u{a0}on echo"), None);
        assert_eq!(cmd("/notices on\u{a0}echo"), Some(Command::Usage));
        assert_eq!(cmd("/notices on\u{3000}echo"), Some(Command::Usage));
        assert_eq!(cmd("/notices on echo\u{3000}please"), Some(Command::Usage));
        assert_eq!(cmd(""), None);
    }

    #[test]
    fn texts_are_the_fixed_strings() {
        assert_eq!(fill(ON_NEW, "echo", "2027-03-27"), "Notices from echo are on. It may now send you short messages in this conversation without you writing first, and may start at once. This lasts until 2027-03-27 (UTC). Send /notices on echo again to renew it, or /notices off echo to stop.");
        assert_eq!(fill(ON_RENEWED, "echo", "2027-03-27"), "Notices from echo were already on in this conversation. They now last until 2027-03-27 (UTC). Send /notices off echo to stop.");
        assert_eq!(fill(ON_MOVED, "echo", "2027-03-27"), "Notices from echo now go to this conversation, and the one you chose before is replaced. The time starts again and ends on 2027-03-27 (UTC). Send /notices off echo to stop.");
        assert_eq!(fill(OFF_ONE, "echo", ""), "Notices from echo are off.");
        assert_eq!(OFF_ALL, "All notices are off.");
        assert_eq!(LIST_HEAD, "Notices you have turned on:");
        assert_eq!(
            fill(LIST_LINE_HERE, "echo", "2027-03-27"),
            "echo: until 2027-03-27 (UTC), sent here"
        );
        assert_eq!(
            fill(LIST_LINE_ELSEWHERE, "echo", "2027-03-27"),
            "echo: until 2027-03-27 (UTC), sent to another conversation"
        );
        assert_eq!(
            LIST_MORE.replace("{n}", "3"),
            "...and 3 more. Send /notices off all to turn every notice off."
        );
        assert_eq!(
            LIST_NONE,
            "You have no notices turned on. Send /notices on <capability> to turn one on."
        );
        assert_eq!(USAGE, "Send /notices to see your notices, /notices on <capability> to turn one on, /notices off <capability> to turn one off, or /notices off all to turn them all off.");
        assert_eq!(
            REFUSED_ON_NOT_DIRECT,
            "Turn notices on in a direct conversation with me."
        );
        assert_eq!(REFUSED_LIST_NOT_DIRECT, "Ask me in a direct conversation.");
        assert_eq!(REFUSED_UNVERIFIED, "Your identity on this channel is not verified well enough to use notices here. Ask an operator.");
        assert_eq!(
            REFUSED_NAME,
            "Notices from that name cannot be turned on. Check the name, or ask an operator."
        );
    }

    #[test]
    fn a_failed_status_read_intercepts_with_the_failure_and_a_disabled_user_is_skipped() {
        assert_eq!(
            gate(&Ok(Some(true))),
            Gate::Intercept {
                status_failed: false
            }
        );
        assert_eq!(
            gate(&Err(anyhow::anyhow!("down"))),
            Gate::Intercept {
                status_failed: true
            }
        );
        assert_eq!(gate(&Ok(Some(false))), Gate::Skip);
        assert_eq!(gate(&Ok(None)), Gate::Skip);
    }

    #[test]
    fn expiry_date_is_utc_and_ten_characters() {
        let at = DateTime::parse_from_rfc3339("2027-03-27T23:59:59+02:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(expiry_date(at), "2027-03-27");
        let late = DateTime::parse_from_rfc3339("2027-01-05T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(expiry_date(late).len(), 10);
        assert_eq!(expiry_date(late), "2027-01-05");
    }

    #[test]
    fn list_is_capped_at_twenty_lines_with_the_remainder_count() {
        let many = |n: usize| -> Vec<(String, bool, String)> {
            (0..n)
                .map(|i| (format!("cap{i:02}"), i == 0, "2027-03-27".to_string()))
                .collect()
        };
        let text = render_list(&many(20));
        assert_eq!(text.lines().count(), 21, "head + 20 lines, no remainder");
        assert!(!text.contains("more"));
        let text = render_list(&many(23));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 22);
        assert_eq!(lines[0], LIST_HEAD);
        assert_eq!(lines[1], "cap00: until 2027-03-27 (UTC), sent here");
        assert_eq!(
            lines[2],
            "cap01: until 2027-03-27 (UTC), sent to another conversation"
        );
        assert_eq!(
            lines[21],
            "...and 3 more. Send /notices off all to turn every notice off."
        );
        assert_eq!(render_list(&[]), LIST_NONE);
    }
}
