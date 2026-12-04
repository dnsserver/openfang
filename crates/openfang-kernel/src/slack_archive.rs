//! Kernel side of the Slack workspace archive.
//!
//! [`SlackArchive`] ties together the archive store (`SlackArchiveStore`), an
//! optional Slack Web API client and the directory where summaries are written
//! as Markdown files. It exposes:
//!
//! - live status for the dashboard (set by the background sync service),
//! - the tool operations agents call (`search`, `thread`, `messages`,
//!   `dm_self`, `summary_save`, `summary_previous`, `summary_list`), each taking
//!   the raw JSON tool input and returning JSON or a clear error string.
//!
//! [`SlackArchiveHandle`] is the small holder the kernel owns: the archive is
//! set once at startup, or a startup error is recorded instead.
//!
//! Times given to tools are interpreted in the local timezone.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use chrono::{Local, NaiveDate, TimeZone};
use openfang_channels::slack_api::SlackWebClient;
use openfang_memory::slack_archive::SlackArchiveStore;
use openfang_types::slack_archive::{
    ts_to_unix, ArchiveConversation, ArchiveSummary, ConversationKind, MessageHit, SearchFilters,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Default number of results for listing tools.
const DEFAULT_LIMIT: usize = 50;
/// Maximum number of results for listing tools.
const MAX_LIMIT: usize = 500;
/// Valid values for the `kinds` input.
const VALID_KINDS: &str = "channel, private, im, mpim";

/// Progress of the initial history backfill.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct BackfillProgress {
    /// Conversations backfilled so far.
    pub done: u64,
    /// Conversations to backfill in total.
    pub total: u64,
}

/// Status of the Slack archive, as shown by the API and dashboard.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct SlackArchiveStatus {
    /// Whether the archive is enabled in config.
    pub enabled: bool,
    /// Whether the sync service is running.
    pub running: bool,
    /// Whether the Socket Mode connection is up.
    pub connected: bool,
    /// Time of the last received event, RFC 3339.
    pub last_event_at: Option<String>,
    /// Number of archived conversations.
    pub conversations: u64,
    /// Number of archived messages.
    pub messages: u64,
    /// Number of known users.
    pub users: u64,
    /// Number of stored summaries.
    pub summaries: u64,
    /// Backfill progress.
    pub backfill: BackfillProgress,
    /// Most recent error, if any.
    pub last_error: Option<String>,
}

/// Live state updated by the sync service.
#[derive(Debug, Default)]
struct LiveState {
    running: bool,
    connected: bool,
    last_event_at: Option<String>,
    backfill: BackfillProgress,
    last_error: Option<String>,
}

/// The running Slack archive: store, optional Web API client and summaries directory.
pub struct SlackArchive {
    store: Arc<SlackArchiveStore>,
    client: Option<Arc<SlackWebClient>>,
    summaries_dir: PathBuf,
    live: Mutex<LiveState>,
}

impl SlackArchive {
    /// Create the archive. Summaries are written to `<home_dir>/slack/summaries`.
    pub fn new(
        store: Arc<SlackArchiveStore>,
        client: Option<Arc<SlackWebClient>>,
        home_dir: &Path,
    ) -> Self {
        Self {
            store,
            client,
            summaries_dir: home_dir.join("slack").join("summaries"),
            live: Mutex::new(LiveState::default()),
        }
    }

    /// The archive store.
    pub fn store(&self) -> &Arc<SlackArchiveStore> {
        &self.store
    }

    /// The Slack Web API client, if any.
    pub fn client(&self) -> Option<&Arc<SlackWebClient>> {
        self.client.as_ref()
    }

    fn live(&self) -> MutexGuard<'_, LiveState> {
        // A poisoned lock only means a writer panicked; the state is still usable.
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record whether the sync service is running.
    pub fn set_running(&self, running: bool) {
        self.live().running = running;
    }

    /// Record whether the Socket Mode connection is up.
    pub fn set_connected(&self, connected: bool) {
        self.live().connected = connected;
    }

    /// Record that an event was just received.
    pub fn record_event(&self) {
        self.live().last_event_at = Some(chrono::Utc::now().to_rfc3339());
    }

    /// Record backfill progress.
    pub fn set_backfill(&self, done: u64, total: u64) {
        self.live().backfill = BackfillProgress { done, total };
    }

    /// Record (or clear) the most recent error.
    pub fn set_error(&self, error: Option<String>) {
        self.live().last_error = error;
    }

    /// Current status, with row counts from the store.
    pub fn status(&self) -> SlackArchiveStatus {
        let counts = self.store.counts();
        let mut live = self.live();
        let counts = match counts {
            Ok(c) => c,
            Err(e) => {
                live.last_error = Some(format!("Failed to read archive counts: {e}"));
                Default::default()
            }
        };
        SlackArchiveStatus {
            enabled: true,
            running: live.running,
            connected: live.connected,
            last_event_at: live.last_event_at.clone(),
            conversations: counts.conversations,
            messages: counts.messages,
            users: counts.users,
            summaries: counts.summaries,
            backfill: live.backfill.clone(),
            last_error: live.last_error.clone(),
        }
    }

    // ----- Tool operations -----

