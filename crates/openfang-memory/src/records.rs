//! Agent records — an append-only, ordered event log per agent.
//!
//! Rows live in the `agent_records` table of the main memory database. They are
//! never updated; the only deletion is time-based retention (`prune`).

use chrono::{DateTime, SecondsFormat, Utc};
use openfang_types::agent::AgentId;
use openfang_types::error::{OpenFangError, OpenFangResult};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// One stored record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Monotonic row id; gives the order of events.
    pub id: i64,
    /// Stream name, e.g. `"pr-reviewer"`.
    pub stream: String,
    /// Subject within the stream, e.g. `"owner/repo#12"`.
    pub subject: String,
    /// Event kind, e.g. `"review_posted"`.
    pub kind: String,
    /// Event payload (a JSON object).
    pub data: serde_json::Value,
    /// RFC3339 UTC creation time.
    pub created_at: String,
}

/// Which end of a stream a limited query selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordOrder {
    /// The oldest matching rows.
    #[default]
    Asc,
    /// The newest matching rows.
    Desc,
}

/// Filters for [`RecordStore::query`].
#[derive(Debug, Clone)]
pub struct RecordQuery {
    /// Stream to read (required).
    pub stream: String,
    /// Only rows with this subject.
    pub subject: Option<String>,
    /// Only rows of this kind.
    pub kind: Option<String>,
    /// Only rows created at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Maximum number of rows.
    pub limit: usize,
    /// Select the oldest (`Asc`) or newest (`Desc`) `limit` rows.
    pub order: RecordOrder,
}

