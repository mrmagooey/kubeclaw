//! Docs gate for the deferred adapter issues (#51 #52 #54 #59 #60 #64 #67). No cluster: string presence in the shipped
//! docs, whitespace-normalised so a re-wrap does not break it.
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_norm(rel: &str) -> String {
    let raw = std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"));
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
fn fold(s: &str) -> String { s.replace('`', "").to_lowercase() }
fn assert_absent(name: &str, doc: &str, needles: &[&str]) {
    let d = fold(doc);
    let present: Vec<&&str> = needles.iter().filter(|n| d.contains(&fold(n))).collect();
    assert!(present.is_empty(), "{name} still contains stale text: {present:?}");
}

#[test]
fn s1_ownership_and_erasure_are_documented() {
    let guide = read_norm("docs/channel-adapter-guide.md");
    assert_mentions("guide", &guide, &[
        "### Conversation ownership",
        "conversation_not_owned",
        "this conversation belongs to another user",
        "Conversations that exist at upgrade stay shared",
        "send `conversation_kind` GROUP for rooms",
        "`History` and `DeleteConversation` stay scoped to the adapter",
        "operator and principal erasure exist",
    ]);
    let install = read_norm("docs/INSTALL.md");
    assert_mentions("INSTALL", &install, &[
        "kubeclaw-admin conversation ls --unowned",
        "kubeclaw-admin conversation set-owner",
        "kubeclaw-admin conversation rm",
        "kubeclaw-admin user erase",
        "The erase keeps the account as a disabled tombstone",
        "authz_audit rows are retained",
        "messages in shared-room conversations are retained",
        "A manual delete of the user row bypasses the erase path",
        "admin:conversations",
    ]);
    assert_absent("INSTALL", &install, &["operator-initiated erasure", "principal-level erasure is not provided"]);
    let api = read_norm("docs/ADMIN-API.md");
    assert_mentions("ADMIN-API", &api, &[
        "## Conversations", "GET /admin/conversations", "DELETE /admin/conversations/:id",
        "PUT /admin/conversations/:id/owner", "POST /admin/users/:username/erase",
        "conversation_already_owned", "user_not_disabled", "conversation_busy",
        "does not verify with `oidc_jwt`",
    ]);
    assert_absent("guide", &guide, &["operator-initiated erasure is not provided"]);
    assert_mentions("INSTALL", &install, &["created after the upgrade"]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions("PROJECT-STATE", &state, &["281", "282", "283", "284"]);
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions("CHANGELOG", &changelog, &["conversation_not_owned", "admin:conversations",
        "adapter that sends `conversation_kind` UNSPECIFIED for rooms gets owned conversations"]);
}

#[test]
fn s6_replies_go_to_the_originating_session_and_the_old_one_replica_rule_is_gone() {
    let guide = read_norm("docs/channel-adapter-guide.md");
    assert_mentions("guide", &guide, &[
        "A reply to an Inbound goes to the session that sent that Inbound",
        "Multi-replica adapters are supported for solicited replies",
        "Unsolicited turns (schedules, task deliveries, background follow-ups) go to the most recently attached session",
        "accept an `OutboundEnd` whose `OutboundStart` you never saw",
        "If the session that sent the Inbound ends mid-turn, the Start and End go to the current session and the Chunks and Presence for the rest of that turn are dropped",
        "Features are taken from the session that sent the Inbound",
        "Redact goes to the session that sent the Inbound",
        "falls back to the current session if that session is gone",
        "Presence follows the turn's originating session",
        "fan those replies out yourself",
        "Use `strategy: Recreate`",
        "the reference `channel-web` adapter keeps its login state in memory and must run a single replica",
    ]);
    assert_absent("guide", &guide, &["must run a single replica, or fan replies out itself", "Replies go to one session per instance"]);
    let install = read_norm("docs/INSTALL.md");
    assert_mentions("INSTALL", &install, &["replies to an Inbound are delivered to the session that sent it", "Run one replica of any adapter that keeps per-user state in process, with `strategy: Recreate`"]);
    assert_absent("INSTALL", &install, &["run a stateful web adapter as a single replica"]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions("PROJECT-STATE", &state, &["285", "the session pin is in memory and is lost on a coordinator restart"]);
    assert_absent("PROJECT-STATE", &state, &["follows the most-recently-attached-session routing"]);
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions("CHANGELOG", &changelog, &["replies are routed to the session that sent the Inbound"]);
    assert_absent("CHANGELOG", &changelog, &["### Known limitations"]);
}

#[test]
fn s3_oidc_cancel_is_documented_and_the_old_refusal_text_is_gone() {
    let guide = read_norm("docs/channel-adapter-guide.md");
    assert_mentions("guide", &guide, &[
        "On an `oidc_jwt` channel a CANCEL is honoured after the same verification as a message",
        "`matrix_event` and `signed_webhook` channels still refuse CANCEL with `cancel_not_supported`",
        "a CANCEL whose token is expired or invalid is refused `identity_expired` or `identity_invalid`",
        "a non-owner's CANCEL is answered `nothing_to_cancel`",
        "`POST /cancel` is a test vehicle",
        "The CANCEL must carry the signed-in user's own ID token",
        "no `jti` replay cache",
        "and `oidc_jwt` does after full verification (section 10",
    ]);
    assert_absent("guide", &guide, &[
        "Do not offer cancel on a verified channel",
        "oidc_jwt refuses CANCEL",
        "An `oidc_jwt` channel refuses `CONTROL_CANCEL`",
        "refused, `cancel_not_supported` (the token proves identity only)",
        "`oidc_jwt`, `matrix_event` and `signed_webhook` channels (`cancel_not_supported`)",
        "Do not offer cancel on `oidc_jwt`, `matrix_event` or `signed_webhook` channels",
    ]);
    let spec = read_norm("docs/specs/2026-10-05-v2-turn-control.md");
    assert_mentions("turn-control spec", &spec, &["Amended 2026-10-15 (deferred adapter issues S3)"]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions("PROJECT-STATE", &state, &["CANCEL is refused on `matrix_event` and `signed_webhook`; honoured on `oidc_jwt` after full verification, owner-scoped"]);
    assert_absent("PROJECT-STATE", &state, &["CANCEL is refused on every verified channel scheme"]);
    let install = read_norm("docs/INSTALL.md");
    assert_absent("INSTALL", &install, &["(never on a verified scheme)", "does not cover the CANCEL control (`oidc_jwt`, `matrix_event`, `signed_webhook`)"]);
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions("CHANGELOG", &changelog, &["`oidc_jwt` CANCEL is honoured: it runs the full verifier"]);
}

#[test]
fn s4_presence_is_documented_and_no_longer_reserved() {
    let guide = read_norm("docs/channel-adapter-guide.md");
    assert_mentions("guide", &guide, &[
        "`presence` (field 8)",
        "`Presence` carries `turn_id` (field 3)",
        "typing = true` when the turn starts running and every 5 seconds while it runs",
        "`typing = false` once when the turn ends, before the `OutboundEnd`",
        "Presence is live-only: it is never buffered and never replayed after a reconnect",
        "expire a typing indicator locally (suggested: about 10 seconds without a refresh)",
        "A turn queued behind another gets no Presence until it runs",
        "KUBECLAW_CHANNEL_DECLARE_PRESENCE",
        "Typing also appears for turns the coordinator starts itself (schedules and task deliveries)",
        "a `typing = false` clears only the indicator of its own `turn_id` and `conversation_ref`",
        "clear all typing indicators when your session drops or reconnects",
    ]);
    assert_absent("guide", &guide, &["`Presence` are reserved", "never sends `Presence`", "ignoring `Presence` is correct", "`Error` and `Presence` are reserved"]);
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions("CHANGELOG", &changelog, &["`Presence.turn_id`", "`Features.presence`"]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions("PROJECT-STATE", &state, &["A lost Presence `typing = false` leaves a stale typing indicator until the adapter's local expiry"]);
}

#[test]
fn s5_names_and_the_consumed_secret_flag_are_documented() {
    let guide = read_norm("docs/channel-adapter-guide.md");
    assert_mentions("guide", &guide, &[
        "`AttachmentRef.name` (field 5)",
        "The coordinator sanitises names on Inbound and on every tool-produced outbound ref",
        "sanitise again before using a name on disk",
        "`inbound_consumed_secret` (field 7) on `OutboundStart` and `OutboundEnd`",
        "delete your stored copy of that message",
        "flag is set for every message the coordinator intercepts as a `/secret` command, whether the store succeeded, was refused (`secret_refused`) or the install is unconfigured",
        "It is also set on the reply to a duplicate delivery of a `/secret` message (a retry after a lost reply), so a re-stored copy is deleted too",
        "never set for a `conversation_not_owned` refusal, and messages refused before interception (size limit, rate limit, verification failure) are unflagged",
        "Delete the stored copy whose idempotency key matches the Start's, and remember that you handled this turn",
        "If you already handled that turn's Start, do nothing",
        "Only when you never saw the turn's Start, delete the oldest stored copy in that conversation",
        "is a no-op, not an error",
        "a bounded set of handled `turn_id`s",
        "a flagged frame for a handled turn",
        "Use the idempotency key from that turn's Start if you saw it, flagged or not",
        "The flag is the reliable signal for your own stored copy",
        "an adapter that only sees the End can identify the stored message by conversation and arrival order only",
        "an End may be the only frame that carries it",
        "Redact stays live and best effort",
    ]);
    assert_absent("guide", &guide, &["attachment refs carry no trusted name"]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions("PROJECT-STATE", &state, &["the flag is lost if both Start and End fell out of the 256-frame buffer"]);
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions("CHANGELOG", &changelog, &["`AttachmentRef.name`", "`inbound_consumed_secret`"]);
}