    /// Full-text / filtered search.
    ///
    /// Input: `{query?, since?, until?, channels?, kinds?, authors?, thread_ts?, include_bots?, limit?}`.
    pub fn search(&self, input: &Value) -> Result<Value, String> {
        require_object(input)?;
        let filters = SearchFilters {
            query: opt_string(input, "query")?.unwrap_or_default(),
            since: opt_time(input, "since")?,
            until: opt_time(input, "until")?,
            conversation_ids: self.resolve_channels(input, "channels")?,
            kinds: parse_kinds(input, "kinds")?,
            author_ids: self.resolve_authors(input, "authors")?,
            thread_ts: opt_string(input, "thread_ts")?,
            include_bots: opt_bool(input, "include_bots")?.unwrap_or(false),
            limit: parse_limit(input)?,
        };
        let hits = self.store.search(&filters).map_err(|e| e.to_string())?;
        Ok(json!({ "count": hits.len(), "hits": hits_json(&hits) }))
    }

    /// All messages of one thread, oldest first.
    ///
    /// Input: `{channel, thread_ts}`; `channel` must resolve to exactly one conversation.
    pub fn thread(&self, input: &Value) -> Result<Value, String> {
        require_object(input)?;
        let channel = required_string(input, "channel")?;
        let thread_ts = required_string(input, "thread_ts")?;
        let conversation_id = self.resolve_one_channel(&channel)?;
        let hits = self
            .store
            .thread(&conversation_id, &thread_ts)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "conversation_id": conversation_id,
            "thread_ts": thread_ts,
            "count": hits.len(),
            "messages": hits_json(&hits),
        }))
    }

    /// Messages in a time range, oldest first.
    ///
    /// Input: `{since, until?, channels?, authors?, include_bots?, limit?}`.
    pub fn messages(&self, input: &Value) -> Result<Value, String> {
        require_object(input)?;
        let since = opt_time(input, "since")?
            .ok_or_else(|| "Missing required field 'since'".to_string())?;
        let until = opt_time(input, "until")?;
        let channels = self.resolve_channels(input, "channels")?;
        let authors = self.resolve_authors(input, "authors")?;
        let include_bots = opt_bool(input, "include_bots")?.unwrap_or(false);
        let limit = parse_limit(input)?;

        let fetch = |conversation_id: Option<&str>| {
            self.store
                .messages(
                    conversation_id,
                    Some(since),
                    until,
                    &authors,
                    include_bots,
                    limit,
                )
                .map_err(|e| e.to_string())
        };

        let hits = if channels.is_empty() {
            fetch(None)?
        } else {
            let mut all = Vec::new();
            for id in &channels {
                all.extend(fetch(Some(id))?);
            }
            all.sort_by(|a, b| ts_sort_key(&a.message.ts).cmp(&ts_sort_key(&b.message.ts)));
            all.truncate(limit);
            all
        };
        Ok(json!({ "count": hits.len(), "messages": hits_json(&hits) }))
    }

    /// Post a message to the user's own Slack DM.
    ///
    /// Input: `{text}` (non-empty).
    pub async fn dm_self(&self, input: &Value) -> Result<Value, String> {
        require_object(input)?;
        let text = required_string(input, "text")?;
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| "Slack client not available".to_string())?;
        client
            .post_to_self_dm(&text)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "ok": true }))
    }

    /// Save a summary for a date window, in the store and as a Markdown file.
    ///
    /// Input: `{window_start, window_end, markdown}`; dates are YYYY-MM-DD, start <= end.
    pub fn summary_save(&self, input: &Value) -> Result<Value, String> {
        require_object(input)?;
        let window_start = required_string(input, "window_start")?;
        let window_end = required_string(input, "window_end")?;
        let markdown = required_string(input, "markdown")?;
        let start = parse_date(&window_start, "window_start")?;
        let end = parse_date(&window_end, "window_end")?;
        if start > end {
            return Err(format!(
                "window_start ({window_start}) must not be after window_end ({window_end})"
            ));
        }

        let summary = self
            .store
            .save_summary(&window_start, &window_end, &markdown)
            .map_err(|e| e.to_string())?;

        std::fs::create_dir_all(&self.summaries_dir).map_err(|e| {
            format!(
                "Failed to create summaries directory {}: {e}",
                self.summaries_dir.display()
            )
        })?;
        let path = self
            .summaries_dir
            .join(format!("{window_start}_{window_end}.md"));
        std::fs::write(&path, &markdown)
            .map_err(|e| format!("Failed to write summary file {}: {e}", path.display()))?;

        Ok(json!({
            "id": summary.id,
            "window_start": summary.window_start,
            "window_end": summary.window_end,
            "created_at": summary.created_at,
            "path": path.display().to_string(),
        }))
    }

    /// The latest summary whose window ends before a date.
    ///
    /// Input: `{before?}` (YYYY-MM-DD, default today local).
    pub fn summary_previous(&self, input: &Value) -> Result<Value, String> {
        require_object(input)?;
        let before = match opt_string(input, "before")? {
            Some(s) => {
                parse_date(&s, "before")?;
                s
            }
            None => Local::now().format("%Y-%m-%d").to_string(),
        };
        let summary = self
            .store
            .previous_summary(&before)
            .map_err(|e| e.to_string())?;
        Ok(json!({ "summary": summary }))
    }

    /// All summaries (without their Markdown), newest window first.
    ///
    /// Input: `{}`.
    pub fn summary_list(&self, input: &Value) -> Result<Value, String> {
        require_object(input)?;
        let list: Vec<Value> = self
            .summaries()?
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "window_start": s.window_start,
                    "window_end": s.window_end,
                    "created_at": s.created_at,
                })
            })
            .collect();
        Ok(json!({ "summaries": list }))
    }

    /// All summaries, newest window first (for the API layer).
    pub fn summaries(&self) -> Result<Vec<ArchiveSummary>, String> {
        self.store.list_summaries().map_err(|e| e.to_string())
    }

    /// One summary by ID (for the API layer).
    pub fn summary(&self, id: i64) -> Result<Option<ArchiveSummary>, String> {
        self.store.get_summary(id).map_err(|e| e.to_string())
    }

    // ----- Input resolution against the store -----

    fn conversations(&self) -> Result<Vec<ArchiveConversation>, String> {
        self.store.list_conversations().map_err(|e| e.to_string())
    }

    /// Conversation IDs matching one channel reference: an exact ID, or a name
    /// (one leading '#' stripped, case-insensitive; all matches).
    fn match_channel(conversations: &[ArchiveConversation], item: &str) -> Vec<String> {
        if conversations.iter().any(|c| c.id == item) {
            return vec![item.to_string()];
        }
        let name = item.strip_prefix('#').unwrap_or(item).to_lowercase();
        conversations
            .iter()
            .filter(|c| c.name.to_lowercase() == name)
            .map(|c| c.id.clone())
            .collect()
    }

    /// Resolve the `channels` array to conversation IDs (empty if absent).
    fn resolve_channels(&self, input: &Value, field: &str) -> Result<Vec<String>, String> {
        let items = opt_string_array(input, field)?;
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let conversations = self.conversations()?;
        let mut ids = Vec::new();
        let mut unknown = Vec::new();
        for item in &items {
            let matched = Self::match_channel(&conversations, item);
            if matched.is_empty() {
                unknown.push(item.as_str());
            }
            ids.extend(matched);
        }
        if !unknown.is_empty() {
            return Err(format!("Unknown Slack channel(s): {}", unknown.join(", ")));
        }
        Ok(dedup(ids))
    }

    /// Resolve a single channel reference to exactly one conversation ID.
    fn resolve_one_channel(&self, item: &str) -> Result<String, String> {
        let conversations = self.conversations()?;
        let mut matched = Self::match_channel(&conversations, item);
        match matched.len() {
            0 => Err(format!("Unknown Slack channel(s): {item}")),
            1 => Ok(matched.remove(0)),
            n => Err(format!(
                "Slack channel '{item}' is ambiguous ({n} conversations match: {}); use the conversation ID",
                matched.join(", ")
            )),
        }
    }

    /// Resolve the `authors` array to user IDs (empty if absent).
    fn resolve_authors(&self, input: &Value, field: &str) -> Result<Vec<String>, String> {
        let items = opt_string_array(input, field)?;
        let mut ids = Vec::new();
        let mut unknown = Vec::new();
        for item in &items {
            let users = self.store.find_users(item).map_err(|e| e.to_string())?;
            if users.is_empty() {
                unknown.push(item.as_str());
            }
            ids.extend(users.into_iter().map(|u| u.id));
        }
        if !unknown.is_empty() {
            return Err(format!("Unknown Slack user(s): {}", unknown.join(", ")));
        }
        Ok(dedup(ids))
    }
}

