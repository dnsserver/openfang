//! Background sync service for the Slack workspace archive.
//!
//! [`start`] validates the credentials, opens the archive store, publishes the
//! [`SlackArchive`] through the kernel's [`SlackArchiveHandle`] and spawns two
//! background tasks:
//!
//! - the **live consumer**, which receives Socket Mode events (app token) and
//!   applies message events to the store as they happen;
//! - the **catch-up loop**, which uses the Web API (user token) to discover
//!   conversations and fetch the history missed while the daemon was down,
//!   re-discovers conversations every [`DISCOVERY_INTERVAL`] (catching up only
//!   newly joined ones) and prunes old messages every [`PRUNE_INTERVAL`].
//!
//! Each conversation's cursor is the newest Slack `ts` archived for it; it
//! only ever moves forward. Catch-up re-reads [`THREAD_LOOKBACK_DAYS`] days
//! before the cursor so that new replies in recent threads are picked up.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openfang_channels::slack_api::SlackWebClient;
use openfang_channels::slack_normalize::{
    conversation_from_raw, normalize_event, normalize_message,
};
use openfang_channels::slack_socket::{run_socket_mode, SocketEvent};
use openfang_memory::slack_archive::SlackArchiveStore;
use openfang_types::config::SlackArchiveConfig;
use openfang_types::slack_archive::{ts_to_unix, ArchiveEvent};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tracing::{error, info, warn};

use crate::slack_archive::{SlackArchive, SlackArchiveHandle};

/// Days before a conversation's cursor that catch-up re-reads, so that new
/// replies to recent threads are found.
pub const THREAD_LOOKBACK_DAYS: i64 = 7;
/// How often conversations are re-discovered.
pub const DISCOVERY_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// How often messages older than the retention period are pruned.
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Slack Web API base URL used for Socket Mode connection setup.
const SLACK_API_BASE: &str = "https://slack.com/api";
/// Capacity of the channel between the Socket Mode task and the live consumer.
const SOCKET_CHANNEL_CAPACITY: usize = 256;
/// Seconds in a day.
const SECS_PER_DAY: i64 = 86_400;

/// Start the Slack archive sync service.
///
/// `user_token` and `app_token` are the resolved credentials (None = not
/// set). Any startup failure is logged and recorded on `handle` as a startup
/// error; this function never panics. On success the archive is published on
/// `handle` and the background tasks are spawned before returning.
pub async fn start(
    config: SlackArchiveConfig,
    user_token: Option<String>,
    app_token: Option<String>,
    home_dir: PathBuf,
    handle: Arc<SlackArchiveHandle>,
    shutdown: watch::Receiver<bool>,
) {
    let fail = |msg: String| {
        error!("{msg}");
        handle.set_startup_error(msg);
    };

    let Some(user_token) = user_token else {
        return fail(missing_credential(&config.user_token_env));
    };
    let Some(app_token) = app_token else {
        return fail(missing_credential(&config.app_token_env));
    };

    // Validate the user token first, so an invalid token leaves no database behind.
    let client = Arc::new(SlackWebClient::new(user_token));
    let auth = match client.auth_test().await {
        Ok(auth) => auth,
        Err(e) => {
            return fail(format!(
                "Slack archive: auth.test failed for {}: {e}",
                config.user_token_env
            ))
        }
    };
    info!(
        user_id = %auth.user_id,
        team_id = %auth.team_id,
        "Slack archive: authenticated as workspace user"
    );

    let exclude: HashSet<String> = config.exclude_channels.iter().cloned().collect();
    let store = match open_store(&config, &home_dir, exclude.clone()) {
        Ok(store) => Arc::new(store),
        Err(msg) => return fail(msg),
    };
    if let Err(e) = store.set_team_url(&auth.url) {
        warn!("Slack archive: failed to store team URL: {e}");
    }

    let archive = Arc::new(SlackArchive::new(store, Some(client.clone()), &home_dir));
    handle.set(archive.clone());
    archive.set_running(true);

    let ctx = Arc::new(SyncContext {
        archive,
        client,
        exclude,
        backfill_days: i64::from(config.backfill_days),
        retention_days: i64::from(config.retention_days),
        self_user_id: auth.user_id,
        cursor_lock: Mutex::new(()),
    });

    ctx.sync_users().await;

    // Taken before live events start moving cursors, so the initial catch-up
    // covers everything missed while the daemon was down.
    let startup_cursors = ctx.cursor_snapshot();

    tokio::spawn(run_live_consumer(ctx.clone(), app_token, shutdown.clone()));
    tokio::spawn(run_catch_up_loop(ctx, startup_cursors, shutdown));
}

/// Error message for a credential that is not set.
fn missing_credential(name: &str) -> String {
    format!("Slack archive: credential {name} is not set (vault, ~/.openfang/.env or environment)")
}

