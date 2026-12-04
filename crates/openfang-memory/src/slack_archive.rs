//! Slack workspace archive store.
//!
//! Owns its own SQLite file (separate from the main memory substrate) holding
//! archived Slack conversations, messages, users and saved summaries, with an
//! FTS5 index over message text kept in sync by triggers.

use openfang_types::error::{OpenFangError, OpenFangResult};
use openfang_types::slack_archive::{
    ts_to_unix, ArchiveConversation, ArchiveCounts, ArchiveEvent, ArchiveFile, ArchiveMessage,
    ArchiveSummary, ArchiveUser, ConversationKind, MessageHit, SearchFilters,
};
use rusqlite::types::{Type, Value};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

/// Current archive schema version (stored in `PRAGMA user_version`).
const SCHEMA_VERSION: u32 = 1;

/// Maximum number of rows returned by `search` and `messages`.
const MAX_LIMIT: usize = 500;

/// Meta key holding the Slack workspace URL used to build permalinks.
const TEAM_URL_KEY: &str = "team_url";

/// Columns selected for every [`MessageHit`] query, in the order read by `hit_from_row`.
const HIT_SELECT: &str = "SELECT m.conversation_id, m.ts, m.thread_ts, m.user_id, m.text, \
     m.is_bot, m.bot_name, m.edited_ts, m.files_json, c.name, c.kind, \
     COALESCE(NULLIF(u.display_name, ''), NULLIF(u.handle, ''), NULLIF(m.bot_name, '')) \
     FROM messages m \
     LEFT JOIN conversations c ON c.id = m.conversation_id \
     LEFT JOIN users u ON u.id = m.user_id";

/// SQLite-backed store for the Slack archive.
///
/// Cheap to clone; clones share one connection behind a mutex. Events for
/// conversations in the exclude set are dropped and never written.
#[derive(Clone)]
pub struct SlackArchiveStore {
    conn: Arc<Mutex<Connection>>,
    exclude: Arc<HashSet<String>>,
}

