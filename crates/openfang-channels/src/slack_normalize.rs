//! Pure Slack event normalizer for the workspace archive.
//!
//! Turns raw Slack message JSON (from Socket Mode events and from the
//! `conversations.history` / `conversations.replies` API) into
//! [`ArchiveEvent`]s. Live and pulled messages go through the same
//! [`normalize_message`] function, so both paths produce the same events.
//!
//! The timestamp, thread and conversation-kind helpers here are shared with
//! the bot adapter's event parser in [`crate::slack`].

use chrono::{DateTime, Utc};
use openfang_types::slack_archive::{
    ts_to_unix, ArchiveConversation, ArchiveEvent, ArchiveFile, ArchiveMessage, ConversationKind,
};
use serde_json::Value;

/// Thread parent ts of a message: `msg.thread_ts`, falling back to
/// `event.thread_ts`. None for a top-level message.
///
/// For a plain message event pass the same value as `msg` and `event`; for a
/// `message_changed` event pass the inner message as `msg`.
pub fn message_thread_ts<'a>(msg: &'a Value, event: &'a Value) -> Option<&'a str> {
    msg["thread_ts"]
        .as_str()
        .or_else(|| event["thread_ts"].as_str())
}

/// Own ts of a possibly edited message: `msg.ts`, falling back to `event.ts`.
///
/// For a plain message event pass the same value as `msg` and `event`; for a
/// `message_changed` event pass the inner message as `msg`.
pub fn message_ts<'a>(msg: &'a Value, event: &'a Value) -> Option<&'a str> {
    msg["ts"].as_str().or_else(|| event["ts"].as_str())
}

/// Convert a Slack ts ("1700000000.123456") to a UTC time, to the second.
/// Falls back to the current time when the ts cannot be parsed.
pub fn ts_to_datetime(ts: &str) -> DateTime<Utc> {
    ts_to_unix(ts)
        .and_then(|epoch| DateTime::from_timestamp(epoch, 0))
        .unwrap_or_else(Utc::now)
}

/// Kind of a conversation from a message event's `channel_type`.
///
/// "im" → Im, "mpim" → Mpim, "group" → Private, any other value → Channel.
/// When `channel_type` is absent, the channel ID prefix decides:
/// 'D' → Im, otherwise Channel.
pub fn conversation_kind(channel_type: Option<&str>, channel_id: &str) -> ConversationKind {
    match channel_type {
        Some("im") => ConversationKind::Im,
        Some("mpim") => ConversationKind::Mpim,
        Some("group") => ConversationKind::Private,
        Some(_) => ConversationKind::Channel,
        None if channel_id.starts_with('D') => ConversationKind::Im,
        None => ConversationKind::Channel,
    }
}

/// Normalize a Socket Mode `events_api` `event` object.
///
/// Only `message` events that carry a `channel` are handled; everything
/// else yields an empty Vec. Returns at most one event. Conversations are
/// not emitted here: events carry no conversation name, so discovery is
/// done by listing conversations.
pub fn normalize_event(event: &Value) -> Vec<ArchiveEvent> {
    if event["type"].as_str() != Some("message") {
        return Vec::new();
    }
    let Some(channel) = event["channel"].as_str() else {
        return Vec::new();
    };
    normalize_message(channel, event).into_iter().collect()
}

/// Normalize one Slack message object in conversation `conversation_id`.
///
/// Accepts a message from `conversations.history` / `conversations.replies`
/// or the `event` object of a message event. Plain, bot, file-share and
/// thread-broadcast messages become [`ArchiveEvent::UpsertMessage`];
/// `message_changed` becomes [`ArchiveEvent::EditMessage`];
/// `message_deleted` becomes [`ArchiveEvent::DeleteMessage`]. Every other
/// subtype (joins, leaves, topic changes, pins, ...) and any message
/// without the needed ts yields None.
pub fn normalize_message(conversation_id: &str, raw: &Value) -> Option<ArchiveEvent> {
    match raw["subtype"].as_str() {
        None | Some("bot_message") | Some("file_share") | Some("thread_broadcast") => {
            upsert_message(conversation_id, raw)
        }
        Some("message_changed") => edit_message(conversation_id, raw),
        Some("message_deleted") => delete_message(conversation_id, raw),
        Some(_) => None,
    }
}