/// Open the archive store at the configured path, creating its directory.
fn open_store(
    config: &SlackArchiveConfig,
    home_dir: &Path,
    exclude: HashSet<String>,
) -> Result<SlackArchiveStore, String> {
    let db_path = config
        .db_path
        .clone()
        .unwrap_or_else(|| home_dir.join("slack").join("messages.db"));
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Slack archive: cannot create directory {}: {e}",
                parent.display()
            )
        })?;
    }
    SlackArchiveStore::open(&db_path, exclude).map_err(|e| {
        format!(
            "Slack archive: cannot open database {}: {e}",
            db_path.display()
        )
    })
}

/// Everything the background tasks share.
struct SyncContext {
    archive: Arc<SlackArchive>,
    client: Arc<SlackWebClient>,
    exclude: HashSet<String>,
    backfill_days: i64,
    retention_days: i64,
    /// The token owner's Slack user ID (from auth.test).
    #[allow(dead_code)]
    self_user_id: String,
    /// Serializes the cursor read-compare-write of the live and catch-up tasks.
    cursor_lock: Mutex<()>,
}

impl SyncContext {
    fn store(&self) -> &SlackArchiveStore {
        self.archive.store()
    }

    /// Log an error and record it as the archive's last error.
    fn report_error(&self, msg: String) {
        error!("{msg}");
        self.archive.set_error(Some(msg));
    }

    /// Fetch all workspace users and store them.
    async fn sync_users(&self) {
        let users = match self.client.users_list().await {
            Ok(users) => users,
            Err(e) => return self.report_error(format!("Slack archive: users.list failed: {e}")),
        };
        for user in users {
            let id = user.id.clone();
            if let Err(e) = self.store().apply(&ArchiveEvent::UpsertUser(user)) {
                self.report_error(format!("Slack archive: failed to store user {id}: {e}"));
            }
        }
    }

    /// List the conversations the user is in, store them and return their IDs
    /// (excluded conversations left out). None if listing failed.
    async fn discover(&self) -> Option<Vec<String>> {
        let raw = match self.client.list_conversations().await {
            Ok(raw) => raw,
            Err(e) => {
                self.report_error(format!("Slack archive: conversation discovery failed: {e}"));
                return None;
            }
        };
        let mut ids = Vec::new();
        for conversation in raw.iter().filter_map(conversation_from_raw) {
            if self.exclude.contains(&conversation.id) {
                continue;
            }
            let id = conversation.id.clone();
            match self
                .store()
                .apply(&ArchiveEvent::UpsertConversation(conversation))
            {
                Ok(()) => ids.push(id),
                Err(e) => self.report_error(format!(
                    "Slack archive: failed to store conversation {id}: {e}"
                )),
            }
        }
        info!(count = ids.len(), "Slack archive: discovered conversations");
        Some(ids)
    }

    /// The stored cursor of a conversation, or None (also on read errors).
    fn cursor(&self, conversation_id: &str) -> Option<String> {
        match self.store().cursor(conversation_id) {
            Ok(cursor) => cursor,
            Err(e) => {
                self.report_error(format!(
                    "Slack archive: failed to read cursor of {conversation_id}: {e}"
                ));
                None
            }
        }
    }

    /// The current cursor of every known conversation.
    fn cursor_snapshot(&self) -> HashMap<String, String> {
        let conversations = match self.store().list_conversations() {
            Ok(conversations) => conversations,
            Err(e) => {
                self.report_error(format!("Slack archive: failed to list conversations: {e}"));
                return HashMap::new();
            }
        };
        conversations
            .into_iter()
            .filter_map(|c| self.cursor(&c.id).map(|cursor| (c.id, cursor)))
            .collect()
    }

    /// Move a conversation's cursor to `ts` if that is newer than the stored
    /// one. Unparseable timestamps are ignored.
    fn advance_cursor(&self, conversation_id: &str, ts: &str) {
        if ts_key(ts).is_none() {
            return;
        }
        // A poisoned lock only means a holder panicked; the guard is still usable.
        let _guard = self.cursor_lock.lock().unwrap_or_else(|e| e.into_inner());
        let is_newer = match self.store().cursor(conversation_id) {
            Ok(Some(current)) => compare_ts(ts, &current) == Ordering::Greater,
            Ok(None) => true,
            Err(e) => {
                // Without the current cursor we cannot tell whether `ts` is newer.
                self.report_error(format!(
                    "Slack archive: failed to read cursor of {conversation_id}, not advancing it: {e}"
                ));
                return;
            }
        };
        if !is_newer {
            return;
        }
        if let Err(e) = self.store().set_cursor(conversation_id, ts) {
            self.report_error(format!(
                "Slack archive: failed to set cursor of {conversation_id}: {e}"
            ));
        }
    }