impl SlackArchiveStore {
    /// Open (or create) the archive database at `path`, creating parent
    /// directories, enabling WAL and a busy timeout, and running migrations.
    pub fn open(path: &Path, exclude: HashSet<String>) -> OpenFangResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(db_err)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
            .map_err(db_err)?;
        Self::from_connection(conn, exclude)
    }

    /// Open an in-memory archive (for tests).
    pub fn open_in_memory(exclude: HashSet<String>) -> OpenFangResult<Self> {
        let conn = Connection::open_in_memory().map_err(db_err)?;
        Self::from_connection(conn, exclude)
    }

    fn from_connection(conn: Connection, exclude: HashSet<String>) -> OpenFangResult<Self> {
        run_migrations(&conn).map_err(db_err)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            exclude: Arc::new(exclude),
        })
    }

    fn lock(&self) -> OpenFangResult<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|e| OpenFangError::Internal(e.to_string()))
    }

    fn is_excluded(&self, conversation_id: &str) -> bool {
        self.exclude.contains(conversation_id)
    }

    /// Apply one change to the archive. Events for excluded conversations are dropped.
    pub fn apply(&self, event: &ArchiveEvent) -> OpenFangResult<()> {
        let conn = self.lock()?;
        match event {
            ArchiveEvent::UpsertMessage(m) => {
                if self.is_excluded(&m.conversation_id) {
                    return Ok(());
                }
                let files_json = serde_json::to_string(&m.files)
                    .map_err(|e| OpenFangError::Serialization(e.to_string()))?;
                conn.execute(
                    "INSERT INTO messages (conversation_id, ts, ts_unix, thread_ts, user_id, text,
                         is_bot, bot_name, edited_ts, files_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(conversation_id, ts) DO UPDATE SET
                         ts_unix = excluded.ts_unix,
                         thread_ts = excluded.thread_ts,
                         user_id = excluded.user_id,
                         text = excluded.text,
                         is_bot = excluded.is_bot,
                         bot_name = excluded.bot_name,
                         edited_ts = excluded.edited_ts,
                         files_json = excluded.files_json",
                    params![
                        m.conversation_id,
                        m.ts,
                        ts_to_unix(&m.ts),
                        m.thread_ts,
                        m.user_id,
                        m.text,
                        m.is_bot,
                        m.bot_name,
                        m.edited_ts,
                        files_json,
                    ],
                )
                .map_err(db_err)?;
            }
            ArchiveEvent::EditMessage {
                conversation_id,
                ts,
                text,
                edited_ts,
            } => {
                if self.is_excluded(conversation_id) {
                    return Ok(());
                }
                conn.execute(
                    "UPDATE messages SET text = ?3, edited_ts = ?4
                     WHERE conversation_id = ?1 AND ts = ?2",
                    params![conversation_id, ts, text, edited_ts],
                )
                .map_err(db_err)?;
            }
            ArchiveEvent::DeleteMessage {
                conversation_id,
                ts,
            } => {
                if self.is_excluded(conversation_id) {
                    return Ok(());
                }
                conn.execute(
                    "DELETE FROM messages WHERE conversation_id = ?1 AND ts = ?2",
                    params![conversation_id, ts],
                )
                .map_err(db_err)?;
            }
            ArchiveEvent::UpsertConversation(c) => {
                if self.is_excluded(&c.id) {
                    return Ok(());
                }
                conn.execute(
                    "INSERT INTO conversations (id, kind, name) VALUES (?1, ?2, ?3)
                     ON CONFLICT(id) DO UPDATE SET kind = excluded.kind, name = excluded.name",
                    params![c.id, c.kind.as_str(), c.name],
                )
                .map_err(db_err)?;
            }
            ArchiveEvent::UpsertUser(u) => {
                conn.execute(
                    "INSERT INTO users (id, handle, display_name, is_bot) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(id) DO UPDATE SET handle = excluded.handle,
                         display_name = excluded.display_name, is_bot = excluded.is_bot",
                    params![u.id, u.handle, u.display_name, u.is_bot],
                )
                .map_err(db_err)?;
            }
        }
        Ok(())
    }

    /// Search messages. A non-empty query is matched with FTS5 (ranked by
    /// bm25, then newest); otherwise results are newest first. Limit is capped at 500.
    pub fn search(&self, filters: &SearchFilters) -> OpenFangResult<Vec<MessageHit>> {
        let conn = self.lock()?;
        let team_url = read_team_url(&conn)?;
        let fts_query = fts5_query(&filters.query);

        let mut sql = String::from(HIT_SELECT);
        let mut conds: Vec<String> = Vec::new();
        let mut args: Vec<Value> = Vec::new();

        if let Some(q) = &fts_query {
            sql.push_str(" JOIN messages_fts ON messages_fts.rowid = m.rowid");
            conds.push("messages_fts MATCH ?".into());
            args.push(Value::Text(q.clone()));
        }
        push_in(
            &mut conds,
            &mut args,
            "m.conversation_id",
            &filters.conversation_ids,
        );
        let kinds: Vec<String> = filters
            .kinds
            .iter()
            .map(|k| k.as_str().to_string())
            .collect();
        push_in(&mut conds, &mut args, "COALESCE(c.kind, 'channel')", &kinds);
        if let Some(thread_ts) = &filters.thread_ts {
            conds.push("(m.ts = ? OR m.thread_ts = ?)".into());
            args.push(Value::Text(thread_ts.clone()));
            args.push(Value::Text(thread_ts.clone()));
        }
        push_common(
            &mut conds,
            &mut args,
            filters.since,
            filters.until,
            &filters.author_ids,
            filters.include_bots,
        );
        push_where(&mut sql, &conds);

        if fts_query.is_some() {
            sql.push_str(" ORDER BY bm25(messages_fts), m.ts_unix DESC, m.ts DESC");
        } else {
            sql.push_str(" ORDER BY m.ts_unix DESC, m.ts DESC");
        }
        sql.push_str(" LIMIT ?");
        args.push(Value::Integer(filters.limit.min(MAX_LIMIT) as i64));

        select_hits(&conn, team_url.as_deref(), &sql, args)
    }

    /// All messages of a thread (parent and replies), oldest first.
    pub fn thread(
        &self,
        conversation_id: &str,
        thread_ts: &str,
    ) -> OpenFangResult<Vec<MessageHit>> {
        let conn = self.lock()?;
        let team_url = read_team_url(&conn)?;
        let sql = format!(
            "{HIT_SELECT} WHERE m.conversation_id = ? AND (m.ts = ? OR m.thread_ts = ?) \
             ORDER BY m.ts_unix ASC, m.ts ASC"
        );
        let args = vec![
            Value::Text(conversation_id.to_string()),
            Value::Text(thread_ts.to_string()),
            Value::Text(thread_ts.to_string()),
        ];
        select_hits(&conn, team_url.as_deref(), &sql, args)
    }

    /// Messages in a time range (since inclusive, until exclusive), optionally
    /// restricted to one conversation and to authors, oldest first. Limit is capped at 500.
    pub fn messages(
        &self,
        conversation_id: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        author_ids: &[String],
        include_bots: bool,
        limit: usize,
    ) -> OpenFangResult<Vec<MessageHit>> {
        let conn = self.lock()?;
        let team_url = read_team_url(&conn)?;
        let mut sql = String::from(HIT_SELECT);
        let mut conds: Vec<String> = Vec::new();
        let mut args: Vec<Value> = Vec::new();
        if let Some(id) = conversation_id {
            conds.push("m.conversation_id = ?".into());
            args.push(Value::Text(id.to_string()));
        }
        push_common(
            &mut conds,
            &mut args,
            since,
            until,
            author_ids,
            include_bots,
        );
        push_where(&mut sql, &conds);
        sql.push_str(" ORDER BY m.ts_unix ASC, m.ts ASC LIMIT ?");
        args.push(Value::Integer(limit.min(MAX_LIMIT) as i64));
        select_hits(&conn, team_url.as_deref(), &sql, args)
    }

    /// Store the Slack workspace URL (e.g. "https://acme.slack.com/") used for
    /// permalinks. A missing trailing slash is added.
    pub fn set_team_url(&self, url: &str) -> OpenFangResult<()> {
        let url = if url.ends_with('/') {
            url.to_string()
        } else {
            format!("{url}/")
        };
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![TEAM_URL_KEY, url],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Sync cursor (latest seen ts) for a conversation.
    pub fn cursor(&self, conversation_id: &str) -> OpenFangResult<Option<String>> {
        let conn = self.lock()?;
        let cursor: Option<Option<String>> = conn
            .query_row(
                "SELECT cursor FROM conversations WHERE id = ?1",
                params![conversation_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        Ok(cursor.flatten())
    }

    /// Set the sync cursor for a conversation, inserting a placeholder
    /// conversation (kind channel, name = id) if unknown. Excluded ids are ignored.
    pub fn set_cursor(&self, conversation_id: &str, ts: &str) -> OpenFangResult<()> {
        if self.is_excluded(conversation_id) {
            return Ok(());
        }
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO conversations (id, kind, name, cursor) VALUES (?1, ?2, ?1, ?3)
             ON CONFLICT(id) DO UPDATE SET cursor = excluded.cursor",
            params![conversation_id, ConversationKind::Channel.as_str(), ts],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// All known conversations, ordered by name.
    pub fn list_conversations(&self) -> OpenFangResult<Vec<ArchiveConversation>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT id, kind, name FROM conversations ORDER BY name, id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                let kind: String = row.get(1)?;
                Ok(ArchiveConversation {
                    id: row.get(0)?,
                    kind: parse_kind(&kind),
                    name: row.get(2)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// Look up a user by ID.
    pub fn user(&self, id: &str) -> OpenFangResult<Option<ArchiveUser>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, handle, display_name, is_bot FROM users WHERE id = ?1",
            params![id],
            |row| {
                Ok(ArchiveUser {
                    id: row.get(0)?,
                    handle: row.get(1)?,
                    display_name: row.get(2)?,
                    is_bot: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(db_err)
    }

    /// Delete messages with `ts_unix < older_than_unix`. Returns the number deleted.
    pub fn prune(&self, older_than_unix: i64) -> OpenFangResult<usize> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM messages WHERE ts_unix < ?1",
            params![older_than_unix],
        )
        .map_err(db_err)
    }

    /// Save a summary for a window (YYYY-MM-DD dates), replacing any existing
    /// summary for the same window.
    pub fn save_summary(
        &self,
        window_start: &str,
        window_end: &str,
        markdown: &str,
    ) -> OpenFangResult<ArchiveSummary> {
        let created_at = chrono::Utc::now().to_rfc3339();
        let conn = self.lock()?;
        conn.query_row(
            "INSERT INTO summaries (window_start, window_end, created_at, markdown)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(window_start, window_end) DO UPDATE SET
                 created_at = excluded.created_at, markdown = excluded.markdown
             RETURNING id, window_start, window_end, created_at, markdown",
            params![window_start, window_end, created_at, markdown],
            summary_from_row,
        )
        .map_err(db_err)
    }

    /// Fetch a summary by ID.
    pub fn get_summary(&self, id: i64) -> OpenFangResult<Option<ArchiveSummary>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, window_start, window_end, created_at, markdown FROM summaries WHERE id = ?1",
            params![id],
            summary_from_row,
        )
        .optional()
        .map_err(db_err)
    }

    /// The latest summary whose `window_end` is before `before_date` (YYYY-MM-DD).
    pub fn previous_summary(&self, before_date: &str) -> OpenFangResult<Option<ArchiveSummary>> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT id, window_start, window_end, created_at, markdown FROM summaries
             WHERE window_end < ?1 ORDER BY window_end DESC, id DESC LIMIT 1",
            params![before_date],
            summary_from_row,
        )
        .optional()
        .map_err(db_err)
    }

    /// All summaries, newest window first.
    pub fn list_summaries(&self) -> OpenFangResult<Vec<ArchiveSummary>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, window_start, window_end, created_at, markdown FROM summaries
                 ORDER BY window_end DESC, id DESC",
            )
            .map_err(db_err)?;
        let rows = stmt.query_map([], summary_from_row).map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// Row counts per table.
    pub fn counts(&self) -> OpenFangResult<ArchiveCounts> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT (SELECT COUNT(*) FROM conversations), (SELECT COUNT(*) FROM messages),
                    (SELECT COUNT(*) FROM users), (SELECT COUNT(*) FROM summaries)",
            [],
            |row| {
                Ok(ArchiveCounts {
                    conversations: row.get::<_, i64>(0)? as u64,
                    messages: row.get::<_, i64>(1)? as u64,
                    users: row.get::<_, i64>(2)? as u64,
                    summaries: row.get::<_, i64>(3)? as u64,
                })
            },
        )
        .map_err(db_err)
    }
}

