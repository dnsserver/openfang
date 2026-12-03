//! Shared types for the Slack workspace archive.
//!
//! These form the contract between the Slack ingestion code, the archive
//! store, and the kernel tools that search it.

use serde::{Deserialize, Serialize};

/// Kind of Slack conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationKind {
    /// Public channel.
    Channel,
    /// Private channel.
    Private,
    /// Direct message (1:1).
    Im,
    /// Multi-person direct message.
    Mpim,
}

impl ConversationKind {
    /// Stable string form, matching the serde representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::Private => "private",
            Self::Im => "im",
            Self::Mpim => "mpim",
        }
    }

    /// Parse the string form produced by [`ConversationKind::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "channel" => Some(Self::Channel),
            "private" => Some(Self::Private),
            "im" => Some(Self::Im),
            "mpim" => Some(Self::Mpim),
            _ => None,
        }
    }
}

/// A Slack conversation (channel, private channel, DM or group DM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveConversation {
    /// Slack conversation ID.
    pub id: String,
    /// Conversation kind.
    pub kind: ConversationKind,
    /// Display name (channel name, or a derived name for DMs).
    pub name: String,
}

/// A Slack user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveUser {
    /// Slack user ID.
    pub id: String,
    /// Username handle.
    pub handle: String,
    /// Display name.
    pub display_name: String,
    /// Whether the user is a bot.
    pub is_bot: bool,
}

/// A file attached to a message (metadata only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveFile {
    /// File name.
    pub name: String,
    /// Slack file type (e.g. "pdf", "png").
    pub filetype: String,
    /// Permalink to the file in Slack.
    pub permalink: String,
}

/// An archived Slack message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveMessage {
    /// Conversation the message belongs to.
    pub conversation_id: String,
    /// Slack ts, e.g. "1700000000.123456".
    pub ts: String,
    /// Parent ts for replies; None for top-level; equals `ts` for a thread parent.
    pub thread_ts: Option<String>,
    /// Author user ID, if any.
    pub user_id: Option<String>,
    /// Message text.
    pub text: String,
    /// Whether the message was posted by a bot.
    pub is_bot: bool,
    /// Bot name, for bot messages.
    pub bot_name: Option<String>,
    /// Slack ts of the last edit, if edited.
    pub edited_ts: Option<String>,
    /// Attached files.
    pub files: Vec<ArchiveFile>,
}

/// A change to apply to the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveEvent {
    /// Insert or replace a message.
    UpsertMessage(ArchiveMessage),
    /// Update the text of an existing message.
    EditMessage {
        conversation_id: String,
        ts: String,
        text: String,
        edited_ts: Option<String>,
    },
    /// Delete a message.
    DeleteMessage { conversation_id: String, ts: String },
    /// Insert or replace a conversation.
    UpsertConversation(ArchiveConversation),
    /// Insert or replace a user.
    UpsertUser(ArchiveUser),
}

/// Filters for searching the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchFilters {
    /// Full-text query; empty = no full-text filter, newest first.
    pub query: String,
    /// Inclusive lower bound, unix seconds.
    pub since: Option<i64>,
    /// Exclusive upper bound, unix seconds.
    pub until: Option<i64>,
    /// Restrict to these conversation IDs (empty = all).
    pub conversation_ids: Vec<String>,
    /// Restrict to these conversation kinds (empty = all).
    pub kinds: Vec<ConversationKind>,
    /// Restrict to these author user IDs (empty = all).
    pub author_ids: Vec<String>,
    /// Restrict to one thread (parent ts).
    pub thread_ts: Option<String>,
    /// Whether to include bot messages.
    pub include_bots: bool,
    /// Maximum number of hits.
    pub limit: usize,
}

impl Default for SearchFilters {
    fn default() -> Self {
        Self {
            query: String::new(),
            since: None,
            until: None,
            conversation_ids: Vec::new(),
            kinds: Vec::new(),
            author_ids: Vec::new(),
            thread_ts: None,
            include_bots: false,
            limit: 50,
        }
    }
}

/// A search result: a message with resolved conversation and author context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageHit {
    /// The matching message.
    pub message: ArchiveMessage,
    /// Name of the message's conversation.
    pub conversation_name: String,
    /// Kind of the message's conversation.
    pub conversation_kind: ConversationKind,
    /// Resolved author display name, if known.
    pub author_name: Option<String>,
    /// Permalink to the message, if known.
    pub permalink: Option<String>,
}