    /// Apply one archive event; errors are logged and recorded.
    /// Returns the message ts the event refers to when it was applied.
    fn apply(&self, event: &ArchiveEvent) -> Option<String> {
        let (conversation_id, ts) = message_ref(event)?;
        if let Err(e) = self.store().apply(event) {
            self.report_error(format!(
                "Slack archive: failed to apply message {conversation_id}/{ts}: {e}"
            ));
            return None;
        }
        Some(ts.to_string())
    }

    /// Apply one live Socket Mode `events_api` event.
    fn apply_live_event(&self, event: &Value) {
        for archive_event in normalize_event(event) {
            let Some((conversation_id, _)) = message_ref(&archive_event) else {
                continue;
            };
            if self.exclude.contains(conversation_id) {
                continue;
            }
            let conversation_id = conversation_id.to_string();
            if let Some(ts) = self.apply(&archive_event) {
                self.archive.record_event();
                self.advance_cursor(&conversation_id, &ts);
            }
        }
    }

    /// Fetch and store the history of one conversation missed since
    /// `start_cursor` (None = backfill from the floor).
    async fn catch_up_conversation(
        &self,
        conversation_id: &str,
        start_cursor: Option<&str>,
    ) -> Result<(), String> {
        let now = chrono::Utc::now().timestamp();
        let backfill_floor = now - self.backfill_days * SECS_PER_DAY;
        let oldest = start_cursor.and_then(ts_to_unix).unwrap_or(backfill_floor);
        let history_from = (oldest - THREAD_LOOKBACK_DAYS * SECS_PER_DAY).max(backfill_floor);
        let oldest_str = oldest.to_string();

        let messages = self
            .client
            .history(conversation_id, Some(&history_from.to_string()))
            .await
            .map_err(|e| format!("conversations.history failed: {e}"))?;

        let mut newest: Option<String> = None;
        for message in &messages {
            self.apply_fetched(conversation_id, message, &mut newest);

            let Some(thread_ts) = thread_with_new_replies(message, oldest) else {
                continue;
            };
            let replies = self
                .client
                .replies(conversation_id, thread_ts, Some(&oldest_str))
                .await
                .map_err(|e| format!("conversations.replies failed for thread {thread_ts}: {e}"))?;
            for reply in &replies {
                self.apply_fetched(conversation_id, reply, &mut newest);
            }
        }

        if let Some(ts) = newest {
            self.advance_cursor(conversation_id, &ts);
        }
        Ok(())
    }

    /// Normalize and apply a message fetched from the Web API, tracking the
    /// newest ts applied.
    fn apply_fetched(&self, conversation_id: &str, raw: &Value, newest: &mut Option<String>) {
        let Some(event) = normalize_message(conversation_id, raw) else {
            return;
        };
        let Some(ts) = self.apply(&event) else {
            return;
        };
        if ts_key(&ts).is_none() {
            return;
        }
        let is_newer = newest
            .as_deref()
            .is_none_or(|current| compare_ts(&ts, current) == Ordering::Greater);
        if is_newer {
            *newest = Some(ts);
        }
    }

    /// Catch up the given conversations in order, each from its cursor in
    /// `start_cursors` (missing = backfill floor). Stops early on shutdown.
    /// When `track_progress` is set, backfill progress is recorded.
    async fn catch_up(
        &self,
        conversation_ids: &[String],
        start_cursors: &HashMap<String, String>,
        track_progress: bool,
        shutdown: &watch::Receiver<bool>,
    ) {
        let total = conversation_ids.len() as u64;
        if track_progress {
            self.archive.set_backfill(0, total);
        }
        for (index, conversation_id) in conversation_ids.iter().enumerate() {
            if *shutdown.borrow() {
                return;
            }
            let start_cursor = start_cursors.get(conversation_id).map(String::as_str);
            if let Err(e) = self
                .catch_up_conversation(conversation_id, start_cursor)
                .await
            {
                self.report_error(format!(
                    "Slack archive: catch-up of {conversation_id} failed: {e}"
                ));
            }
            if track_progress {
                self.archive.set_backfill(index as u64 + 1, total);
            }
        }
    }

    /// Re-discover conversations and catch up those without a cursor.
    async fn catch_up_new_conversations(&self, shutdown: &watch::Receiver<bool>) {
        let Some(ids) = self.discover().await else {
            return;
        };
        let new_ids: Vec<String> = ids
            .into_iter()
            .filter(|id| self.has_no_cursor(id))
            .collect();
        if !new_ids.is_empty() {
            info!(
                count = new_ids.len(),
                "Slack archive: catching up new conversations"
            );
            // These have no cursor, so they backfill from the floor.
            self.catch_up(&new_ids, &HashMap::new(), false, shutdown)
                .await;
        }
    }