fn db_err(e: rusqlite::Error) -> OpenFangError {
    OpenFangError::Memory(e.to_string())
}

fn parse_kind(s: &str) -> ConversationKind {
    ConversationKind::parse(s).unwrap_or(ConversationKind::Channel)
}

/// Turn arbitrary user text into a safe FTS5 query: each whitespace-separated
/// term is quoted (embedded quotes doubled) and terms are ANDed implicitly.
fn fts5_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

/// Add `column IN (?, ?, ...)` when `values` is non-empty.
fn push_in(conds: &mut Vec<String>, args: &mut Vec<Value>, column: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }
    let marks = vec!["?"; values.len()].join(", ");
    conds.push(format!("{column} IN ({marks})"));
    args.extend(values.iter().map(|v| Value::Text(v.clone())));
}

/// Filters shared by `search` and `messages`: time range, authors, bots.
fn push_common(
    conds: &mut Vec<String>,
    args: &mut Vec<Value>,
    since: Option<i64>,
    until: Option<i64>,
    author_ids: &[String],
    include_bots: bool,
) {
    if let Some(since) = since {
        conds.push("m.ts_unix >= ?".into());
        args.push(Value::Integer(since));
    }
    if let Some(until) = until {
        conds.push("m.ts_unix < ?".into());
        args.push(Value::Integer(until));
    }
    push_in(conds, args, "m.user_id", author_ids);
    if !include_bots {
        conds.push("m.is_bot = 0".into());
    }
}

fn push_where(sql: &mut String, conds: &[String]) {
    if !conds.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conds.join(" AND "));
    }
}

fn read_team_url(conn: &Connection) -> OpenFangResult<Option<String>> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![TEAM_URL_KEY],
        |row| row.get(0),
    )
    .optional()
    .map_err(db_err)
}

/// Slack permalink for a message; replies carry `thread_ts` and `cid`.
fn permalink(team_url: &str, m: &ArchiveMessage) -> String {
    let mut link = format!(
        "{team_url}archives/{}/p{}",
        m.conversation_id,
        m.ts.replace('.', "")
    );
    if let Some(thread_ts) = m.thread_ts.as_deref().filter(|t| *t != m.ts) {
        link.push_str(&format!("?thread_ts={thread_ts}&cid={}", m.conversation_id));
    }
    link
}

fn select_hits(
    conn: &Connection,
    team_url: Option<&str>,
    sql: &str,
    args: Vec<Value>,
) -> OpenFangResult<Vec<MessageHit>> {
    let mut stmt = conn.prepare(sql).map_err(db_err)?;
    let rows = stmt
        .query_map(params_from_iter(args), |row| hit_from_row(row, team_url))
        .map_err(db_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
}

/// Map a row selected with [`HIT_SELECT`] to a [`MessageHit`].
fn hit_from_row(row: &Row<'_>, team_url: Option<&str>) -> rusqlite::Result<MessageHit> {
    let files_json: String = row.get(8)?;
    let files: Vec<ArchiveFile> = serde_json::from_str(&files_json)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(8, Type::Text, Box::new(e)))?;
    let message = ArchiveMessage {
        conversation_id: row.get(0)?,
        ts: row.get(1)?,
        thread_ts: row.get(2)?,
        user_id: row.get(3)?,
        text: row.get(4)?,
        is_bot: row.get(5)?,
        bot_name: row.get(6)?,
        edited_ts: row.get(7)?,
        files,
    };
    let conversation_name: Option<String> = row.get(9)?;
    let conversation_kind: Option<String> = row.get(10)?;
    Ok(MessageHit {
        conversation_name: conversation_name.unwrap_or_else(|| message.conversation_id.clone()),
        conversation_kind: conversation_kind
            .as_deref()
            .map(parse_kind)
            .unwrap_or(ConversationKind::Channel),
        author_name: row.get(11)?,
        permalink: team_url.map(|url| permalink(url, &message)),
        message,
    })
}

fn summary_from_row(row: &Row<'_>) -> rusqlite::Result<ArchiveSummary> {
    Ok(ArchiveSummary {
        id: row.get(0)?,
        window_start: row.get(1)?,
        window_end: row.get(2)?,
        created_at: row.get(3)?,
        markdown: row.get(4)?,
    })
}

// ---------------------------------------------------------------------------
// Migrations (same user_version pattern as `migration.rs`, for this file only)
// ---------------------------------------------------------------------------

fn run_migrations(conn: &Connection) -> rusqlite::Result<()> {
    let current: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap_or(0);
    if current < 1 {
        migrate_v1(conn)?;
    }
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

/// v1: conversations, messages (+ FTS5 index and sync triggers), users, meta, summaries.
fn migrate_v1(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS conversations (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            cursor TEXT
        );

        CREATE TABLE IF NOT EXISTS messages (
            conversation_id TEXT NOT NULL,
            ts TEXT NOT NULL,
            ts_unix INTEGER,
            thread_ts TEXT,
            user_id TEXT,
            text TEXT NOT NULL,
            is_bot INTEGER NOT NULL DEFAULT 0,
            bot_name TEXT,
            edited_ts TEXT,
            files_json TEXT NOT NULL DEFAULT '[]',
            PRIMARY KEY (conversation_id, ts)
        );
        CREATE INDEX IF NOT EXISTS idx_messages_ts_unix ON messages(ts_unix);
        CREATE INDEX IF NOT EXISTS idx_messages_thread ON messages(conversation_id, thread_ts);
        CREATE INDEX IF NOT EXISTS idx_messages_user ON messages(user_id);

        CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
            text, content='messages', content_rowid='rowid'
        );
        CREATE TRIGGER IF NOT EXISTS messages_fts_ai AFTER INSERT ON messages BEGIN
            INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
        END;
        CREATE TRIGGER IF NOT EXISTS messages_fts_ad AFTER DELETE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
        END;
        CREATE TRIGGER IF NOT EXISTS messages_fts_au AFTER UPDATE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
            INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
        END;

        CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            handle TEXT NOT NULL,
            display_name TEXT NOT NULL,
            is_bot INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS summaries (
            id INTEGER PRIMARY KEY,
            window_start TEXT NOT NULL,
            window_end TEXT NOT NULL,
            created_at TEXT NOT NULL,
            markdown TEXT NOT NULL,
            UNIQUE (window_start, window_end)
        );
        ",
    )
}