/// A stored summary covering a date window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveSummary {
    /// Summary row ID.
    pub id: i64,
    /// Window start date, YYYY-MM-DD.
    pub window_start: String,
    /// Window end date, YYYY-MM-DD, inclusive.
    pub window_end: String,
    /// Creation time, RFC 3339.
    pub created_at: String,
    /// Summary body in Markdown.
    pub markdown: String,
}

/// Row counts in the archive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveCounts {
    /// Number of conversations.
    pub conversations: u64,
    /// Number of messages.
    pub messages: u64,
    /// Number of users.
    pub users: u64,
    /// Number of summaries.
    pub summaries: u64,
}

/// Parse the integer seconds part of a Slack ts ("1700000000.123456" -> 1700000000).
pub fn ts_to_unix(ts: &str) -> Option<i64> {
    ts.split('.').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{KernelConfig, SlackArchiveConfig};

    const KINDS: [ConversationKind; 4] = [
        ConversationKind::Channel,
        ConversationKind::Private,
        ConversationKind::Im,
        ConversationKind::Mpim,
    ];

    #[test]
    fn conversation_kind_as_str_parse_round_trip() {
        for k in KINDS {
            assert_eq!(ConversationKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(ConversationKind::parse("bogus"), None);
        assert_eq!(ConversationKind::parse("Channel"), None);
    }

    #[test]
    fn conversation_kind_serde_matches_as_str() {
        for k in KINDS {
            let json = serde_json::to_string(&k).unwrap();
            assert_eq!(json, format!("\"{}\"", k.as_str()));
            let back: ConversationKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, k);
        }
    }

    #[test]
    fn ts_to_unix_cases() {
        assert_eq!(ts_to_unix("1700000000.123456"), Some(1_700_000_000));
        assert_eq!(ts_to_unix("1700000000"), Some(1_700_000_000));
        assert_eq!(ts_to_unix(""), None);
        assert_eq!(ts_to_unix("abc"), None);
    }

    #[test]
    fn search_filters_defaults() {
        let d = SearchFilters::default();
        assert_eq!(d.limit, 50);
        assert!(!d.include_bots);
        assert!(d.query.is_empty());
        assert!(d.conversation_ids.is_empty() && d.kinds.is_empty() && d.author_ids.is_empty());
        assert!(d.since.is_none() && d.until.is_none() && d.thread_ts.is_none());
        let parsed: SearchFilters = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, d);
    }

    #[test]
    fn kernel_config_without_slack_archive_uses_defaults() {
        let cfg: KernelConfig = toml::from_str("").unwrap();
        let a = &cfg.slack_archive;
        assert!(!a.enabled);
        assert_eq!(a.user_token_env, "SLACK_USER_TOKEN");
        assert_eq!(a.app_token_env, "SLACK_ARCHIVE_APP_TOKEN");
        assert!(a.db_path.is_none());
        assert!(a.exclude_channels.is_empty());
        assert_eq!(a.backfill_days, 30);
        assert_eq!(a.retention_days, 365);
        assert!(format!("{:?}", KernelConfig::default()).contains("slack_archive"));
    }

    #[test]
    fn kernel_config_slack_archive_parses_and_round_trips() {
        let src = "[slack_archive]\nenabled = true\nexclude_channels = [\"C1\"]\nbackfill_days = 7\n";
        let cfg: KernelConfig = toml::from_str(src).unwrap();
        let a = &cfg.slack_archive;
        assert!(a.enabled);
        assert_eq!(a.exclude_channels, vec!["C1".to_string()]);
        assert_eq!(a.backfill_days, 7);
        assert_eq!(a.retention_days, 365);
        assert_eq!(a.user_token_env, "SLACK_USER_TOKEN");

        let out = toml::to_string(&cfg).unwrap();
        let back: KernelConfig = toml::from_str(&out).unwrap();
        let b = &back.slack_archive;
        assert!(b.enabled);
        assert_eq!(b.exclude_channels, vec!["C1".to_string()]);
        assert_eq!(b.backfill_days, 7);
        assert_eq!(b.retention_days, 365);
    }

    #[test]
    fn slack_archive_exclude_channels_accepts_ints() {
        let a: SlackArchiveConfig = toml::from_str("exclude_channels = [\"C1\", 42]").unwrap();
        assert_eq!(a.exclude_channels, vec!["C1".to_string(), "42".to_string()]);
    }
}