    /// True if the conversation has no cursor yet. A read error is logged and
    /// counts as false, so the conversation is skipped rather than treated as new.
    fn has_no_cursor(&self, conversation_id: &str) -> bool {
        match self.store().cursor(conversation_id) {
            Ok(cursor) => cursor.is_none(),
            Err(e) => {
                self.report_error(format!(
                    "Slack archive: failed to read cursor of {conversation_id}, skipping it: {e}"
                ));
                false
            }
        }
    }

    /// Delete messages older than the retention period.
    fn prune(&self) {
        let cutoff = chrono::Utc::now().timestamp() - self.retention_days * SECS_PER_DAY;
        match self.store().prune(cutoff) {
            Ok(count) => info!(count, "Slack archive: pruned old messages"),
            Err(e) => self.report_error(format!("Slack archive: prune failed: {e}")),
        }
    }
}

/// Run Socket Mode and apply live events until shutdown.
async fn run_live_consumer(
    ctx: Arc<SyncContext>,
    app_token: String,
    shutdown: watch::Receiver<bool>,
) {
    let (tx, mut rx) = mpsc::channel(SOCKET_CHANNEL_CAPACITY);
    tokio::spawn(run_socket_mode(
        reqwest::Client::new(),
        app_token,
        SLACK_API_BASE.to_string(),
        tx,
        shutdown,
    ));

    // The channel closes when the Socket Mode task exits (on shutdown).
    while let Some(event) = rx.recv().await {
        match event {
            SocketEvent::Connected => {
                info!("Slack archive: Socket Mode connected");
                ctx.archive.set_connected(true);
            }
            SocketEvent::Disconnected { error } => {
                ctx.archive.set_connected(false);
                if let Some(e) = error {
                    ctx.report_error(format!("Slack archive: Socket Mode disconnected: {e}"));
                }
            }
            SocketEvent::Envelope {
                envelope_type,
                payload,
            } => {
                if envelope_type == "events_api" {
                    ctx.apply_live_event(&payload["payload"]["event"]);
                }
            }
        }
    }
    ctx.archive.set_connected(false);
    info!("Slack archive: live consumer stopped");
}

/// Initial catch-up, then periodic discovery and pruning until shutdown.
async fn run_catch_up_loop(
    ctx: Arc<SyncContext>,
    startup_cursors: HashMap<String, String>,
    mut shutdown: watch::Receiver<bool>,
) {
    if let Some(ids) = ctx.discover().await {
        ctx.catch_up(&ids, &startup_cursors, true, &shutdown).await;
        info!("Slack archive: initial catch-up finished");
    }
    if !*shutdown.borrow() {
        ctx.prune();
    }

    let mut discovery = interval_at(Instant::now() + DISCOVERY_INTERVAL, DISCOVERY_INTERVAL);
    discovery.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut prune = interval_at(Instant::now() + PRUNE_INTERVAL, PRUNE_INTERVAL);
    prune.set_missed_tick_behavior(MissedTickBehavior::Delay);

    while !*shutdown.borrow() {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = discovery.tick() => ctx.catch_up_new_conversations(&shutdown).await,
            _ = prune.tick() => ctx.prune(),
        }
    }
    ctx.archive.set_running(false);
    info!("Slack archive: sync stopped");
}

/// The conversation and message ts a message event refers to.
fn message_ref(event: &ArchiveEvent) -> Option<(&str, &str)> {
    match event {
        ArchiveEvent::UpsertMessage(m) => Some((&m.conversation_id, &m.ts)),
        ArchiveEvent::EditMessage {
            conversation_id,
            ts,
            ..
        }
        | ArchiveEvent::DeleteMessage {
            conversation_id,
            ts,
        } => Some((conversation_id, ts)),
        ArchiveEvent::UpsertConversation(_) | ArchiveEvent::UpsertUser(_) => None,
    }
}

/// The thread ts of a history message whose thread has replies newer than
/// `oldest` (unix seconds), or None.
fn thread_with_new_replies(message: &Value, oldest: i64) -> Option<&str> {
    if message["reply_count"].as_u64().unwrap_or(0) == 0 {
        return None;
    }
    let latest_reply = message["latest_reply"].as_str().and_then(ts_to_unix)?;
    if latest_reply < oldest {
        return None;
    }
    message["ts"].as_str()
}

/// Compare two Slack timestamps ("secs.micros") numerically.
/// Unparseable timestamps sort first.
fn compare_ts(a: &str, b: &str) -> Ordering {
    ts_key(a).cmp(&ts_key(b))
}

/// A Slack ts as (seconds, microseconds), or None if unparseable.
fn ts_key(ts: &str) -> Option<(i64, u32)> {
    let (secs, frac) = ts.split_once('.').unwrap_or((ts, ""));
    let secs = secs.parse().ok()?;
    let micros = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<6}").get(..6)?.parse().ok()?
    };
    Some((secs, micros))
}
