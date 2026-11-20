//! Pure, unit-testable logic for `channel-matrix` (M2d part 1, spec §5,
//! decisions M8-M12): translating a Matrix `/sync` response into the
//! `Inbound` messages, invite-acceptance and encrypted-room-refusal
//! decisions the adapter's `main.rs` acts on, plus the `send` path shape
//! for replies.
//!
//! Everything here takes `&serde_json::Value` rather than a typed `/sync`
//! struct -- the client-server API's response is large and mostly
//! irrelevant to this adapter (no typing indicators, no read receipts, no
//! presence); picking the handful of fields M8-M12 actually need out of a
//! `Value` is less code than a full typed model of an API this adapter is
//! a thin, stateless relay over.

use kubeclaw_proto::channel::Inbound;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};

/// M11: on the initial `/sync`, at most this many of the most recent
/// timeline events per room are processed. Irrelevant to subsequent
/// `since`-based syncs, which are already incremental.
pub const BACKLOG_EVENTS_PER_ROOM: usize = 20;

/// One accepted `m.room.message`/`m.text` event (M12), ready to become an
/// `Inbound`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixMessage {
    pub room_id: String,
    pub event_id: String,
    pub sender: String,
    pub body: String,
    pub ts_ms: i64,
}

fn as_object_iter(value: &serde_json::Value, pointer: &str) -> Vec<(String, serde_json::Value)> {
    value
        .pointer(pointer)
        .and_then(serde_json::Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// M12: only `m.room.message`/`m.text` events, from senders other than
/// `bot_user_id`, in joined rooms. `content.body` is copied verbatim --
/// never trimmed, re-encoded or otherwise touched. M11: at most
/// [`BACKLOG_EVENTS_PER_ROOM`] per room, keeping the *latest* ones (a
/// timeline array is oldest-first per the client-server API, so "latest"
/// is the tail).
pub fn messages_from_sync(sync: &serde_json::Value, bot_user_id: &str) -> Vec<MatrixMessage> {
    let mut out = Vec::new();
    for (room_id, room) in as_object_iter(sync, "/rooms/join") {
        let events = room
            .pointer("/timeline/events")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut room_messages: Vec<MatrixMessage> = events
            .iter()
            .filter_map(|ev| {
                let event_type = ev.get("type").and_then(serde_json::Value::as_str)?;
                let sender = ev.get("sender").and_then(serde_json::Value::as_str)?;
                let msgtype = ev
                    .pointer("/content/msgtype")
                    .and_then(serde_json::Value::as_str);
                if event_type != "m.room.message" || msgtype != Some("m.text") {
                    return None;
                }
                if sender == bot_user_id {
                    return None;
                }
                let event_id = ev.get("event_id").and_then(serde_json::Value::as_str)?;
                let body = ev
                    .pointer("/content/body")
                    .and_then(serde_json::Value::as_str)?;
                let ts_ms = ev
                    .get("origin_server_ts")
                    .and_then(serde_json::Value::as_i64)?;
                Some(MatrixMessage {
                    room_id: room_id.clone(),
                    event_id: event_id.to_string(),
                    sender: sender.to_string(),
                    body: body.to_string(),
                    ts_ms,
                })
            })
            .collect();

        if room_messages.len() > BACKLOG_EVENTS_PER_ROOM {
            let drop = room_messages.len() - BACKLOG_EVENTS_PER_ROOM;
            room_messages.drain(0..drop);
        }
        out.extend(room_messages);
    }
    out
}

/// M10: rooms to auto-join, filtered to invites whose inviting sender's
/// `server_name` matches the configured homeserver. The inviter is the
/// `sender` of the `m.room.member` event in that room's `invite_state`
/// whose `content.membership == "invite"`.
pub fn invites_to_accept(sync: &serde_json::Value, server_name: &str) -> Vec<String> {
    as_object_iter(sync, "/rooms/invite")
        .into_iter()
        .filter_map(|(room_id, room)| {
            let events = room
                .pointer("/invite_state/events")
                .and_then(serde_json::Value::as_array)?;
            let inviter = events.iter().find_map(|ev| {
                let event_type = ev.get("type").and_then(serde_json::Value::as_str)?;
                let membership = ev
                    .pointer("/content/membership")
                    .and_then(serde_json::Value::as_str);
                if event_type == "m.room.member" && membership == Some("invite") {
                    ev.get("sender").and_then(serde_json::Value::as_str)
                } else {
                    None
                }
            })?;
            let matches = server_name_of(inviter) == Some(server_name);
            matches.then_some(room_id)
        })
        .collect()
}

/// Joined rooms whose room state carries `m.room.encryption` -- to be
/// refused and logged, never sent to (spec §5, M10).
pub fn encrypted_rooms(sync: &serde_json::Value) -> Vec<String> {
    as_object_iter(sync, "/rooms/join")
        .into_iter()
        .filter_map(|(room_id, room)| {
            let state_events = room
                .pointer("/state/events")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let timeline_events = room
                .pointer("/timeline/events")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let encrypted = state_events.iter().chain(timeline_events.iter()).any(|ev| {
                ev.get("type").and_then(serde_json::Value::as_str) == Some("m.room.encryption")
            });
            encrypted.then_some(room_id)
        })
        .collect()
}

/// Invited rooms whose stripped `invite_state` already carries
/// `m.room.encryption` -- refused rather than joined (spec §5/M10: "It
/// refuses encrypted rooms and logs them" applies to an invite's own
/// declared state up front, not only to rooms already joined).
pub fn encrypted_invites(sync: &serde_json::Value) -> Vec<String> {
    as_object_iter(sync, "/rooms/invite")
        .into_iter()
        .filter_map(|(room_id, room)| {
            let events = room
                .pointer("/invite_state/events")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let encrypted = events.iter().any(|ev| {
                ev.get("type").and_then(serde_json::Value::as_str) == Some("m.room.encryption")
            });
            encrypted.then_some(room_id)
        })
        .collect()
}

/// `"@localpart:server_name"` -> `Some("server_name")`. The server name
/// itself may contain a `:port` suffix, so only the *first* `:` (separating
/// localpart from server name) is significant.
pub fn server_name_of(user_id: &str) -> Option<&str> {
    user_id.split_once(':').map(|(_, server)| server)
}

/// True for an empty string or a literal dot-segment (`.`, `..`). Ported
/// from `crates/coordinator/src/auth/matrix.rs`'s function of the same name:
/// a WHATWG URL parser (both `reqwest`'s and any homeserver-facing proxy's)
/// normalizes `.`/`..` PATH SEGMENTS out of a request path before it's ever
/// sent, per RFC 3986 §5.2.4 -- so a room_id of exactly `..` (room ids are
/// homeserver-controlled, arriving via this adapter's own `/sync` poll)
/// could otherwise climb one path level of the broker-fronted URL and land
/// the request somewhere this adapter never intended. Percent-encoding
/// alone does not defend against this (a caller could still pass the raw
/// `..` through to a builder that forgets to encode, or a future builder
/// added without this check) -- this raw, pre-encoding check is the actual
/// defense; every URL builder in this crate calls it before building
/// anything.
pub fn is_unsafe_path_segment(s: &str) -> bool {
    s.is_empty() || s == "." || s == ".."
}

/// Spec §5 mapping: `signed_payload` and `idempotency_key` are both the
/// Matrix `event_id` -- the event_id is itself the thing M5's coordinator-side
/// verification fetches and checks, so the adapter asserts nothing beyond
/// naming it. The same `event_id` is `native_message_id`.
pub fn to_inbound(m: &MatrixMessage) -> Inbound {
    Inbound {
        conversation_ref: m.room_id.clone(),
        native_identity: m.sender.clone(),
        text: m.body.clone(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: m.event_id.clone(),
        ts: m.ts_ms,
        signed_payload: m.event_id.clone().into_bytes(),
        signed_request: None,
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        // The coordinator hands this back in `Redact` after it consumed a `/secret` message (spec §5.3).
        native_message_id: m.event_id.clone(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

/// `PUT /_matrix/client/v3/rooms/{room}/send/m.room.message/{txn}`, percent
/// encoding both path segments (M9: `txn = turn_id`, which is what makes a
/// redelivered `OutboundEnd` land on the exact same URL -- and therefore the
/// exact same homeserver-side idempotent transaction -- as the first).
///
/// `None` if either segment is [`is_unsafe_path_segment`] -- room_id comes
/// from the homeserver's own `/sync` (see that function's doc comment for
/// the attack this defends against); the caller must never build a request
/// from a `None`, only log and skip.
pub fn send_path(room_id: &str, txn_id: &str) -> Option<String> {
    if is_unsafe_path_segment(room_id) || is_unsafe_path_segment(txn_id) {
        return None;
    }
    Some(format!(
        "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
        utf8_percent_encode(room_id, NON_ALPHANUMERIC),
        utf8_percent_encode(txn_id, NON_ALPHANUMERIC),
    ))
}

/// `PUT /_matrix/client/v3/rooms/{room}/redact/{event}/{txn}` (secret-backends spec §5.3), percent-encoding all three
/// segments. `None` if any segment is [`is_unsafe_path_segment`] (room and event ids arrive from the homeserver and the
/// coordinator; same dot-segment defence as [`send_path`]). The caller must never build a request from a `None`.
pub fn redact_path(room_id: &str, event_id: &str, txn_id: &str) -> Option<String> {
    if is_unsafe_path_segment(room_id)
        || is_unsafe_path_segment(event_id)
        || is_unsafe_path_segment(txn_id)
    {
        return None;
    }
    Some(format!(
        "/_matrix/client/v3/rooms/{}/redact/{}/{}",
        utf8_percent_encode(room_id, NON_ALPHANUMERIC),
        utf8_percent_encode(event_id, NON_ALPHANUMERIC),
        utf8_percent_encode(txn_id, NON_ALPHANUMERIC),
    ))
}

/// The redaction's transaction id: one per event, so a redelivered `Redact` lands on the same homeserver-side idempotent
/// transaction (as M9 does for replies with `txn = turn_id`).
pub fn redaction_txn_id(event_id: &str) -> String {
    format!("kc-redact-{event_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BOT: &str = "@bot:kubeclaw.example";

    fn message_event(
        event_id: &str,
        sender: &str,
        msgtype: &str,
        body: &str,
        ts: i64,
    ) -> serde_json::Value {
        json!({
            "event_id": event_id,
            "sender": sender,
            "origin_server_ts": ts,
            "type": "m.room.message",
            "content": { "msgtype": msgtype, "body": body },
        })
    }

    fn sync_with_timeline(room_id: &str, events: Vec<serde_json::Value>) -> serde_json::Value {
        json!({
            "next_batch": "s1",
            "rooms": { "join": { room_id: { "timeline": { "events": events } } } },
        })
    }

    // ---- messages_from_sync ----

    #[test]
    fn the_bots_own_message_is_filtered_control_another_sender_kept() {
        let sync = sync_with_timeline(
            "!r:s",
            vec![
                message_event("$1", BOT, "m.text", "bot echo", 1),
                message_event("$2", "@alice:s", "m.text", "hi", 2),
            ],
        );
        let msgs = messages_from_sync(&sync, BOT);
        assert_eq!(msgs.len(), 1, "expected only alice's message: {msgs:?}");
        assert_eq!(msgs[0].event_id, "$2");
        assert_eq!(msgs[0].sender, "@alice:s");
    }

    #[test]
    fn m_notice_is_filtered_control_m_text_kept() {
        let sync = sync_with_timeline(
            "!r:s",
            vec![
                message_event("$1", "@alice:s", "m.notice", "a notice", 1),
                message_event("$2", "@alice:s", "m.text", "a real message", 2),
            ],
        );
        let msgs = messages_from_sync(&sync, BOT);
        assert_eq!(msgs.len(), 1, "expected only the m.text event: {msgs:?}");
        assert_eq!(msgs[0].event_id, "$2");
    }

    #[test]
    fn body_with_whitespace_and_markdown_is_preserved_byte_for_byte() {
        let body = "  leading and trailing whitespace, *markdown* _and_ `code`  \n";
        let sync = sync_with_timeline(
            "!r:s",
            vec![message_event("$1", "@alice:s", "m.text", body, 1)],
        );
        let msgs = messages_from_sync(&sync, BOT);
        assert_eq!(msgs[0].body, body);
    }

    #[test]
    fn a_25_event_timeline_keeps_20_and_they_are_the_latest() {
        let events: Vec<serde_json::Value> = (0..25)
            .map(|i| {
                message_event(
                    &format!("${i}"),
                    "@alice:s",
                    "m.text",
                    &format!("msg {i}"),
                    i,
                )
            })
            .collect();
        let sync = sync_with_timeline("!r:s", events);
        let msgs = messages_from_sync(&sync, BOT);
        assert_eq!(msgs.len(), BACKLOG_EVENTS_PER_ROOM);
        // Positive control: the kept ones are the tail (latest), not the head.
        assert_eq!(msgs.first().unwrap().event_id, "$5");
        assert_eq!(msgs.last().unwrap().event_id, "$24");
    }

    #[test]
    fn non_message_events_and_other_types_are_ignored() {
        let sync = sync_with_timeline(
            "!r:s",
            vec![
                json!({"event_id": "$1", "sender": "@alice:s", "origin_server_ts": 1, "type": "m.room.member", "content": {"membership": "join"}}),
                message_event("$2", "@alice:s", "m.text", "hi", 2),
            ],
        );
        let msgs = messages_from_sync(&sync, BOT);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].event_id, "$2");
    }

    // ---- invites_to_accept ----

    fn invite_sync(room_id: &str, inviter: &str) -> serde_json::Value {
        json!({
            "rooms": {
                "invite": {
                    room_id: {
                        "invite_state": {
                            "events": [
                                {"type": "m.room.member", "sender": inviter, "state_key": BOT, "content": {"membership": "invite"}},
                            ]
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn an_invite_from_the_same_server_is_accepted_a_foreign_one_refused() {
        let same_server = invite_sync("!same:kubeclaw.example", "@alice:kubeclaw.example");
        assert_eq!(
            invites_to_accept(&same_server, "kubeclaw.example"),
            vec!["!same:kubeclaw.example".to_string()]
        );

        let foreign = invite_sync("!foreign:other.example", "@mallory:other.example");
        assert_eq!(
            invites_to_accept(&foreign, "kubeclaw.example"),
            Vec::<String>::new(),
            "an invite from a non-matching server must be refused"
        );
    }

    #[test]
    fn invites_with_no_matching_member_event_are_ignored() {
        let sync = json!({
            "rooms": {
                "invite": {
                    "!r:s": {
                        "invite_state": {
                            "events": [
                                {"type": "m.room.name", "content": {"name": "some room"}},
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(invites_to_accept(&sync, "s"), Vec::<String>::new());
    }

    // ---- encrypted_rooms ----

    #[test]
    fn an_encrypted_room_is_detected_control_unencrypted_room_absent() {
        let sync = json!({
            "rooms": {
                "join": {
                    "!enc:s": {
                        "state": { "events": [ {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}} ] },
                        "timeline": { "events": [] },
                    },
                    "!plain:s": {
                        "state": { "events": [ {"type": "m.room.name", "content": {"name": "plain"}} ] },
                        "timeline": { "events": [] },
                    },
                }
            }
        });
        let rooms = encrypted_rooms(&sync);
        assert_eq!(rooms, vec!["!enc:s".to_string()]);
    }

    // ---- encrypted_invites ----

    #[test]
    fn an_encrypted_invite_is_detected_control_unencrypted_invite_absent() {
        let sync = json!({
            "rooms": {
                "invite": {
                    "!enc-invite:s": {
                        "invite_state": {
                            "events": [
                                {"type": "m.room.member", "sender": "@alice:s", "content": {"membership": "invite"}},
                                {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}},
                            ]
                        }
                    },
                    "!plain-invite:s": {
                        "invite_state": {
                            "events": [
                                {"type": "m.room.member", "sender": "@bob:s", "content": {"membership": "invite"}},
                            ]
                        }
                    },
                }
            }
        });
        assert_eq!(encrypted_invites(&sync), vec!["!enc-invite:s".to_string()]);
    }

    // ---- server_name_of ----

    #[test]
    fn server_name_of_extracts_the_domain_after_the_first_colon() {
        assert_eq!(server_name_of("@a:b.c"), Some("b.c"));
        assert_eq!(
            server_name_of("@alice:kubeclaw.example:8448"),
            Some("kubeclaw.example:8448")
        );
        assert_eq!(server_name_of("not-a-user-id"), None);
    }

    // ---- to_inbound ----

    #[test]
    fn to_inbound_maps_the_fields() {
        let m = MatrixMessage {
            room_id: "!r:s".to_string(),
            event_id: "$abc".to_string(),
            sender: "@alice:s".to_string(),
            body: "hello".to_string(),
            ts_ms: 12345,
        };
        let inbound = to_inbound(&m);
        assert_eq!(inbound.conversation_ref, "!r:s");
        assert_eq!(inbound.native_identity, "@alice:s");
        assert_eq!(inbound.text, "hello");
        assert_eq!(inbound.idempotency_key, "$abc");
        assert_eq!(inbound.signed_payload, b"$abc".to_vec());
        assert_eq!(inbound.ts, 12345);
        // Positive control: signed_payload really carries the event_id, not
        // something else that happens to also be non-empty.
        assert_eq!(inbound.signed_payload, m.event_id.into_bytes());
    }

    // ---- is_unsafe_path_segment ----

    #[test]
    fn dot_segments_and_empty_are_unsafe_control_a_normal_id_is_not() {
        assert!(is_unsafe_path_segment(""));
        assert!(is_unsafe_path_segment("."));
        assert!(is_unsafe_path_segment(".."));
        // Positive control: a normal room id, and a string that merely
        // contains a dot (not a whole dot-segment), are both safe.
        assert!(!is_unsafe_path_segment("!room:server"));
        assert!(!is_unsafe_path_segment("kubeclaw.example"));
    }

    // ---- send_path ----

    #[test]
    fn send_path_percent_encodes_the_room_and_txn() {
        let path = send_path("!room:server", "txn with spaces/slashes");
        assert_eq!(
            path,
            Some(
                "/_matrix/client/v3/rooms/%21room%3Aserver/send/m.room.message/txn%20with%20spaces%2Fslashes"
                    .to_string()
            )
        );
    }

    #[test]
    fn send_path_rejects_a_dot_dot_room_id_control_a_normal_room_id_succeeds() {
        assert_eq!(send_path("..", "turn-1"), None);
        // Positive control: an otherwise-identical call with a normal
        // room_id succeeds, proving the rejection above is specifically
        // about the dot-segment, not some other change to the inputs.
        assert!(send_path("!room:server", "turn-1").is_some());
    }

    // ---- native_message_id and redaction ----

    #[test]
    fn to_inbound_carries_the_event_id_as_the_native_message_id() {
        let m = MatrixMessage {
            room_id: "!r:s".to_string(),
            event_id: "$abc".to_string(),
            sender: "@alice:s".to_string(),
            body: "hello".to_string(),
            ts_ms: 1,
        };
        let inbound = to_inbound(&m);
        assert_eq!(inbound.native_message_id, "$abc");
        // positive control: the field really is the event id, not a constant that happens to be non-empty
        let other = to_inbound(&MatrixMessage {
            event_id: "$def".to_string(),
            ..m
        });
        assert_eq!(other.native_message_id, "$def");
    }

    #[test]
    fn redact_path_percent_encodes_all_three_segments() {
        assert_eq!(
            redact_path("!room:server", "$evt:server", "kc-redact-$evt:server"),
            Some(
                "/_matrix/client/v3/rooms/%21room%3Aserver/redact/%24evt%3Aserver/kc%2Dredact%2D%24evt%3Aserver"
                    .to_string()
            )
        );
    }

    #[test]
    fn redact_path_rejects_empty_and_dot_segments_control_a_normal_call_succeeds() {
        for (room, event, txn) in [
            ("..", "$e", "t"),
            ("!r:s", "", "t"),
            ("!r:s", "$e", "."),
            ("", "$e", "t"),
        ] {
            assert_eq!(
                redact_path(room, event, txn),
                None,
                "{room:?} {event:?} {txn:?}"
            );
        }
        assert!(redact_path("!r:s", "$e", "t").is_some());
    }

    #[test]
    fn the_redaction_txn_id_is_deterministic_per_event_so_a_redelivery_is_one_redaction() {
        assert_eq!(redaction_txn_id("$abc"), "kc-redact-$abc");
        assert_eq!(redaction_txn_id("$abc"), redaction_txn_id("$abc"));
        assert_ne!(redaction_txn_id("$abc"), redaction_txn_id("$def"));
    }
}