/// Normalize a `users.conversations` item.
///
/// Kind: `is_im` → Im, `is_mpim` → Mpim, `is_private` or `is_group` →
/// Private, else Channel. Name: the other user's ID (`user`) for IMs, the
/// `name` otherwise. None if `id` is missing.
pub fn conversation_from_raw(raw: &Value) -> Option<ArchiveConversation> {
    let id = raw["id"].as_str()?;
    let flag = |key: &str| raw[key].as_bool().unwrap_or(false);
    let kind = if flag("is_im") {
        ConversationKind::Im
    } else if flag("is_mpim") {
        ConversationKind::Mpim
    } else if flag("is_private") || flag("is_group") {
        ConversationKind::Private
    } else {
        ConversationKind::Channel
    };
    let name_key = if kind == ConversationKind::Im {
        "user"
    } else {
        "name"
    };
    Some(ArchiveConversation {
        id: id.to_string(),
        kind,
        name: raw[name_key].as_str().unwrap_or("").to_string(),
    })
}

/// Build an upsert for a stored message. None if `ts` is missing.
fn upsert_message(conversation_id: &str, raw: &Value) -> Option<ArchiveEvent> {
    let ts = raw["ts"].as_str()?;
    let is_bot = raw["subtype"].as_str() == Some("bot_message") || raw.get("bot_id").is_some();
    let bot_name = if is_bot {
        raw["username"]
            .as_str()
            .or_else(|| raw["bot_profile"]["name"].as_str())
            .map(str::to_string)
    } else {
        None
    };
    Some(ArchiveEvent::UpsertMessage(ArchiveMessage {
        conversation_id: conversation_id.to_string(),
        ts: ts.to_string(),
        thread_ts: message_thread_ts(raw, raw).map(str::to_string),
        user_id: raw["user"].as_str().map(str::to_string),
        text: raw["text"].as_str().unwrap_or("").to_string(),
        is_bot,
        bot_name,
        edited_ts: raw["edited"]["ts"].as_str().map(str::to_string),
        files: files(raw),
    }))
}

/// Build an edit from a `message_changed` event. The ts is the inner
/// message's own ts, falling back to `previous_message.ts`.
fn edit_message(conversation_id: &str, raw: &Value) -> Option<ArchiveEvent> {
    let message = &raw["message"];
    let ts = message["ts"]
        .as_str()
        .or_else(|| raw["previous_message"]["ts"].as_str())?;
    Some(ArchiveEvent::EditMessage {
        conversation_id: conversation_id.to_string(),
        ts: ts.to_string(),
        text: message["text"].as_str().unwrap_or("").to_string(),
        edited_ts: message["edited"]["ts"].as_str().map(str::to_string),
    })
}

/// Build a delete from a `message_deleted` event. The ts is `deleted_ts`,
/// falling back to `previous_message.ts`.
fn delete_message(conversation_id: &str, raw: &Value) -> Option<ArchiveEvent> {
    let ts = raw["deleted_ts"]
        .as_str()
        .or_else(|| raw["previous_message"]["ts"].as_str())?;
    Some(ArchiveEvent::DeleteMessage {
        conversation_id: conversation_id.to_string(),
        ts: ts.to_string(),
    })
}