/// Format a timestamp the way `created_at` is stored, so string comparison
/// in SQL matches chronological order.
fn format_ts(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn db_err(e: impl std::fmt::Display) -> OpenFangError {
    OpenFangError::Memory(e.to_string())
}

/// SQLite-backed store for agent records, sharing the substrate's connection.
#[derive(Clone)]
pub struct RecordStore {
    conn: Arc<Mutex<Connection>>,
}

impl RecordStore {
    /// Create a record store over a shared connection.
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self { conn }
    }

    /// Append a record for `agent_id` and return its id.
    pub fn append(
        &self,
        agent_id: AgentId,
        stream: &str,
        subject: &str,
        kind: &str,
        data: &serde_json::Value,
    ) -> OpenFangResult<i64> {
        self.append_at(agent_id, stream, subject, kind, data, Utc::now())
    }

    fn append_at(
        &self,
        agent_id: AgentId,
        stream: &str,
        subject: &str,
        kind: &str,
        data: &serde_json::Value,
        created_at: DateTime<Utc>,
    ) -> OpenFangResult<i64> {
        let conn = self.conn.lock().map_err(db_err)?;
        conn.execute(
            "INSERT INTO agent_records (agent_id, stream, subject, kind, data, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                agent_id.to_string(),
                stream,
                subject,
                kind,
                data.to_string(),
                format_ts(created_at)
            ],
        )
        .map_err(db_err)?;
        Ok(conn.last_insert_rowid())
    }

    /// Query `agent_id`'s records.
    ///
    /// `order` decides which `limit` rows are selected (oldest or newest), but
    /// the result is always in chronological order (ascending id).
    pub fn query(&self, agent_id: AgentId, q: &RecordQuery) -> OpenFangResult<Vec<Record>> {
        let mut sql = String::from(
            "SELECT id, stream, subject, kind, data, created_at FROM agent_records \
             WHERE agent_id = ? AND stream = ?",
        );
        let mut args: Vec<Value> = vec![
            Value::Text(agent_id.to_string()),
            Value::Text(q.stream.clone()),
        ];
        if let Some(subject) = &q.subject {
            sql.push_str(" AND subject = ?");
            args.push(Value::Text(subject.clone()));
        }
        if let Some(kind) = &q.kind {
            sql.push_str(" AND kind = ?");
            args.push(Value::Text(kind.clone()));
        }
        if let Some(since) = q.since {
            sql.push_str(" AND created_at >= ?");
            args.push(Value::Text(format_ts(since)));
        }
        sql.push_str(match q.order {
            RecordOrder::Asc => " ORDER BY id ASC LIMIT ?",
            RecordOrder::Desc => " ORDER BY id DESC LIMIT ?",
        });
        args.push(Value::Integer(i64::try_from(q.limit).unwrap_or(i64::MAX)));

        let conn = self.conn.lock().map_err(db_err)?;
        let mut stmt = conn.prepare(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(params_from_iter(args), |row| {
                let data: String = row.get(4)?;
                Ok(Record {
                    id: row.get(0)?,
                    stream: row.get(1)?,
                    subject: row.get(2)?,
                    kind: row.get(3)?,
                    data: serde_json::from_str(&data).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            4,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                    created_at: row.get(5)?,
                })
            })
            .map_err(db_err)?;
        let mut records = rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?;
        if q.order == RecordOrder::Desc {
            records.reverse();
        }
        Ok(records)
    }

    /// Delete all records (of every agent) created before `older_than`.
    /// Returns the number of rows deleted.
    pub fn prune(&self, older_than: DateTime<Utc>) -> OpenFangResult<usize> {
        let conn = self.conn.lock().map_err(db_err)?;
        conn.execute(
            "DELETE FROM agent_records WHERE created_at < ?1",
            params![format_ts(older_than)],
        )
        .map_err(db_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::run_migrations;
    use chrono::Duration;
    use serde_json::json;

    fn store() -> RecordStore {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        RecordStore::new(Arc::new(Mutex::new(conn)))
    }

    fn query(stream: &str) -> RecordQuery {
        RecordQuery {
            stream: stream.to_string(),
            subject: None,
            kind: None,
            since: None,
            limit: 50,
            order: RecordOrder::Asc,
        }
    }

    fn ids(records: &[Record]) -> Vec<i64> {
        records.iter().map(|r| r.id).collect()
    }

    #[test]
    fn records_query_by_subject_in_id_order() {
        let s = store();
        let a = AgentId::new();
        let r1 = s
            .append(a, "pr", "o/r#1", "seen", &json!({"n": 1}))
            .unwrap();
        let _other = s
            .append(a, "pr", "o/r#2", "seen", &json!({"n": 2}))
            .unwrap();
        let r3 = s
            .append(a, "pr", "o/r#1", "posted", &json!({"n": 3}))
            .unwrap();
        let _other_stream = s.append(a, "x", "o/r#1", "seen", &json!({})).unwrap();

        let mut q = query("pr");
        q.subject = Some("o/r#1".into());
        let got = s.query(a, &q).unwrap();
        assert_eq!(ids(&got), vec![r1, r3]);
        assert_eq!(got[0].kind, "seen");
        assert_eq!(got[0].data, json!({"n": 1}));
        assert_eq!(got[1].stream, "pr");
        assert!(got[1].created_at.ends_with('Z'));
    }

    #[test]
    fn records_kind_and_since_filters() {
        let s = store();
        let a = AgentId::new();
        let now = Utc::now();
        let old = s
            .append_at(
                a,
                "pr",
                "o/r#1",
                "seen",
                &json!({}),
                now - Duration::hours(30),
            )
            .unwrap();
        let _posted = s
            .append_at(
                a,
                "pr",
                "o/r#1",
                "posted",
                &json!({}),
                now - Duration::hours(1),
            )
            .unwrap();
        let recent = s
            .append_at(
                a,
                "pr",
                "o/r#2",
                "seen",
                &json!({}),
                now - Duration::minutes(5),
            )
            .unwrap();

        let mut q = query("pr");
        q.kind = Some("seen".into());
        assert_eq!(ids(&s.query(a, &q).unwrap()), vec![old, recent]);

        q.since = Some(now - Duration::hours(24));
        assert_eq!(ids(&s.query(a, &q).unwrap()), vec![recent]);
    }

    #[test]
    fn records_desc_limit_returns_newest_oldest_first() {
        let s = store();
        let a = AgentId::new();
        let all: Vec<i64> = (0..5)
            .map(|i| s.append(a, "pr", "o/r#1", "e", &json!({"i": i})).unwrap())
            .collect();

        let mut q = query("pr");
        q.limit = 2;
        q.order = RecordOrder::Desc;
        assert_eq!(ids(&s.query(a, &q).unwrap()), vec![all[3], all[4]]);

        q.order = RecordOrder::Asc;
        assert_eq!(ids(&s.query(a, &q).unwrap()), vec![all[0], all[1]]);
    }

    #[test]
    fn records_other_agents_rows_not_returned() {
        let s = store();
        let a = AgentId::new();
        let b = AgentId::new();
        let mine = s.append(a, "pr", "o/r#1", "e", &json!({})).unwrap();
        s.append(b, "pr", "o/r#1", "e", &json!({})).unwrap();

        assert_eq!(ids(&s.query(a, &query("pr")).unwrap()), vec![mine]);
        assert_eq!(s.query(b, &query("pr")).unwrap().len(), 1);
        assert!(s.query(AgentId::new(), &query("pr")).unwrap().is_empty());
    }

    #[test]
    fn records_prune_deletes_only_old_rows() {
        let s = store();
        let a = AgentId::new();
        let b = AgentId::new();
        let now = Utc::now();
        s.append_at(a, "pr", "s", "e", &json!({}), now - Duration::days(31))
            .unwrap();
        s.append_at(b, "pr", "s", "e", &json!({}), now - Duration::days(40))
            .unwrap();
        let keep = s
            .append_at(a, "pr", "s", "e", &json!({}), now - Duration::days(29))
            .unwrap();

        let deleted = s.prune(now - Duration::days(30)).unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(ids(&s.query(a, &query("pr")).unwrap()), vec![keep]);
        assert!(s.query(b, &query("pr")).unwrap().is_empty());
    }
}