/// Holder for the Slack archive, owned by the kernel.
///
/// The archive is set once when the sync service starts; if startup fails the
/// error is recorded instead so status and tools can report it.
pub struct SlackArchiveHandle {
    archive: OnceLock<Arc<SlackArchive>>,
    enabled: bool,
    startup_error: Mutex<Option<String>>,
}

impl SlackArchiveHandle {
    /// Create an empty handle; `enabled` mirrors the config flag.
    pub fn new(enabled: bool) -> Self {
        Self {
            archive: OnceLock::new(),
            enabled,
            startup_error: Mutex::new(None),
        }
    }

    /// Set the running archive. Later calls are ignored (the first one wins).
    pub fn set(&self, archive: Arc<SlackArchive>) {
        let _ = self.archive.set(archive);
    }

    /// The running archive, if set.
    pub fn get(&self) -> Option<Arc<SlackArchive>> {
        self.archive.get().cloned()
    }

    /// Record why the archive failed to start.
    pub fn set_startup_error(&self, error: String) {
        *self.startup_error() = Some(error);
    }

    fn startup_error(&self) -> MutexGuard<'_, Option<String>> {
        self.startup_error.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Status of the archive, or of its absence.
    pub fn status(&self) -> SlackArchiveStatus {
        match self.get() {
            Some(archive) => archive.status(),
            None => SlackArchiveStatus {
                enabled: self.enabled,
                last_error: self.startup_error().clone(),
                ..Default::default()
            },
        }
    }

    /// The running archive, or an error explaining why it is unavailable.
    pub fn archive_or_err(&self) -> Result<Arc<SlackArchive>, String> {
        if !self.enabled {
            return Err("Slack archive is not enabled".to_string());
        }
        self.get().ok_or_else(|| {
            let reason = self
                .startup_error()
                .clone()
                .unwrap_or_else(|| "not started".to_string());
            format!("Slack archive is not running: {reason}")
        })
    }
}

// ----- Input parsing helpers -----

/// Tool input must be a JSON object; anything else is rejected rather than read as empty.
fn require_object(input: &Value) -> Result<(), String> {
    if input.is_object() {
        Ok(())
    } else {
        Err("Tool input must be a JSON object".to_string())
    }
}

/// The field's value, treating JSON null as absent.
fn field<'a>(input: &'a Value, name: &str) -> Option<&'a Value> {
    input.get(name).filter(|v| !v.is_null())
}

fn opt_string(input: &Value, name: &str) -> Result<Option<String>, String> {
    match field(input, name) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("Field '{name}' must be a string")),
    }
}