impl SlackArchiveStore {
    /// Find users whose ID, handle or display name equals `query`
    /// case-insensitively (exact match, not substring). Surrounding
    /// whitespace and one leading `@` are stripped first; an empty query
    /// returns no users. Results are ordered by ID.
    pub fn find_users(&self, query: &str) -> OpenFangResult<Vec<ArchiveUser>> {
        let trimmed = query.trim();
        let needle = trimmed.strip_prefix('@').unwrap_or(trimmed).to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT id, handle, display_name, is_bot FROM users ORDER BY id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ArchiveUser {
                    id: row.get(0)?,
                    handle: row.get(1)?,
                    display_name: row.get(2)?,
                    is_bot: row.get(3)?,
                })
            })
            .map_err(db_err)?;
        let mut found = Vec::new();
        for user in rows {
            let user = user.map_err(db_err)?;
            if [&user.id, &user.handle, &user.display_name]
                .iter()
                .any(|field| field.to_lowercase() == needle)
            {
                found.push(user);
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENERAL: &str = "C0123ABCD";
    const SECRET: &str = "G0456WXYZ";
    const DM: &str = "D0789QRST";
    const EXCLUDED: &str = "C0999HRPR";
    const ALICE: &str = "U01ALICE";
    const BOB: &str = "U02BOBBY";
    const DEPLOYBOT: &str = "U03BOTTY";

    fn store() -> SlackArchiveStore {
        SlackArchiveStore::open_in_memory(HashSet::new()).unwrap()
    }

    fn store_excluding(ids: &[&str]) -> SlackArchiveStore {
        SlackArchiveStore::open_in_memory(ids.iter().map(|s| s.to_string()).collect()).unwrap()
    }

    fn msg(conv: &str, ts: &str, user: &str, text: &str) -> ArchiveMessage {
        ArchiveMessage {
            conversation_id: conv.to_string(),
            ts: ts.to_string(),
            thread_ts: None,
            user_id: Some(user.to_string()),
            text: text.to_string(),
            is_bot: false,
            bot_name: None,
            edited_ts: None,
            files: Vec::new(),
        }
    }

    fn reply(conv: &str, ts: &str, thread_ts: &str, user: &str, text: &str) -> ArchiveMessage {
        ArchiveMessage {
            thread_ts: Some(thread_ts.to_string()),
            ..msg(conv, ts, user, text)
        }
    }

    fn bot_msg(conv: &str, ts: &str, text: &str) -> ArchiveMessage {
        ArchiveMessage {
            is_bot: true,
            bot_name: Some("deploybot".to_string()),
            ..msg(conv, ts, DEPLOYBOT, text)
        }
    }

    fn put(s: &SlackArchiveStore, m: ArchiveMessage) {
        s.apply(&ArchiveEvent::UpsertMessage(m)).unwrap();
    }

    fn conv(s: &SlackArchiveStore, id: &str, kind: ConversationKind, name: &str) {
        s.apply(&ArchiveEvent::UpsertConversation(ArchiveConversation {
            id: id.to_string(),
            kind,
            name: name.to_string(),
        }))
        .unwrap();
    }

    fn user(s: &SlackArchiveStore, id: &str, handle: &str, display: &str, is_bot: bool) {
        s.apply(&ArchiveEvent::UpsertUser(ArchiveUser {
            id: id.to_string(),
            handle: handle.to_string(),
            display_name: display.to_string(),
            is_bot,
        }))
        .unwrap();
    }

    fn q(query: &str) -> SearchFilters {
        SearchFilters {
            query: query.to_string(),
            include_bots: true,
            ..SearchFilters::default()
        }
    }

    fn tss(hits: &[MessageHit]) -> Vec<&str> {
        hits.iter().map(|h| h.message.ts.as_str()).collect()
    }

    /// A small realistic workspace used by the filter tests.
    fn seeded() -> SlackArchiveStore {
        let s = store();
        conv(&s, GENERAL, ConversationKind::Channel, "general");
        conv(&s, SECRET, ConversationKind::Private, "leadership");
        conv(&s, DM, ConversationKind::Im, "alice-bob");
        user(&s, ALICE, "alice", "Alice Anders", false);
        user(&s, BOB, "bob", "", false);
        user(&s, DEPLOYBOT, "deploybot", "Deploy Bot", true);
        put(
            &s,
            msg(
                GENERAL,
                "1733212800.000100",
                ALICE,
                "release planning for v2",
            ),
        );
        put(
            &s,
            msg(GENERAL, "1733216400.000200", BOB, "release notes drafted"),
        );
        put(
            &s,
            bot_msg(GENERAL, "1733220000.000300", "release deployed to prod"),
        );
        put(
            &s,
            msg(SECRET, "1733223600.000400", ALICE, "release budget review"),
        );
        put(&s, msg(DM, "1733227200.000500", BOB, "lunch tomorrow?"));
        s
    }

    // ----- apply ---------------------------------------------------------

    #[test]
    fn apply_upsert_message_inserts_and_replaces() {
        let s = store();
        let mut m = msg(GENERAL, "1733212800.000100", ALICE, "first draft");
        m.files = vec![ArchiveFile {
            name: "plan.pdf".into(),
            filetype: "pdf".into(),
            permalink: "https://acme.slack.com/files/U01ALICE/F01/plan.pdf".into(),
        }];
        put(&s, m.clone());
        let got = s
            .messages(Some(GENERAL), None, None, &[], true, 10)
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].message, m);

        let m2 = ArchiveMessage {
            text: "second draft".into(),
            files: Vec::new(),
            ..m.clone()
        };
        put(&s, m2.clone());
        let got = s
            .messages(Some(GENERAL), None, None, &[], true, 10)
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].message, m2);
        assert_eq!(s.counts().unwrap().messages, 1);
        assert!(s.search(&q("first")).unwrap().is_empty());
        assert_eq!(s.search(&q("second")).unwrap().len(), 1);
    }

    #[test]
    fn apply_edit_overwrites_text_and_edited_ts() {
        let s = store();
        put(
            &s,
            msg(GENERAL, "1733212800.000100", ALICE, "teh deploy is done"),
        );
        s.apply(&ArchiveEvent::EditMessage {
            conversation_id: GENERAL.into(),
            ts: "1733212800.000100".into(),
            text: "the deploy is done".into(),
            edited_ts: Some("1733212860.000900".into()),
        })
        .unwrap();
        let got = s.messages(None, None, None, &[], true, 10).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].message.text, "the deploy is done");
        assert_eq!(
            got[0].message.edited_ts.as_deref(),
            Some("1733212860.000900")
        );
        assert!(s.search(&q("teh")).unwrap().is_empty());
        assert_eq!(s.search(&q("the deploy")).unwrap().len(), 1);
    }

    #[test]
    fn apply_hard_delete_removes_from_table_and_search() {
        let s = store();
        put(
            &s,
            msg(
                GENERAL,
                "1733212800.000100",
                ALICE,
                "oops wrong channel password",
            ),
        );
        put(
            &s,
            msg(
                GENERAL,
                "1733212900.000100",
                BOB,
                "password reset instructions",
            ),
        );
        assert_eq!(s.search(&q("password")).unwrap().len(), 2);
        s.apply(&ArchiveEvent::DeleteMessage {
            conversation_id: GENERAL.into(),
            ts: "1733212800.000100".into(),
        })
        .unwrap();
        assert_eq!(s.counts().unwrap().messages, 1);
        let hits = s.search(&q("password")).unwrap();
        assert_eq!(tss(&hits), vec!["1733212900.000100"]);
        assert!(s.search(&q("oops")).unwrap().is_empty());
        assert!(s
            .search(&q(""))
            .unwrap()
            .iter()
            .all(|h| h.message.ts != "1733212800.000100"));
    }

    #[test]
    fn apply_upsert_conversation_does_not_clobber_cursor() {
        let s = store();
        conv(&s, GENERAL, ConversationKind::Channel, "general");
        s.set_cursor(GENERAL, "1733212800.000100").unwrap();
        conv(&s, GENERAL, ConversationKind::Private, "general-renamed");
        assert_eq!(
            s.cursor(GENERAL).unwrap().as_deref(),
            Some("1733212800.000100")
        );
        let list = s.list_conversations().unwrap();
        assert_eq!(
            list,
            vec![ArchiveConversation {
                id: GENERAL.into(),
                kind: ConversationKind::Private,
                name: "general-renamed".into(),
            }]
        );
    }

    #[test]
    fn apply_upsert_user_inserts_and_updates() {
        let s = store();
        user(&s, ALICE, "alice", "Alice", false);
        user(&s, ALICE, "alice.a", "Alice Anders", false);
        assert_eq!(
            s.user(ALICE).unwrap(),
            Some(ArchiveUser {
                id: ALICE.into(),
                handle: "alice.a".into(),
                display_name: "Alice Anders".into(),
                is_bot: false,
            })
        );
        assert_eq!(s.user("U404NOPE").unwrap(), None);
        assert_eq!(s.counts().unwrap().users, 1);
    }

    #[test]
    fn apply_drops_all_events_for_excluded_conversations() {
        let s = store_excluding(&[EXCLUDED]);
        conv(&s, EXCLUDED, ConversationKind::Private, "hr-private");
        put(
            &s,
            msg(EXCLUDED, "1733212800.000100", ALICE, "salary details"),
        );
        s.apply(&ArchiveEvent::EditMessage {
            conversation_id: EXCLUDED.into(),
            ts: "1733212800.000100".into(),
            text: "salary details edited".into(),
            edited_ts: Some("1733212900.000100".into()),
        })
        .unwrap();
        s.apply(&ArchiveEvent::DeleteMessage {
            conversation_id: EXCLUDED.into(),
            ts: "1733212800.000100".into(),
        })
        .unwrap();
        // A non-excluded conversation still works.
        put(
            &s,
            msg(
                GENERAL,
                "1733212800.000100",
                ALICE,
                "salary bands are public",
            ),
        );

        let c = s.counts().unwrap();
        assert_eq!(c.conversations, 0);
        assert_eq!(c.messages, 1);
        assert!(s.list_conversations().unwrap().is_empty());
        let hits = s.search(&q("salary")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.conversation_id, GENERAL);
        assert!(s
            .messages(Some(EXCLUDED), None, None, &[], true, 10)
            .unwrap()
            .is_empty());
    }

    // ----- search --------------------------------------------------------

    #[test]
    fn search_empty_query_returns_newest_first() {
        let s = seeded();
        let hits = s.search(&q("")).unwrap();
        assert_eq!(
            tss(&hits),
            vec![
                "1733227200.000500",
                "1733223600.000400",
                "1733220000.000300",
                "1733216400.000200",
                "1733212800.000100",
            ]
        );
        // Whitespace-only is treated as empty.
        assert_eq!(s.search(&q("   ")).unwrap().len(), 5);
    }

    #[test]
    fn search_fts_matches_and_ranks_by_bm25_then_newest() {
        let s = store();
        // Equal-relevance documents: tie broken newest first.
        put(
            &s,
            msg(GENERAL, "1733212800.000100", ALICE, "kubernetes upgrade"),
        );
        put(
            &s,
            msg(GENERAL, "1733216400.000100", ALICE, "kubernetes upgrade"),
        );
        // Unrelated message is not matched.
        put(&s, msg(GENERAL, "1733220000.000100", ALICE, "coffee break"));
        let hits = s.search(&q("kubernetes")).unwrap();
        assert_eq!(tss(&hits), vec!["1733216400.000100", "1733212800.000100"]);

        // A more relevant (term-dense, short) doc outranks a newer weak match.
        let s = store();
        put(
            &s,
            msg(GENERAL, "1733212800.000100", ALICE, "outage outage outage"),
        );
        put(
            &s,
            msg(
                GENERAL,
                "1733216400.000100",
                ALICE,
                "a long message about many things including lunch plans weather \
                 and finally one mention of an outage somewhere near the end",
            ),
        );
        let hits = s.search(&q("outage")).unwrap();
        assert_eq!(tss(&hits), vec!["1733212800.000100", "1733216400.000100"]);
    }

    #[test]
    fn search_multi_term_query_requires_all_terms() {
        let s = seeded();
        let hits = s.search(&q("release notes")).unwrap();
        assert_eq!(tss(&hits), vec!["1733216400.000200"]);
    }

    #[test]
    fn search_since_inclusive_until_exclusive() {
        let s = seeded();
        let f = SearchFilters {
            since: Some(1_733_216_400),
            until: Some(1_733_223_600),
            ..q("")
        };
        assert_eq!(
            tss(&s.search(&f).unwrap()),
            vec!["1733220000.000300", "1733216400.000200"]
        );
        let f = SearchFilters {
            since: Some(1_733_216_400),
            until: Some(1_733_223_600),
            ..q("release")
        };
        let hits = s.search(&f).unwrap();
        let mut got = tss(&hits);
        got.sort();
        assert_eq!(got, vec!["1733216400.000200", "1733220000.000300"]);
    }

    #[test]
    fn search_conversation_ids_filter() {
        let s = seeded();
        let f = SearchFilters {
            conversation_ids: vec![SECRET.into(), DM.into()],
            ..q("")
        };
        assert_eq!(
            tss(&s.search(&f).unwrap()),
            vec!["1733227200.000500", "1733223600.000400"]
        );
        let f = SearchFilters {
            conversation_ids: vec![SECRET.into()],
            ..q("release")
        };
        assert_eq!(tss(&s.search(&f).unwrap()), vec!["1733223600.000400"]);
    }

    #[test]
    fn search_kinds_filter_including_unknown_conversation_as_channel() {
        let s = seeded();
        put(
            &s,
            msg(
                "C0555UNKN",
                "1733230800.000600",
                ALICE,
                "release from unknown channel",
            ),
        );
        let f = SearchFilters {
            kinds: vec![ConversationKind::Private, ConversationKind::Im],
            ..q("")
        };
        assert_eq!(
            tss(&s.search(&f).unwrap()),
            vec!["1733227200.000500", "1733223600.000400"]
        );
        let f = SearchFilters {
            kinds: vec![ConversationKind::Channel],
            ..q("release")
        };
        let hits = s.search(&f).unwrap();
        let mut got = tss(&hits);
        got.sort();
        assert_eq!(
            got,
            vec![
                "1733212800.000100",
                "1733216400.000200",
                "1733220000.000300",
                "1733230800.000600"
            ]
        );
        let f = SearchFilters {
            kinds: vec![ConversationKind::Mpim],
            ..q("")
        };
        assert!(s.search(&f).unwrap().is_empty());
    }

    #[test]
    fn search_author_ids_filter() {
        let s = seeded();
        let f = SearchFilters {
            author_ids: vec![BOB.into()],
            ..q("")
        };
        assert_eq!(
            tss(&s.search(&f).unwrap()),
            vec!["1733227200.000500", "1733216400.000200"]
        );
        let f = SearchFilters {
            author_ids: vec![ALICE.into(), BOB.into()],
            ..q("release")
        };
        assert_eq!(s.search(&f).unwrap().len(), 3);
    }

    #[test]
    fn search_thread_ts_matches_parent_and_replies() {
        let s = store();
        let parent_ts = "1733212800.000100";
        put(
            &s,
            ArchiveMessage {
                thread_ts: Some(parent_ts.into()),
                ..msg(GENERAL, parent_ts, ALICE, "incident thread")
            },
        );
        put(
            &s,
            reply(
                GENERAL,
                "1733212860.000200",
                parent_ts,
                BOB,
                "looking into incident",
            ),
        );
        put(
            &s,
            reply(
                GENERAL,
                "1733212920.000300",
                parent_ts,
                ALICE,
                "incident resolved",
            ),
        );
        put(
            &s,
            msg(
                GENERAL,
                "1733213000.000400",
                BOB,
                "unrelated incident chatter",
            ),
        );
        put(
            &s,
            reply(
                GENERAL,
                "1733213100.000500",
                "1733213000.000400",
                ALICE,
                "other thread",
            ),
        );
        let f = SearchFilters {
            thread_ts: Some(parent_ts.into()),
            ..q("")
        };
        assert_eq!(
            tss(&s.search(&f).unwrap()),
            vec!["1733212920.000300", "1733212860.000200", parent_ts]
        );
        let f = SearchFilters {
            thread_ts: Some(parent_ts.into()),
            ..q("resolved")
        };
        assert_eq!(tss(&s.search(&f).unwrap()), vec!["1733212920.000300"]);
    }

    #[test]
    fn search_include_bots_toggle() {
        let s = seeded();
        let off = SearchFilters {
            include_bots: false,
            ..q("release")
        };
        let hits = s.search(&off).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|h| !h.message.is_bot));
        let on = q("release");
        let hits = s.search(&on).unwrap();
        assert_eq!(hits.len(), 4);
        assert!(hits.iter().any(|h| h.message.is_bot));
        // Default filters exclude bots.
        assert!(s
            .search(&SearchFilters::default())
            .unwrap()
            .iter()
            .all(|h| !h.message.is_bot));
    }

    #[test]
    fn search_limit_applied_and_capped_at_500() {
        let s = store();
        for i in 0..520i64 {
            put(
                &s,
                msg(
                    GENERAL,
                    &format!("{}.{:06}", 1_733_212_800 + i, i),
                    ALICE,
                    "standup notes",
                ),
            );
        }
        let f = SearchFilters {
            limit: 7,
            ..q("standup")
        };
        assert_eq!(s.search(&f).unwrap().len(), 7);
        let f = SearchFilters {
            limit: 10_000,
            ..q("standup")
        };
        assert_eq!(s.search(&f).unwrap().len(), 500);
        let f = SearchFilters {
            limit: usize::MAX,
            ..q("")
        };
        assert_eq!(s.search(&f).unwrap().len(), 500);
    }

    #[test]
    fn search_fts_special_characters_never_error() {
        let s = seeded();
        put(
            &s,
            msg(
                GENERAL,
                "1733240000.000100",
                ALICE,
                "use C++ and node:18 (beta) -rf ^caret",
            ),
        );
        let queries = [
            "\"",
            "\"\"",
            "\"unbalanced",
            "unbalanced\"",
            "*",
            "release*",
            "AND",
            "release AND",
            "OR NOT",
            "NOT release",
            "NEAR(",
            "NEAR(release notes, 2)",
            "-",
            "-release",
            ":",
            "text:release",
            "(",
            ")",
            "(release",
            "^",
            "^release",
            "{text}: release",
            "C++",
            "node:18",
            "'single' quotes",
            "a\"b\"c",
            "release \"notes",
            "\u{1F680} launch",
            "%_\\",
        ];
        for query in queries {
            let res = s.search(&q(query));
            assert!(res.is_ok(), "query {query:?} errored: {:?}", res.err());
        }
        // Operators are treated as literal terms, not syntax.
        assert!(s.search(&q("release AND")).unwrap().is_empty());
        assert_eq!(s.search(&q("node:18")).unwrap().len(), 1);
    }

    #[test]
    fn search_hit_resolves_conversation_and_author_names() {
        let s = seeded();
        put(
            &s,
            msg(
                "C0555UNKN",
                "1733230800.000600",
                "U09GHOST",
                "hello from nowhere",
            ),
        );
        user(&s, "U10BLANK", "", "", false);
        put(
            &s,
            msg(GENERAL, "1733231000.000700", "U10BLANK", "blank names here"),
        );

        let hit = &s.search(&q("planning")).unwrap()[0];
        assert_eq!(hit.conversation_name, "general");
        assert_eq!(hit.conversation_kind, ConversationKind::Channel);
        assert_eq!(hit.author_name.as_deref(), Some("Alice Anders"));

        let hit = &s.search(&q("budget")).unwrap()[0];
        assert_eq!(hit.conversation_name, "leadership");
        assert_eq!(hit.conversation_kind, ConversationKind::Private);

        // Empty display_name falls back to handle.
        let hit = &s.search(&q("drafted")).unwrap()[0];
        assert_eq!(hit.author_name.as_deref(), Some("bob"));

        // Unknown conversation: name = id, kind Channel. Unknown user: None.
        let hit = &s.search(&q("nowhere")).unwrap()[0];
        assert_eq!(hit.conversation_name, "C0555UNKN");
        assert_eq!(hit.conversation_kind, ConversationKind::Channel);
        assert_eq!(hit.author_name, None);

        // Both names empty: None.
        let hit = &s.search(&q("blank")).unwrap()[0];
        assert_eq!(hit.author_name, None);
    }

    // ----- permalinks ----------------------------------------------------

    #[test]
    fn permalink_none_without_team_url() {
        let s = seeded();
        assert!(s
            .search(&q(""))
            .unwrap()
            .iter()
            .all(|h| h.permalink.is_none()));
    }

    #[test]
    fn permalink_top_level_parent_and_reply() {
        let s = store();
        s.set_team_url("https://acme.slack.com/").unwrap();
        put(&s, msg("C0123", "1733212800.000100", ALICE, "top level"));
        put(
            &s,
            ArchiveMessage {
                thread_ts: Some("1733212900.000100".into()),
                ..msg("C0123", "1733212900.000100", ALICE, "thread parent")
            },
        );
        put(
            &s,
            reply(
                "C0123",
                "1733213000.000200",
                "1733212900.000100",
                BOB,
                "a reply",
            ),
        );

        let link = |text: &str| s.search(&q(text)).unwrap()[0].permalink.clone();
        assert_eq!(
            link("top").as_deref(),
            Some("https://acme.slack.com/archives/C0123/p1733212800000100")
        );
        assert_eq!(
            link("parent").as_deref(),
            Some("https://acme.slack.com/archives/C0123/p1733212900000100")
        );
        assert_eq!(
            link("reply").as_deref(),
            Some(
                "https://acme.slack.com/archives/C0123/p1733213000000200\
                 ?thread_ts=1733212900.000100&cid=C0123"
            )
        );
        // Permalinks also present on thread() and messages() results.
        let t = s.thread("C0123", "1733212900.000100").unwrap();
        assert_eq!(t.len(), 2);
        assert!(t.iter().all(|h| h.permalink.is_some()));
        let m = s.messages(None, None, None, &[], true, 10).unwrap();
        assert!(m.iter().all(|h| h.permalink.is_some()));
    }

    #[test]
    fn permalink_team_url_without_trailing_slash() {
        let s = store();
        s.set_team_url("https://acme.slack.com").unwrap();
        put(&s, msg("C0123", "1733212800.000100", ALICE, "top level"));
        assert_eq!(
            s.search(&q("")).unwrap()[0].permalink.as_deref(),
            Some("https://acme.slack.com/archives/C0123/p1733212800000100")
        );
    }

    // ----- thread / messages ---------------------------------------------

    #[test]
    fn thread_returns_parent_and_replies_oldest_first() {
        let s = store();
        let parent = "1733212800.000100";
        // Insert out of order; also a same-ts thread in another conversation.
        put(
            &s,
            reply(GENERAL, "1733212920.000300", parent, ALICE, "third"),
        );
        put(
            &s,
            ArchiveMessage {
                thread_ts: Some(parent.into()),
                ..msg(GENERAL, parent, ALICE, "first")
            },
        );
        put(
            &s,
            reply(GENERAL, "1733212860.000200", parent, BOB, "second"),
        );
        put(
            &s,
            bot_msg(GENERAL, "1733212990.000400", "bot not in thread"),
        );
        put(
            &s,
            reply(SECRET, "1733212870.000200", parent, BOB, "other conv"),
        );
        put(&s, msg(GENERAL, "1733213000.000500", BOB, "not in thread"));

        let t = s.thread(GENERAL, parent).unwrap();
        assert_eq!(
            tss(&t),
            vec![parent, "1733212860.000200", "1733212920.000300"]
        );
        assert!(s.thread(GENERAL, "1733299999.000000").unwrap().is_empty());
    }

    #[test]
    fn messages_filters_and_oldest_first() {
        let s = seeded();
        let all = s.messages(None, None, None, &[], true, 100).unwrap();
        assert_eq!(
            tss(&all),
            vec![
                "1733212800.000100",
                "1733216400.000200",
                "1733220000.000300",
                "1733223600.000400",
                "1733227200.000500",
            ]
        );
        let no_bots = s.messages(None, None, None, &[], false, 100).unwrap();
        assert_eq!(no_bots.len(), 4);
        assert!(no_bots.iter().all(|h| !h.message.is_bot));
        let general = s
            .messages(Some(GENERAL), None, None, &[], true, 100)
            .unwrap();
        assert_eq!(general.len(), 3);
        let range = s
            .messages(
                None,
                Some(1_733_216_400),
                Some(1_733_223_600),
                &[],
                true,
                100,
            )
            .unwrap();
        assert_eq!(tss(&range), vec!["1733216400.000200", "1733220000.000300"]);
        let alice = s
            .messages(None, None, None, &[ALICE.to_string()], true, 100)
            .unwrap();
        assert_eq!(tss(&alice), vec!["1733212800.000100", "1733223600.000400"]);
        let limited = s.messages(None, None, None, &[], true, 2).unwrap();
        assert_eq!(
            tss(&limited),
            vec!["1733212800.000100", "1733216400.000200"]
        );
    }

    #[test]
    fn messages_limit_capped_at_500() {
        let s = store();
        for i in 0..505i64 {
            put(
                &s,
                msg(
                    GENERAL,
                    &format!("{}.000001", 1_733_212_800 + i),
                    ALICE,
                    "x",
                ),
            );
        }
        assert_eq!(
            s.messages(None, None, None, &[], true, usize::MAX)
                .unwrap()
                .len(),
            500
        );
    }

    // ----- cursors / conversations / users ---------------------------------

    #[test]
    fn cursor_round_trip_and_placeholder_conversation() {
        let s = store_excluding(&[EXCLUDED]);
        assert_eq!(s.cursor(GENERAL).unwrap(), None);
        conv(&s, GENERAL, ConversationKind::Channel, "general");
        assert_eq!(s.cursor(GENERAL).unwrap(), None);
        s.set_cursor(GENERAL, "1733212800.000100").unwrap();
        assert_eq!(
            s.cursor(GENERAL).unwrap().as_deref(),
            Some("1733212800.000100")
        );
        s.set_cursor(GENERAL, "1733216400.000200").unwrap();
        assert_eq!(
            s.cursor(GENERAL).unwrap().as_deref(),
            Some("1733216400.000200")
        );
        // Name not clobbered by set_cursor.
        assert_eq!(s.list_conversations().unwrap()[0].name, "general");

        // Unknown conversation gets a placeholder.
        s.set_cursor(DM, "1733220000.000300").unwrap();
        assert_eq!(s.cursor(DM).unwrap().as_deref(), Some("1733220000.000300"));
        // Excluded conversation is ignored.
        s.set_cursor(EXCLUDED, "1733220000.000300").unwrap();
        assert_eq!(s.cursor(EXCLUDED).unwrap(), None);
        assert_eq!(s.counts().unwrap().conversations, 2);
    }

    #[test]
    fn list_conversations_returns_all() {
        let s = seeded();
        let mut list = s.list_conversations().unwrap();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            list,
            vec![
                ArchiveConversation {
                    id: GENERAL.into(),
                    kind: ConversationKind::Channel,
                    name: "general".into()
                },
                ArchiveConversation {
                    id: DM.into(),
                    kind: ConversationKind::Im,
                    name: "alice-bob".into()
                },
                ArchiveConversation {
                    id: SECRET.into(),
                    kind: ConversationKind::Private,
                    name: "leadership".into()
                },
            ]
        );
    }

    #[test]
    fn user_lookup() {
        let s = seeded();
        let bot = s.user(DEPLOYBOT).unwrap().unwrap();
        assert!(bot.is_bot);
        assert_eq!(bot.display_name, "Deploy Bot");
        assert_eq!(s.user(BOB).unwrap().unwrap().handle, "bob");
        assert!(s.user("U404NOPE").unwrap().is_none());
    }

    // ----- prune -----------------------------------------------------------

    #[test]
    fn prune_deletes_strictly_older_and_returns_count() {
        let s = seeded();
        let n = s.prune(1_733_220_000).unwrap();
        assert_eq!(n, 2);
        let left = s.messages(None, None, None, &[], true, 100).unwrap();
        assert_eq!(
            tss(&left),
            vec![
                "1733220000.000300",
                "1733223600.000400",
                "1733227200.000500"
            ]
        );
        // Pruned rows are gone from search too.
        assert!(s.search(&q("planning")).unwrap().is_empty());
        assert_eq!(s.prune(1_733_220_000).unwrap(), 0);
        assert_eq!(s.prune(i64::MAX).unwrap(), 3);
        assert_eq!(s.counts().unwrap().messages, 0);
    }

    // ----- summaries -------------------------------------------------------

    #[test]
    fn save_summary_replaces_same_window() {
        let s = store();
        let a = s
            .save_summary("2024-12-02", "2024-12-06", "# Week 49\nv1")
            .unwrap();
        assert_eq!(a.window_start, "2024-12-02");
        assert_eq!(a.window_end, "2024-12-06");
        assert_eq!(a.markdown, "# Week 49\nv1");
        assert!(chrono::DateTime::parse_from_rfc3339(&a.created_at).is_ok());

        let b = s
            .save_summary("2024-12-02", "2024-12-06", "# Week 49\nv2")
            .unwrap();
        assert_eq!(b.id, a.id);
        assert_eq!(b.markdown, "# Week 49\nv2");
        assert_eq!(s.counts().unwrap().summaries, 1);
        assert_eq!(s.get_summary(a.id).unwrap(), Some(b.clone()));
        assert_eq!(s.list_summaries().unwrap(), vec![b]);

        // Different window (same end, different start) is a separate summary.
        s.save_summary("2024-12-05", "2024-12-06", "partial")
            .unwrap();
        assert_eq!(s.counts().unwrap().summaries, 2);
    }

    #[test]
    fn get_summary_unknown_id_is_none() {
        let s = store();
        assert_eq!(s.get_summary(42).unwrap(), None);
    }

    #[test]
    fn previous_summary_latest_strictly_before() {
        let s = store();
        assert_eq!(s.previous_summary("2024-12-20").unwrap(), None);
        let w48 = s.save_summary("2024-11-25", "2024-11-29", "w48").unwrap();
        let w50 = s.save_summary("2024-12-09", "2024-12-13", "w50").unwrap();
        let w49 = s.save_summary("2024-12-02", "2024-12-06", "w49").unwrap();

        assert_eq!(s.previous_summary("2024-12-20").unwrap(), Some(w50));
        // window_end == before is excluded.
        assert_eq!(s.previous_summary("2024-12-13").unwrap(), Some(w49.clone()));
        assert_eq!(s.previous_summary("2024-12-09").unwrap(), Some(w49));
        assert_eq!(s.previous_summary("2024-12-06").unwrap(), Some(w48.clone()));
        assert_eq!(s.previous_summary("2024-11-30").unwrap(), Some(w48));
        assert_eq!(s.previous_summary("2024-11-29").unwrap(), None);
    }

    #[test]
    fn list_summaries_newest_first() {
        let s = store();
        assert!(s.list_summaries().unwrap().is_empty());
        s.save_summary("2024-12-02", "2024-12-06", "w49").unwrap();
        s.save_summary("2024-12-09", "2024-12-13", "w50").unwrap();
        s.save_summary("2024-11-25", "2024-11-29", "w48").unwrap();
        let ends: Vec<String> = s
            .list_summaries()
            .unwrap()
            .into_iter()
            .map(|x| x.window_end)
            .collect();
        assert_eq!(ends, vec!["2024-12-13", "2024-12-06", "2024-11-29"]);
    }

    // ----- counts ----------------------------------------------------------

    #[test]
    fn counts_reflect_each_table() {
        let s = store();
        assert_eq!(s.counts().unwrap(), ArchiveCounts::default());
        let s = seeded();
        s.save_summary("2024-12-02", "2024-12-06", "w49").unwrap();
        assert_eq!(
            s.counts().unwrap(),
            ArchiveCounts {
                conversations: 3,
                messages: 5,
                users: 3,
                summaries: 1,
            }
        );
    }

    // ----- open (file-backed) ----------------------------------------------

    #[test]
    fn open_creates_nested_parent_and_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a").join("b").join("slack_archive.db");
        assert!(!path.parent().unwrap().exists());
        {
            let s = SlackArchiveStore::open(&path, HashSet::new()).unwrap();
            conv(&s, GENERAL, ConversationKind::Channel, "general");
            user(&s, ALICE, "alice", "Alice Anders", false);
            put(
                &s,
                msg(
                    GENERAL,
                    "1733212800.000100",
                    ALICE,
                    "persisted release notes",
                ),
            );
            s.set_cursor(GENERAL, "1733212800.000100").unwrap();
            s.set_team_url("https://acme.slack.com/").unwrap();
            s.save_summary("2024-12-02", "2024-12-06", "w49").unwrap();
        }
        assert!(path.exists());
        let s = SlackArchiveStore::open(&path, HashSet::new()).unwrap();
        assert_eq!(
            s.counts().unwrap(),
            ArchiveCounts {
                conversations: 1,
                messages: 1,
                users: 1,
                summaries: 1,
            }
        );
        assert_eq!(
            s.cursor(GENERAL).unwrap().as_deref(),
            Some("1733212800.000100")
        );
        let hits = s.search(&q("release")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].permalink.as_deref(),
            Some("https://acme.slack.com/archives/C0123ABCD/p1733212800000100")
        );
        assert_eq!(hits[0].author_name.as_deref(), Some("Alice Anders"));
    }
}