/// File metadata from a message's `files` array (empty if there is none).
fn files(raw: &Value) -> Vec<ArchiveFile> {
    let Some(items) = raw["files"].as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|f| ArchiveFile {
            name: f["name"].as_str().unwrap_or("").to_string(),
            filetype: f["filetype"]
                .as_str()
                .or_else(|| f["mimetype"].as_str())
                .unwrap_or("")
                .to_string(),
            permalink: f["permalink"].as_str().unwrap_or("").to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CH: &str = "C0123ABCD";

    #[allow(clippy::too_many_arguments)]
    fn msg(
        ts: &str,
        thread_ts: Option<&str>,
        user: Option<&str>,
        text: &str,
        is_bot: bool,
        bot_name: Option<&str>,
        edited_ts: Option<&str>,
        files: Vec<ArchiveFile>,
    ) -> Option<ArchiveEvent> {
        Some(ArchiveEvent::UpsertMessage(ArchiveMessage {
            conversation_id: CH.to_string(),
            ts: ts.to_string(),
            thread_ts: thread_ts.map(str::to_string),
            user_id: user.map(str::to_string),
            text: text.to_string(),
            is_bot,
            bot_name: bot_name.map(str::to_string),
            edited_ts: edited_ts.map(str::to_string),
            files,
        }))
    }

    fn file(name: &str, filetype: &str, permalink: &str) -> ArchiveFile {
        ArchiveFile {
            name: name.to_string(),
            filetype: filetype.to_string(),
            permalink: permalink.to_string(),
        }
    }

    fn edit(ts: &str, text: &str, edited_ts: Option<&str>) -> Option<ArchiveEvent> {
        Some(ArchiveEvent::EditMessage {
            conversation_id: CH.to_string(),
            ts: ts.to_string(),
            text: text.to_string(),
            edited_ts: edited_ts.map(str::to_string),
        })
    }

    fn delete(ts: &str) -> Option<ArchiveEvent> {
        Some(ArchiveEvent::DeleteMessage {
            conversation_id: CH.to_string(),
            ts: ts.to_string(),
        })
    }

    /// Table of (case name, raw Slack payload, expected normalized event).
    fn message_cases() -> Vec<(&'static str, Value, Option<ArchiveEvent>)> {
        vec![
            (
                "plain history message",
                json!({
                    "type": "message", "user": "U111", "text": "hello world",
                    "ts": "1700000000.000100", "team": "T1",
                    "blocks": [{"type": "rich_text", "block_id": "abc", "elements": []}]
                }),
                msg(
                    "1700000000.000100",
                    None,
                    Some("U111"),
                    "hello world",
                    false,
                    None,
                    None,
                    vec![],
                ),
            ),
            (
                "plain message event with channel and edited",
                json!({
                    "type": "message", "channel": CH, "user": "U111", "text": "fixed typo",
                    "ts": "1700000000.000200", "event_ts": "1700000000.000200",
                    "channel_type": "channel",
                    "edited": {"user": "U111", "ts": "1700000050.000000"}
                }),
                msg(
                    "1700000000.000200",
                    None,
                    Some("U111"),
                    "fixed typo",
                    false,
                    None,
                    Some("1700000050.000000"),
                    vec![],
                ),
            ),
            (
                "thread parent from history",
                json!({
                    "type": "message", "user": "U111", "text": "parent",
                    "ts": "1700000000.000300", "thread_ts": "1700000000.000300",
                    "reply_count": 2, "reply_users": ["U222"], "latest_reply": "1700000100.000000"
                }),
                msg(
                    "1700000000.000300",
                    Some("1700000000.000300"),
                    Some("U111"),
                    "parent",
                    false,
                    None,
                    None,
                    vec![],
                ),
            ),
            (
                "thread reply from replies",
                json!({
                    "type": "message", "user": "U222", "text": "a reply",
                    "ts": "1700000100.000000", "thread_ts": "1700000000.000300",
                    "parent_user_id": "U111"
                }),
                msg(
                    "1700000100.000000",
                    Some("1700000000.000300"),
                    Some("U222"),
                    "a reply",
                    false,
                    None,
                    None,
                    vec![],
                ),
            ),
            (
                "thread_broadcast stored as normal message",
                json!({
                    "type": "message", "subtype": "thread_broadcast", "user": "U222",
                    "text": "also to channel", "ts": "1700000200.000000",
                    "thread_ts": "1700000000.000300", "root": {"ts": "1700000000.000300"}
                }),
                msg(
                    "1700000200.000000",
                    Some("1700000000.000300"),
                    Some("U222"),
                    "also to channel",
                    false,
                    None,
                    None,
                    vec![],
                ),
            ),
            (
                "bot_message subtype with username",
                json!({
                    "type": "message", "subtype": "bot_message", "text": "Deploy finished",
                    "ts": "1700000300.000000", "bot_id": "B999", "username": "deploybot",
                    "bot_profile": {"id": "B999", "name": "Deploy App"}
                }),
                msg(
                    "1700000300.000000",
                    None,
                    None,
                    "Deploy finished",
                    true,
                    Some("deploybot"),
                    None,
                    vec![],
                ),
            ),
            (
                "bot_message subtype without bot_id falls back to bot_profile.name",
                json!({
                    "type": "message", "subtype": "bot_message", "text": "ping",
                    "ts": "1700000301.000000", "bot_profile": {"name": "Pinger"}
                }),
                msg(
                    "1700000301.000000",
                    None,
                    None,
                    "ping",
                    true,
                    Some("Pinger"),
                    None,
                    vec![],
                ),
            ),
            (
                "app message with bot_id and user, no subtype",
                json!({
                    "type": "message", "user": "U0BOTUSER", "text": "I am an app",
                    "ts": "1700000400.000000", "bot_id": "B777", "app_id": "A777",
                    "bot_profile": {"id": "B777", "name": "Helper", "app_id": "A777"}
                }),
                msg(
                    "1700000400.000000",
                    None,
                    Some("U0BOTUSER"),
                    "I am an app",
                    true,
                    Some("Helper"),
                    None,
                    vec![],
                ),
            ),
            (
                "file_share with text",
                json!({
                    "type": "message", "subtype": "file_share", "user": "U111",
                    "text": "see attached", "ts": "1700000500.000000", "upload": true,
                    "files": [
                        {"id": "F1", "name": "report.pdf", "filetype": "pdf",
                         "mimetype": "application/pdf",
                         "permalink": "https://x.slack.com/files/U111/F1/report.pdf",
                         "url_private": "https://files.slack.com/secret"},
                        {"id": "F2", "name": "blob", "mimetype": "image/png",
                         "permalink": "https://x.slack.com/files/U111/F2/blob"}
                    ]
                }),
                msg(
                    "1700000500.000000",
                    None,
                    Some("U111"),
                    "see attached",
                    false,
                    None,
                    None,
                    vec![
                        file(
                            "report.pdf",
                            "pdf",
                            "https://x.slack.com/files/U111/F1/report.pdf",
                        ),
                        file(
                            "blob",
                            "image/png",
                            "https://x.slack.com/files/U111/F2/blob",
                        ),
                    ],
                ),
            ),
            (
                "files without subtype and empty text kept",
                json!({
                    "type": "message", "user": "U111", "text": "", "ts": "1700000600.000000",
                    "files": [{"id": "F3", "name": "pic.jpg", "filetype": "jpg",
                               "permalink": "https://x.slack.com/files/U111/F3/pic.jpg"}]
                }),
                msg(
                    "1700000600.000000",
                    None,
                    Some("U111"),
                    "",
                    false,
                    None,
                    None,
                    vec![file(
                        "pic.jpg",
                        "jpg",
                        "https://x.slack.com/files/U111/F3/pic.jpg",
                    )],
                ),
            ),
            (
                "message_changed top-level",
                json!({
                    "type": "message", "subtype": "message_changed", "hidden": true,
                    "channel": CH, "ts": "1700000700.000000", "event_ts": "1700000700.000000",
                    "message": {
                        "type": "message", "user": "U111", "text": "edited text",
                        "ts": "1700000000.000100",
                        "edited": {"user": "U111", "ts": "1700000700.000000"}
                    },
                    "previous_message": {"type": "message", "user": "U111", "text": "hello world", "ts": "1700000000.000100"}
                }),
                edit(
                    "1700000000.000100",
                    "edited text",
                    Some("1700000700.000000"),
                ),
            ),
            (
                "message_changed of thread reply uses inner ts, not event ts or thread_ts",
                json!({
                    "type": "message", "subtype": "message_changed", "hidden": true,
                    "channel": CH, "ts": "1700000800.000000", "event_ts": "1700000800.000000",
                    "message": {
                        "type": "message", "user": "U222", "text": "reply edited",
                        "ts": "1700000100.000000", "thread_ts": "1700000000.000300",
                        "edited": {"user": "U222", "ts": "1700000800.000000"}
                    },
                    "previous_message": {"type": "message", "user": "U222", "text": "a reply",
                        "ts": "1700000100.000000", "thread_ts": "1700000000.000300"}
                }),
                edit(
                    "1700000100.000000",
                    "reply edited",
                    Some("1700000800.000000"),
                ),
            ),
            (
                "message_deleted",
                json!({
                    "type": "message", "subtype": "message_deleted", "hidden": true,
                    "channel": CH, "ts": "1700000900.000000", "deleted_ts": "1700000000.000100",
                    "event_ts": "1700000900.000000",
                    "previous_message": {"type": "message", "user": "U111", "text": "hello world", "ts": "1700000000.000100"}
                }),
                delete("1700000000.000100"),
            ),
            (
                "message_deleted of thread reply",
                json!({
                    "type": "message", "subtype": "message_deleted", "hidden": true,
                    "channel": CH, "ts": "1700000901.000000", "deleted_ts": "1700000100.000000",
                    "thread_ts": "1700000000.000300",
                    "previous_message": {"type": "message", "user": "U222", "text": "a reply",
                        "ts": "1700000100.000000", "thread_ts": "1700000000.000300"}
                }),
                delete("1700000100.000000"),
            ),
            (
                "channel_join skipped",
                json!({"type": "message", "subtype": "channel_join", "user": "U333",
                       "text": "<@U333> has joined the channel", "ts": "1700001000.000000"}),
                None,
            ),
            (
                "channel_leave skipped",
                json!({"type": "message", "subtype": "channel_leave", "user": "U333",
                       "text": "<@U333> has left the channel", "ts": "1700001001.000000"}),
                None,
            ),
            (
                "channel_topic skipped",
                json!({"type": "message", "subtype": "channel_topic", "user": "U111",
                       "topic": "new topic", "text": "set the channel topic: new topic",
                       "ts": "1700001002.000000"}),
                None,
            ),
            (
                "channel_purpose skipped",
                json!({"type": "message", "subtype": "channel_purpose", "user": "U111",
                       "purpose": "p", "text": "set the channel purpose: p", "ts": "1700001003.000000"}),
                None,
            ),
            (
                "channel_name skipped",
                json!({"type": "message", "subtype": "channel_name", "user": "U111",
                       "old_name": "a", "name": "b", "text": "renamed", "ts": "1700001004.000000"}),
                None,
            ),
            (
                "pinned_item skipped",
                json!({"type": "message", "subtype": "pinned_item", "user": "U111",
                       "text": "pinned a message", "ts": "1700001005.000000"}),
                None,
            ),
        ]
    }

    #[test]
    fn normalize_message_table() {
        for (name, raw, expected) in message_cases() {
            assert_eq!(normalize_message(CH, &raw), expected, "case: {name}");
        }
    }

    #[test]
    fn normalize_event_message_events_match_normalize_message() {
        for (name, raw, expected) in message_cases() {
            let mut event = raw.clone();
            event["channel"] = json!(CH);
            let got = normalize_event(&event);
            assert_eq!(
                got,
                expected.into_iter().collect::<Vec<_>>(),
                "case: {name}"
            );
        }
    }

    #[test]
    fn normalize_event_non_message_or_no_channel_is_empty() {
        let cases = [
            json!({"type": "app_mention", "channel": CH, "user": "U1", "text": "<@UBOT> hi", "ts": "1700000000.000100"}),
            json!({"type": "reaction_added", "user": "U1", "reaction": "thumbsup",
                   "item": {"type": "message", "channel": CH, "ts": "1700000000.000100"}}),
            json!({"type": "channel_created", "channel": {"id": "C9", "name": "new"}}),
            json!({"type": "message", "user": "U1", "text": "no channel", "ts": "1700000000.000100"}),
        ];
        for c in cases {
            assert!(normalize_event(&c).is_empty(), "expected empty for {c}");
        }
    }

    #[test]
    fn normalize_event_uses_event_channel_as_conversation_id() {
        let event = json!({
            "type": "message", "channel": "D0DM1", "channel_type": "im", "user": "U1",
            "text": "dm", "ts": "1700000000.000100", "event_ts": "1700000000.000100"
        });
        let got = normalize_event(&event);
        assert_eq!(got.len(), 1);
        match &got[0] {
            ArchiveEvent::UpsertMessage(m) => assert_eq!(m.conversation_id, "D0DM1"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn missing_ts_yields_none() {
        let raw = json!({"type": "message", "user": "U1", "text": "x"});
        assert_eq!(normalize_message(CH, &raw), None);
    }

    #[test]
    fn conversation_from_raw_table() {
        let conv = |id: &str, kind, name: &str| {
            Some(ArchiveConversation {
                id: id.to_string(),
                kind,
                name: name.to_string(),
            })
        };
        let cases = vec![
            (
                json!({"id": "C1", "name": "general", "is_channel": true, "is_group": false,
                       "is_im": false, "is_mpim": false, "is_private": false, "is_member": true}),
                conv("C1", ConversationKind::Channel, "general"),
            ),
            (
                json!({"id": "G1", "name": "secret", "is_channel": false, "is_group": false,
                       "is_im": false, "is_mpim": false, "is_private": true}),
                conv("G1", ConversationKind::Private, "secret"),
            ),
            (
                json!({"id": "G2", "name": "legacy-private", "is_group": true}),
                conv("G2", ConversationKind::Private, "legacy-private"),
            ),
            (
                json!({"id": "D1", "is_im": true, "user": "U555", "is_user_deleted": false}),
                conv("D1", ConversationKind::Im, "U555"),
            ),
            (
                json!({"id": "G3", "name": "mpdm-alice--bob--carol-1", "is_channel": false,
                       "is_group": true, "is_im": false, "is_mpim": true, "is_private": true}),
                conv("G3", ConversationKind::Mpim, "mpdm-alice--bob--carol-1"),
            ),
            (json!({"name": "no-id"}), None),
        ];
        for (raw, expected) in cases {
            assert_eq!(conversation_from_raw(&raw), expected, "raw: {raw}");
        }
    }

    // ---- Equivalence with the pre-refactor inline logic of parse_slack_event (18cda9e) ----

    fn old_ts<'a>(event: &'a Value, msg_data: &'a Value, is_edit: bool) -> &'a str {
        if is_edit {
            msg_data["ts"]
                .as_str()
                .unwrap_or(event["ts"].as_str().unwrap_or("0"))
        } else {
            event["ts"].as_str().unwrap_or("0")
        }
    }

    fn old_timestamp_secs(ts: &str) -> Option<i64> {
        ts.split('.')
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .and_then(|epoch| chrono::DateTime::from_timestamp(epoch, 0))
            .map(|d| d.timestamp())
    }

    fn old_thread_ts<'a>(event: &'a Value, msg_data: &'a Value) -> Option<&'a str> {
        msg_data["thread_ts"]
            .as_str()
            .or_else(|| event["thread_ts"].as_str())
    }

    fn old_is_group(event: &Value, channel: &str) -> bool {
        match event["channel_type"].as_str() {
            Some(ct) => ct != "im",
            None => !channel.starts_with('D'),
        }
    }

    #[test]
    fn bot_adapter_helpers_match_old_inline_logic() {
        let events = vec![
            json!({"type": "message", "channel": "C1", "user": "U1", "text": "a", "ts": "1700000000.000100", "channel_type": "channel"}),
            json!({"type": "message", "channel": "C1", "user": "U1", "text": "a", "ts": "1700000000.000100", "thread_ts": "1699999999.000001"}),
            json!({"type": "message", "channel": "D1", "user": "U1", "text": "a", "ts": "1700000000.000100"}),
            json!({"type": "message", "channel": "D1", "user": "U1", "text": "a", "ts": "1700000000.000100", "channel_type": "im"}),
            json!({"type": "message", "channel": "G1", "user": "U1", "text": "a", "ts": "1700000000.000100", "channel_type": "group"}),
            json!({"type": "message", "channel": "G1", "user": "U1", "text": "a", "ts": "1700000000.000100", "channel_type": "mpim"}),
            json!({"type": "message", "channel": "C1", "user": "U1", "text": "a", "ts": "1700000000.000100", "channel_type": "app_home"}),
            json!({"type": "message", "channel": "D1", "user": "U1", "text": "a", "ts": "1700000000.000100", "channel_type": "channel"}),
            json!({"type": "message", "channel": "C1", "user": "U1", "text": "a", "channel_type": ""}),
            json!({"type": "message", "channel": "C1", "user": "U1", "text": "a", "ts": "not-a-ts"}),
            json!({"type": "message", "channel": "C1", "user": "U1", "text": "a", "ts": "1700000000"}),
            json!({"type": "message", "channel": "C1", "user": "U1", "text": "a", "ts": 1700000000}),
            json!({"type": "message", "subtype": "message_changed", "channel": "C1", "ts": "1700000700.000000",
                   "message": {"user": "U1", "text": "e", "ts": "1700000000.000100"}}),
            json!({"type": "message", "subtype": "message_changed", "channel": "C1", "ts": "1700000700.000000",
                   "message": {"user": "U1", "text": "e"}}),
            json!({"type": "message", "subtype": "message_changed", "channel": "C1",
                   "message": {"user": "U1", "text": "e"}}),
            json!({"type": "message", "subtype": "message_changed", "channel": "C1", "ts": "1700000700.000000",
                   "thread_ts": "1600000000.000000",
                   "message": {"user": "U1", "text": "e", "ts": "1700000100.000000", "thread_ts": "1700000000.000300"}}),
            json!({"type": "message", "subtype": "message_changed", "channel": "C1", "ts": "1700000700.000000",
                   "thread_ts": "1600000000.000000",
                   "message": {"user": "U1", "text": "e", "ts": "1700000100.000000"}}),
            json!({"type": "message", "subtype": "message_changed", "channel": "D1", "ts": "1700000700.000000",
                   "message": {"user": "U1", "text": "e", "ts": "x.y"}}),
        ];
        for event in &events {
            let is_edit = event["subtype"].as_str() == Some("message_changed");
            let msg_data = if is_edit { &event["message"] } else { event };
            let channel = event["channel"].as_str().unwrap();

            let old = old_ts(event, msg_data, is_edit);
            let new = message_ts(msg_data, event).unwrap_or("0");
            assert_eq!(new, old, "ts for {event}");

            if let Some(secs) = old_timestamp_secs(old) {
                assert_eq!(
                    ts_to_datetime(new).timestamp(),
                    secs,
                    "timestamp for {event}"
                );
            } else {
                // Old code fell back to Utc::now(); the new helper must too.
                let now = chrono::Utc::now().timestamp();
                assert!(
                    (ts_to_datetime(new).timestamp() - now).abs() <= 5,
                    "now-fallback for {event}"
                );
            }

            let old_thread = old_thread_ts(event, msg_data);
            assert_eq!(
                message_thread_ts(msg_data, event),
                old_thread,
                "real_thread_ts for {event}"
            );
            let old_thread_id = old_thread
                .map(str::to_string)
                .or_else(|| Some(old.to_string()));
            let new_thread_id = message_thread_ts(msg_data, event)
                .map(str::to_string)
                .or_else(|| Some(new.to_string()));
            assert_eq!(new_thread_id, old_thread_id, "thread_id for {event}");

            let new_is_group =
                conversation_kind(event["channel_type"].as_str(), channel) != ConversationKind::Im;
            assert_eq!(
                new_is_group,
                old_is_group(event, channel),
                "is_group for {event}"
            );
        }
    }

    #[test]
    fn conversation_kind_table() {
        let cases = [
            (Some("im"), "D1", ConversationKind::Im),
            (Some("im"), "C1", ConversationKind::Im),
            (Some("mpim"), "G1", ConversationKind::Mpim),
            (Some("group"), "G1", ConversationKind::Private),
            (Some("channel"), "C1", ConversationKind::Channel),
            (Some("channel"), "D1", ConversationKind::Channel),
            (None, "D1", ConversationKind::Im),
            (None, "C1", ConversationKind::Channel),
            (None, "G1", ConversationKind::Channel),
        ];
        for (ct, id, expected) in cases {
            assert_eq!(conversation_kind(ct, id), expected, "{ct:?} {id}");
        }
    }
}