/// A required, non-empty (after trimming) string.
fn required_string(input: &Value, name: &str) -> Result<String, String> {
    match opt_string(input, name)? {
        Some(s) if !s.trim().is_empty() => Ok(s),
        Some(_) => Err(format!("Field '{name}' must not be empty")),
        None => Err(format!("Missing required field '{name}'")),
    }
}

fn opt_bool(input: &Value, name: &str) -> Result<Option<bool>, String> {
    match field(input, name) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("Field '{name}' must be a boolean")),
    }
}

/// An array of strings; absent means empty.
fn opt_string_array(input: &Value, name: &str) -> Result<Vec<String>, String> {
    let not_array = || format!("Field '{name}' must be an array of strings");
    match field(input, name) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or_else(not_array))
            .collect(),
        Some(_) => Err(not_array()),
    }
}

/// Parse a YYYY-MM-DD date.
fn parse_date(s: &str, name: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| format!("Field '{name}' must be a valid date in YYYY-MM-DD format, got '{s}'"))
}

/// Unix seconds of local midnight on a date.
fn local_midnight(date: NaiveDate, name: &str) -> Result<i64, String> {
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| format!("Field '{name}': invalid date"))?;
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map(|dt| dt.timestamp())
        .ok_or_else(|| format!("Field '{name}': local midnight of {date} does not exist"))
}

/// A time value: "YYYY-MM-DD" (local midnight), a string of digits or an
/// integer (unix seconds).
fn opt_time(input: &Value, name: &str) -> Result<Option<i64>, String> {
    let invalid = || {
        format!(
            "Field '{name}' must be a date \"YYYY-MM-DD\" (local time) or unix seconds (integer or string of digits)"
        )
    };
    match field(input, name) {
        None => Ok(None),
        Some(Value::Number(n)) => n.as_i64().map(Some).ok_or_else(invalid),
        Some(Value::String(s)) => {
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                return s.parse::<i64>().map(Some).map_err(|_| invalid());
            }
            let date = NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| invalid())?;
            local_midnight(date, name).map(Some)
        }
        Some(_) => Err(invalid()),
    }
}

fn parse_kinds(input: &Value, name: &str) -> Result<Vec<ConversationKind>, String> {
    let items = opt_string_array(input, name)?;
    let mut kinds = Vec::new();
    let mut invalid = Vec::new();
    for item in &items {
        match ConversationKind::parse(item) {
            Some(k) => kinds.push(k),
            None => invalid.push(item.as_str()),
        }
    }
    if !invalid.is_empty() {
        return Err(format!(
            "Invalid value(s) in '{name}': {}; valid values are: {VALID_KINDS}",
            invalid.join(", ")
        ));
    }
    Ok(kinds)
}

/// `limit`: an integer, default 50, clamped to 1..=500.
fn parse_limit(input: &Value) -> Result<usize, String> {
    match field(input, "limit") {
        None => Ok(DEFAULT_LIMIT),
        Some(Value::Number(n)) if n.is_u64() || n.is_i64() => {
            let clamped = match n.as_i64() {
                Some(v) => v.clamp(1, MAX_LIMIT as i64),
                None => MAX_LIMIT as i64, // larger than i64::MAX
            };
            Ok(clamped as usize)
        }
        Some(_) => Err("Field 'limit' must be a positive integer".to_string()),
    }
}

/// Remove duplicates, keeping first occurrences in order.
fn dedup(ids: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

/// Chronological sort key for a Slack ts ("seconds.micros").
fn ts_sort_key(ts: &str) -> (i64, &str) {
    (ts_to_unix(ts).unwrap_or(0), ts)
}

// ----- Output -----

/// The JSON shape of one message, shared by all listing tools.
fn hit_json(hit: &MessageHit) -> Value {
    let m = &hit.message;
    let files: Vec<Value> = m
        .files
        .iter()
        .map(|f| json!({ "name": f.name, "filetype": f.filetype, "permalink": f.permalink }))
        .collect();
    json!({
        "conversation_id": m.conversation_id,
        "conversation_name": hit.conversation_name,
        "conversation_kind": hit.conversation_kind.as_str(),
        "ts": m.ts,
        "thread_ts": m.thread_ts,
        "author_id": m.user_id,
        "author_name": hit.author_name,
        "text": m.text,
        "is_bot": m.is_bot,
        "bot_name": m.bot_name,
        "permalink": hit.permalink,
        "files": files,
    })
}

fn hits_json(hits: &[MessageHit]) -> Vec<Value> {
    hits.iter().map(hit_json).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openfang_types::slack_archive::{ArchiveEvent, ArchiveMessage, ArchiveUser};

    const DAY1: &str = "2026-11-10";
    const DAY2: &str = "2026-11-11";
    const DAY3: &str = "2026-11-12";
    const DAY4: &str = "2026-11-13";

    /// Unix seconds of a local wall-clock time on a date.
    fn at(date: &str, h: u32, m: u32) -> i64 {
        let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
        Local
            .from_local_datetime(&d.and_hms_opt(h, m, 0).unwrap())
            .earliest()
            .unwrap()
            .timestamp()
    }

    fn ts(date: &str, h: u32, m: u32) -> String {
        format!("{}.000100", at(date, h, m))
    }

    fn user(id: &str, handle: &str, display: &str, is_bot: bool) -> ArchiveEvent {
        ArchiveEvent::UpsertUser(ArchiveUser {
            id: id.into(),
            handle: handle.into(),
            display_name: display.into(),
            is_bot,
        })
    }

    fn conv(id: &str, kind: ConversationKind, name: &str) -> ArchiveEvent {
        ArchiveEvent::UpsertConversation(ArchiveConversation {
            id: id.into(),
            kind,
            name: name.into(),
        })
    }

    fn msg(conv: &str, ts: &str, thread: Option<&str>, user: &str, text: &str) -> ArchiveEvent {
        ArchiveEvent::UpsertMessage(ArchiveMessage {
            conversation_id: conv.into(),
            ts: ts.into(),
            thread_ts: thread.map(str::to_string),
            user_id: Some(user.into()),
            text: text.into(),
            is_bot: false,
            bot_name: None,
            edited_ts: None,
            files: Vec::new(),
        })
    }

    fn seeded_store() -> Arc<SlackArchiveStore> {
        let store = SlackArchiveStore::open_in_memory(HashSet::new()).unwrap();
        store.set_team_url("https://acme.slack.com").unwrap();
        let t1 = ts(DAY1, 10, 0);
        let mut events = vec![
            user("U1", "alice", "Alice Smith", false),
            user("U2", "bob", "Bobby", false),
            user("B1", "deploybot", "Deploy Bot", true),
            conv("C1", ConversationKind::Channel, "general"),
            conv("C2", ConversationKind::Channel, "random"),
            conv("G1", ConversationKind::Private, "secret"),
            conv("D1", ConversationKind::Im, "alice-dm"),
            conv("M1", ConversationKind::Mpim, "mpdm-alice--bob"),
            msg("C1", &t1, Some(&t1), "U1", "deploy plan for the release"),
            msg("C1", &ts(DAY1, 10, 5), Some(&t1), "U2", "looks good to me"),
            msg("C1", &ts(DAY1, 10, 10), Some(&t1), "U1", "shipping it now"),
            msg("C2", &ts(DAY1, 11, 0), None, "U2", "lunch anyone"),
            msg(
                "C2",
                &ts(DAY2, 12, 0),
                None,
                "U1",
                "random thought of the day",
            ),
            msg("G1", &ts(DAY2, 13, 0), None, "U2", "secret project update"),
            msg(
                "D1",
                &ts(DAY3, 8, 0),
                None,
                "U1",
                "hey can you review my PR",
            ),
            msg("M1", &ts(DAY3, 9, 0), None, "U2", "group chat hello"),
            msg("C1", &ts(DAY3, 14, 0), None, "U2", "general day three"),
        ];
        events.push(ArchiveEvent::UpsertMessage(ArchiveMessage {
            conversation_id: "C1".into(),
            ts: ts(DAY2, 9, 0),
            thread_ts: None,
            user_id: Some("B1".into()),
            text: "deploy finished successfully".into(),
            is_bot: true,
            bot_name: Some("deploybot".into()),
            edited_ts: None,
            files: Vec::new(),
        }));
        for e in &events {
            store.apply(e).unwrap();
        }
        Arc::new(store)
    }

    fn archive_in(home: &Path) -> SlackArchive {
        SlackArchive::new(seeded_store(), None, home)
    }

    /// Archive for tests that never write summaries.
    fn archive() -> SlackArchive {
        archive_in(Path::new("/nonexistent-slack-archive-test-home"))
    }

    fn texts(v: &Value, key: &str) -> Vec<String> {
        v[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["text"].as_str().unwrap().to_string())
            .collect()
    }

    // ----- Dates -----

    #[test]
    fn messages_date_string_until_exclusive() {
        let a = archive();
        let out = a
            .messages(&json!({"since": DAY1, "until": DAY2, "include_bots": true}))
            .unwrap();
        assert_eq!(
            texts(&out, "messages"),
            vec![
                "deploy plan for the release",
                "looks good to me",
                "shipping it now",
                "lunch anyone"
            ]
        );
        assert_eq!(out["count"], 4);
    }

    #[test]
    fn messages_unix_seconds_integer_and_digit_string() {
        let a = archive();
        let since = at(DAY1, 10, 5);
        let until = at(DAY1, 10, 10);
        let int = a
            .messages(&json!({"since": since, "until": until}))
            .unwrap();
        assert_eq!(texts(&int, "messages"), vec!["looks good to me"]);
        let s = a
            .messages(&json!({"since": since.to_string(), "until": until.to_string()}))
            .unwrap();
        assert_eq!(texts(&s, "messages"), vec!["looks good to me"]);
    }

    #[test]
    fn search_since_until_dates() {
        let a = archive();
        let out = a
            .search(&json!({"since": DAY3, "until": DAY4, "include_bots": true}))
            .unwrap();
        let mut t = texts(&out, "hits");
        t.sort();
        assert_eq!(
            t,
            vec![
                "general day three",
                "group chat hello",
                "hey can you review my PR"
            ]
        );
    }

    #[test]
    fn invalid_dates_error() {
        let a = archive();
        for bad in [
            json!("2026-13-45"),
            json!("yesterday"),
            json!(""),
            json!(true),
            json!(1.5),
        ] {
            assert!(a.messages(&json!({ "since": bad })).is_err(), "since={bad}");
            assert!(a.search(&json!({ "until": bad })).is_err(), "until={bad}");
        }
    }

    // ----- Channels -----

    #[test]
    fn channel_resolution_by_id_name_and_hash_name() {
        let a = archive();
        for c in ["C2", "random", "#random", "#Random"] {
            let out = a.search(&json!({ "channels": [c] })).unwrap();
            let hits = out["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 2, "channel {c}");
            assert!(hits.iter().all(|h| h["conversation_id"] == "C2"));
        }
    }

    #[test]
    fn unresolved_channels_listed_in_error() {
        let a = archive();
        let err = a
            .search(&json!({"channels": ["general", "#nope", "ghost"]}))
            .unwrap_err();
        assert!(err.contains("#nope") && err.contains("ghost"), "{err}");
        assert!(!err.contains("general"), "{err}");
        let err = a
            .messages(&json!({"since": DAY1, "channels": ["missing"]}))
            .unwrap_err();
        assert!(err.contains("missing"), "{err}");
    }

    // ----- Authors -----

    #[test]
    fn author_resolution_variants() {
        let a = archive();
        for who in [
            "U1",
            "alice",
            "@alice",
            "alice smith",
            "ALICE SMITH",
            "@Alice",
        ] {
            let out = a.search(&json!({ "authors": [who] })).unwrap();
            let hits = out["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 4, "author {who}");
            assert!(hits.iter().all(|h| h["author_id"] == "U1"), "author {who}");
        }
        let out = a
            .messages(&json!({"since": DAY1, "authors": ["bobby"]}))
            .unwrap();
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 5);
        assert!(msgs.iter().all(|h| h["author_id"] == "U2"));
    }

    #[test]
    fn unresolved_authors_listed_in_error() {
        let a = archive();
        let err = a
            .search(&json!({"authors": ["alice", "nobody", "@ghost"]}))
            .unwrap_err();
        assert!(err.contains("nobody") && err.contains("@ghost"), "{err}");
        assert!(!err.contains("alice"), "{err}");
        // A substring is not a match.
        assert!(a.search(&json!({"authors": ["ali"]})).is_err());
    }

    // ----- Kinds / bots -----

    #[test]
    fn kinds_filter_and_invalid_kinds() {
        let a = archive();
        let out = a.search(&json!({"kinds": ["im"]})).unwrap();
        assert_eq!(texts(&out, "hits"), vec!["hey can you review my PR"]);
        let out = a.search(&json!({"kinds": ["private", "mpim"]})).unwrap();
        assert_eq!(out["count"], 2);
        let err = a
            .search(&json!({"kinds": ["channel", "dm", "public"]}))
            .unwrap_err();
        assert!(err.contains("dm") && err.contains("public"), "{err}");
        assert!(a.search(&json!({"kinds": "channel"})).is_err());
    }

    #[test]
    fn include_bots_default_false_vs_true() {
        let a = archive();
        let out = a.search(&json!({"query": "deploy"})).unwrap();
        assert_eq!(texts(&out, "hits"), vec!["deploy plan for the release"]);
        let out = a
            .search(&json!({"query": "deploy", "include_bots": true}))
            .unwrap();
        let t = texts(&out, "hits");
        assert_eq!(t.len(), 2);
        assert!(t.contains(&"deploy finished successfully".to_string()));
        let hits = out["hits"].as_array().unwrap();
        let bot = hits.iter().find(|h| h["is_bot"] == true).unwrap();
        assert_eq!(bot["author_name"], "Deploy Bot");

        let m = a.messages(&json!({"since": DAY2, "until": DAY3})).unwrap();
        assert_eq!(m["count"], 2);
        let m = a
            .messages(&json!({"since": DAY2, "until": DAY3, "include_bots": true}))
            .unwrap();
        assert_eq!(m["count"], 3);
    }

    // ----- Thread / messages -----

    #[test]
    fn thread_oldest_first() {
        let a = archive();
        let t1 = ts(DAY1, 10, 0);
        for ch in ["C1", "general", "#general"] {
            let out = a.thread(&json!({"channel": ch, "thread_ts": t1})).unwrap();
            assert_eq!(out["conversation_id"], "C1");
            assert_eq!(out["count"], 3);
            assert_eq!(
                texts(&out, "messages"),
                vec![
                    "deploy plan for the release",
                    "looks good to me",
                    "shipping it now"
                ]
            );
        }
        let err = a
            .thread(&json!({"channel": "nope", "thread_ts": t1}))
            .unwrap_err();
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn search_thread_ts_filter() {
        let a = archive();
        let out = a.search(&json!({"thread_ts": ts(DAY1, 10, 0)})).unwrap();
        assert_eq!(out["count"], 3);
    }

    #[test]
    fn messages_two_channels_merged_oldest_first_with_limit() {
        let a = archive();
        let all = a
            .messages(
                &json!({"since": DAY1, "channels": ["random", "#general"], "include_bots": true}),
            )
            .unwrap();
        assert_eq!(
            texts(&all, "messages"),
            vec![
                "deploy plan for the release",
                "looks good to me",
                "shipping it now",
                "lunch anyone",
                "deploy finished successfully",
                "random thought of the day",
                "general day three",
            ]
        );
        let limited = a
            .messages(&json!({"since": DAY1, "channels": ["C2", "C1"], "limit": 4}))
            .unwrap();
        assert_eq!(
            texts(&limited, "messages"),
            vec![
                "deploy plan for the release",
                "looks good to me",
                "shipping it now",
                "lunch anyone"
            ]
        );
        assert_eq!(limited["count"], 4);
        // Across all channels, sorted oldest first (bots excluded by default).
        let everything = a.messages(&json!({"since": DAY1, "limit": 500})).unwrap();
        let tss: Vec<i64> = everything["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| ts_to_unix(h["ts"].as_str().unwrap()).unwrap())
            .collect();
        let mut sorted = tss.clone();
        sorted.sort();
        assert_eq!(tss, sorted);
        assert_eq!(tss.len(), 9);
    }

    #[test]
    fn hit_json_fields() {
        let a = archive();
        let t1 = ts(DAY1, 10, 0);
        let out = a
            .messages(&json!({"since": DAY1, "until": DAY2, "channels": ["general"], "limit": 2}))
            .unwrap();
        let hits = out["messages"].as_array().unwrap();
        let parent = &hits[0];
        for key in [
            "permalink",
            "author_name",
            "conversation_name",
            "ts",
            "thread_ts",
            "text",
            "is_bot",
        ] {
            assert!(parent.get(key).is_some(), "missing {key}");
        }
        assert_eq!(parent["ts"], t1);
        assert_eq!(parent["thread_ts"], t1);
        assert_eq!(parent["text"], "deploy plan for the release");
        assert_eq!(parent["author_name"], "Alice Smith");
        assert_eq!(parent["conversation_name"], "general");
        assert_eq!(parent["is_bot"], false);
        let link = parent["permalink"].as_str().unwrap();
        assert!(
            link.starts_with("https://acme.slack.com/archives/C1/p"),
            "{link}"
        );
        let reply = &hits[1];
        assert_eq!(reply["thread_ts"], t1);
        assert!(reply["permalink"].as_str().unwrap().contains("thread_ts="));
        assert_eq!(reply["author_name"], "Bobby");
    }

    // ----- Summaries -----

    #[test]
    fn summary_save_writes_file_and_overwrites() {
        let home = tempfile::tempdir().unwrap();
        let a = archive_in(home.path());
        let first = a
            .summary_save(&json!({"window_start": DAY1, "window_end": DAY3, "markdown": "# First"}))
            .unwrap();
        let expected = home
            .path()
            .join("slack")
            .join("summaries")
            .join(format!("{DAY1}_{DAY3}.md"));
        assert_eq!(first["path"], expected.display().to_string());
        assert_eq!(std::fs::read_to_string(&expected).unwrap(), "# First");
        assert!(first["id"].as_i64().is_some());

        let second = a
            .summary_save(
                &json!({"window_start": DAY1, "window_end": DAY3, "markdown": "# Second"}),
            )
            .unwrap();
        assert_eq!(second["id"], first["id"]);
        assert_eq!(second["path"], first["path"]);
        assert_eq!(std::fs::read_to_string(&expected).unwrap(), "# Second");
        let list = a.summary_list(&json!({})).unwrap();
        assert_eq!(list["summaries"].as_array().unwrap().len(), 1);
        let stored = a.summary(first["id"].as_i64().unwrap()).unwrap().unwrap();
        assert_eq!(stored.markdown, "# Second");
        assert_eq!(a.status().summaries, 1);
    }

    #[test]
    fn summary_save_validation() {
        let home = tempfile::tempdir().unwrap();
        let a = archive_in(home.path());
        let bad = [
            json!({"window_start": DAY3, "window_end": DAY1, "markdown": "x"}),
            json!({"window_start": DAY1, "window_end": DAY3, "markdown": ""}),
            json!({"window_start": DAY1, "window_end": DAY3, "markdown": "   "}),
            json!({"window_start": DAY1, "window_end": DAY3}),
            json!({"window_end": DAY3, "markdown": "x"}),
            json!({"window_start": "2026-02-30", "window_end": DAY3, "markdown": "x"}),
            json!({"window_start": "11/10/2026", "window_end": DAY3, "markdown": "x"}),
            json!({"window_start": DAY1, "window_end": DAY3, "markdown": 42}),
            json!({"window_start": 1, "window_end": DAY3, "markdown": "x"}),
        ];
        for input in bad {
            assert!(a.summary_save(&input).is_err(), "{input}");
        }
        assert!(!home.path().join("slack").exists());
        assert_eq!(a.status().summaries, 0);
        // A single-day window is allowed.
        assert!(a
            .summary_save(&json!({"window_start": DAY1, "window_end": DAY1, "markdown": "x"}))
            .is_ok());
    }

    #[test]
    fn summary_previous_default_and_explicit() {
        let home = tempfile::tempdir().unwrap();
        let a = archive_in(home.path());
        let today = Local::now().date_naive();
        let yesterday = (today - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let today_s = today.format("%Y-%m-%d").to_string();
        let save = |s: &str, e: &str, md: &str| {
            a.summary_save(&json!({"window_start": s, "window_end": e, "markdown": md}))
                .unwrap()
        };
        assert_eq!(
            a.summary_previous(&json!({})).unwrap()["summary"],
            Value::Null
        );
        save(DAY1, DAY1, "day one");
        save(DAY2, DAY3, "days two-three");
        save(&yesterday, &yesterday, "yesterday");
        save(&today_s, &today_s, "today");

        let def = a.summary_previous(&json!({})).unwrap();
        assert_eq!(def["summary"]["markdown"], "yesterday");
        let exp = a.summary_previous(&json!({"before": DAY3})).unwrap();
        assert_eq!(exp["summary"]["markdown"], "day one");
        assert_eq!(exp["summary"]["window_end"], DAY1);
        let none = a.summary_previous(&json!({"before": DAY1})).unwrap();
        assert_eq!(none["summary"], Value::Null);
        assert!(a
            .summary_previous(&json!({"before": "not-a-date"}))
            .is_err());
        assert!(a.summary_previous(&json!({"before": 20261110})).is_err());
    }

    #[test]
    fn summary_list_has_no_markdown() {
        let home = tempfile::tempdir().unwrap();
        let a = archive_in(home.path());
        a.summary_save(&json!({"window_start": DAY1, "window_end": DAY1, "markdown": "a"}))
            .unwrap();
        a.summary_save(&json!({"window_start": DAY2, "window_end": DAY3, "markdown": "b"}))
            .unwrap();
        let out = a.summary_list(&json!({})).unwrap();
        let list = out["summaries"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["window_end"], DAY3); // newest window first
        for s in list {
            let obj = s.as_object().unwrap();
            assert!(!obj.contains_key("markdown"));
            for k in ["id", "window_start", "window_end", "created_at"] {
                assert!(obj.contains_key(k), "missing {k}");
            }
        }
    }

    // ----- dm_self -----

    #[test]
    fn dm_self_without_client_errors_and_validates() {
        let a = archive();
        let err = tokio_test::block_on(a.dm_self(&json!({"text": "hello"}))).unwrap_err();
        assert!(err.to_lowercase().contains("client"), "{err}");
        assert!(tokio_test::block_on(a.dm_self(&json!({"text": ""}))).is_err());
        assert!(tokio_test::block_on(a.dm_self(&json!({}))).is_err());
        assert!(tokio_test::block_on(a.dm_self(&json!({"text": 5}))).is_err());
    }

    // ----- Validation -----

    #[test]
    fn wrong_types_and_missing_fields_error() {
        let a = archive();
        let bad_search = [
            json!({"query": 5}),
            json!({"channels": "general"}),
            json!({"channels": [1]}),
            json!({"authors": "alice"}),
            json!({"include_bots": "yes"}),
            json!({"limit": "ten"}),
            json!({"limit": 1.5}),
            json!({"thread_ts": 123}),
        ];
        for input in bad_search {
            assert!(a.search(&input).is_err(), "search {input}");
        }
        assert!(a.thread(&json!({"thread_ts": "1.2"})).is_err());
        assert!(a.thread(&json!({"channel": "C1"})).is_err());
        assert!(a
            .thread(&json!({"channel": "", "thread_ts": "1.2"}))
            .is_err());
        assert!(a
            .thread(&json!({"channel": 1, "thread_ts": "1.2"}))
            .is_err());
        assert!(a.messages(&json!({})).is_err());
        assert!(a.messages(&Value::Null).is_err());
        assert!(a.messages(&json!({"since": DAY1, "limit": "x"})).is_err());
        assert!(a
            .messages(&json!({"since": DAY1, "include_bots": 1}))
            .is_err());
        // An empty input is a valid search.
        assert!(a.search(&json!({})).is_ok());
    }

    #[test]
    fn non_object_input_rejected_by_every_op() {
        let a = archive();
        let expected = Err("Tool input must be a JSON object".to_string());
        for input in [json!("text"), json!(["a", "b"])] {
            assert_eq!(a.search(&input), expected, "search {input}");
            assert_eq!(a.thread(&input), expected, "thread {input}");
            assert_eq!(a.messages(&input), expected, "messages {input}");
            assert_eq!(
                tokio_test::block_on(a.dm_self(&input)),
                expected,
                "dm_self {input}"
            );
            assert_eq!(a.summary_save(&input), expected, "summary_save {input}");
            assert_eq!(
                a.summary_previous(&input),
                expected,
                "summary_previous {input}"
            );
            assert_eq!(a.summary_list(&input), expected, "summary_list {input}");
        }
    }

    // ----- Status / handle -----

    #[test]
    fn archive_status_counts_and_live_state() {
        let a = archive();
        let s = a.status();
        assert!(s.enabled && !s.running && !s.connected);
        assert_eq!(
            (s.conversations, s.messages, s.users, s.summaries),
            (5, 10, 3, 0)
        );
        assert!(s.last_event_at.is_none() && s.last_error.is_none());

        a.set_running(true);
        a.set_connected(true);
        a.record_event();
        a.set_backfill(2, 5);
        a.set_error(Some("rate limited".into()));
        let s = a.status();
        assert!(s.running && s.connected);
        assert!(chrono::DateTime::parse_from_rfc3339(s.last_event_at.as_deref().unwrap()).is_ok());
        assert_eq!((s.backfill.done, s.backfill.total), (2, 5));
        assert_eq!(s.last_error.as_deref(), Some("rate limited"));
        a.set_error(None);
        assert!(a.status().last_error.is_none());
    }

    #[test]
    fn handle_disabled() {
        let h = SlackArchiveHandle::new(false);
        assert_eq!(
            h.archive_or_err().err().unwrap(),
            "Slack archive is not enabled"
        );
        let s = h.status();
        assert!(!s.enabled && !s.running);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["enabled"], false);
    }

    #[test]
    fn handle_startup_error_and_set() {
        let h = SlackArchiveHandle::new(true);
        let err = h.archive_or_err().err().unwrap();
        assert!(err.contains("not running"), "{err}");
        h.set_startup_error("missing SLACK_USER_TOKEN".into());
        let err = h.archive_or_err().err().unwrap();
        assert!(err.contains("missing SLACK_USER_TOKEN"), "{err}");
        let s = h.status();
        assert!(s.enabled && !s.running);
        assert_eq!(s.last_error.as_deref(), Some("missing SLACK_USER_TOKEN"));

        let h = SlackArchiveHandle::new(true);
        let a = Arc::new(archive());
        a.set_running(true);
        h.set(a);
        assert!(h.archive_or_err().is_ok());
        let s = h.status();
        assert!(s.enabled && s.running);
        assert_eq!(s.messages, 10);
    }
}
