//! Cron/scheduled job types for the OpenFang scheduler.
//!
//! Defines the core types for recurring and one-shot scheduled jobs that can
//! trigger agent turns, system events, or webhook deliveries.

use crate::agent::AgentId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Maximum number of scheduled jobs per agent.
pub const MAX_JOBS_PER_AGENT: usize = 50;

/// Maximum name length in characters.
const MAX_NAME_LEN: usize = 128;

/// Minimum interval for recurring jobs (seconds).
const MIN_EVERY_SECS: u64 = 60;

/// Maximum interval for recurring jobs (seconds) = 24 hours.
const MAX_EVERY_SECS: u64 = 86_400;

/// Maximum future horizon for one-shot `At` jobs (seconds) = 1 year.
const MAX_AT_HORIZON_SECS: i64 = 365 * 24 * 3600;

/// Maximum length of SystemEvent text.
const MAX_EVENT_TEXT_LEN: usize = 4096;

/// Maximum length of AgentTurn message.
const MAX_TURN_MESSAGE_LEN: usize = 16_384;

/// Minimum timeout for AgentTurn (seconds).
const MIN_TIMEOUT_SECS: u64 = 10;

/// Maximum timeout for AgentTurn (seconds).
const MAX_TIMEOUT_SECS: u64 = 600;

/// Maximum webhook URL length.
const MAX_WEBHOOK_URL_LEN: usize = 2048;

/// Maximum number of probe argv items.
const MAX_PROBE_ARGV_ITEMS: usize = 64;

/// Maximum length of a single probe argv item (chars).
const MAX_PROBE_ARG_LEN: usize = 4096;

/// Maximum number of probe env entries.
const MAX_PROBE_ENV_ENTRIES: usize = 16;

/// Maximum length of a probe env var name.
const MAX_PROBE_ENV_NAME_LEN: usize = 64;

// ---------------------------------------------------------------------------
// CronJobId
// ---------------------------------------------------------------------------

/// Unique identifier for a scheduled job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CronJobId(pub Uuid);

impl CronJobId {
    /// Generate a new random CronJobId.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for CronJobId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for CronJobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::str::FromStr for CronJobId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

// ---------------------------------------------------------------------------
// CronSchedule
// ---------------------------------------------------------------------------

/// When a scheduled job fires.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CronSchedule {
    /// Fire once at a specific time.
    At {
        /// The exact UTC time to fire.
        at: DateTime<Utc>,
    },
    /// Fire on a fixed interval.
    Every {
        /// Interval in seconds (60..=86400).
        every_secs: u64,
    },
    /// Fire on a cron expression (5-field standard cron).
    Cron {
        /// Cron expression, e.g. `"0 9 * * 1-5"`.
        expr: String,
        /// Optional IANA timezone (e.g. `"America/New_York"`). Defaults to UTC.
        tz: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// CronAction
// ---------------------------------------------------------------------------

/// What a scheduled job does when it fires.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CronAction {
    /// Publish a system event.
    SystemEvent {
        /// Event text/payload (max 4096 chars).
        text: String,
    },
    /// Trigger an agent conversation turn.
    AgentTurn {
        /// Message to send to the agent.
        message: String,
        /// Optional model override for this turn.
        model_override: Option<String>,
        /// Timeout in seconds (10..=600).
        timeout_secs: Option<u64>,
        /// Run each turn in a dedicated per-job session (label `cron:<job_id>`)
        /// whose messages are cleared before every run, instead of the agent's
        /// main session. The main and canonical sessions are left untouched.
        #[serde(default)]
        fresh_session: bool,
    },
    /// Run a workflow by ID or name.
    WorkflowRun {
        /// Workflow UUID or name (resolved by name if not a valid UUID).
        workflow_id: String,
        /// Initial input to the workflow (default: empty).
        input: Option<String>,
        /// Timeout in seconds (10..=3600, default: 120).
        timeout_secs: Option<u64>,
    },
    /// Run an LLM-free probe (command or HTTP GET). When its JSON output
    /// contains items with unseen ids, wake the owning agent with an agent
    /// turn built from `message`.
    Probe {
        /// What to run.
        source: ProbeSource,
        /// Agent-turn message template. `{{items}}` is replaced by the JSON
        /// array of new items, `{{count}}` by their number.
        message: String,
        /// Extra env var entries the probe may read: `NAME` or
        /// `TARGET=SOURCE` (see [`parse_probe_env_entry`]).
        #[serde(default)]
        env: Vec<String>,
        /// Run the wake turn in a dedicated per-job session (default: true).
        #[serde(default = "default_true")]
        fresh_session: bool,
        /// Agent-turn timeout in seconds (10..=600).
        #[serde(default)]
        timeout_secs: Option<u64>,
        /// When false, the first successful run only records ids (seeds)
        /// and does not wake the agent.
        #[serde(default)]
        wake_on_first: bool,
    },
}

fn default_true() -> bool {
    true
}

/// Where a probe gets its items from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProbeSource {
    /// Run a program directly (no shell); `argv[0]` is the program.
    Command {
        /// Program and arguments.
        argv: Vec<String>,
    },
    /// HTTP GET a URL.
    Http {
        /// `http://` or `https://` URL.
        url: String,
        /// Request headers. Values may contain `${ENV_NAME}`, expanded only
        /// for names listed in the probe's `env`.
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl ProbeSource {
    /// Short human-readable description: `command:<argv[0]>` or `http:<host>`.
    pub fn describe(&self) -> String {
        match self {
            ProbeSource::Command { argv } => {
                format!("command:{}", argv.first().map(String::as_str).unwrap_or(""))
            }
            ProbeSource::Http { url, .. } => {
                let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
                let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
                let host = authority.rsplit('@').next().unwrap_or(authority);
                format!("http:{host}")
            }
        }
    }
}

/// Parse a probe `env` entry into `(target, source)`.
///
/// `NAME` yields `(NAME, NAME)`; `TARGET=SOURCE` yields `(TARGET, SOURCE)`:
/// the probe sees `TARGET` set to the daemon's value of `SOURCE`. Both names
/// must match `^[A-Z][A-Z0-9_]{0,63}$`.
pub fn parse_probe_env_entry(entry: &str) -> Result<(&str, &str), String> {
    let (target, source) = entry.split_once('=').unwrap_or((entry, entry));
    for name in [target, source] {
        if !is_valid_env_name(name) {
            return Err(format!(
                "invalid probe env entry \"{entry}\": names must match ^[A-Z][A-Z0-9_]{{0,63}}$"
            ));
        }
    }
    Ok((target, source))
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_uppercase())
        && name.len() <= MAX_PROBE_ENV_NAME_LEN
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

// ---------------------------------------------------------------------------
// CronDelivery
// ---------------------------------------------------------------------------

/// Where the job's output is delivered.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CronDelivery {
    /// No delivery — fire and forget.
    None,
    /// Deliver to a specific channel and recipient.
    Channel {
        /// Channel identifier (e.g. `"telegram"`, `"slack"`).
        channel: String,
        /// Recipient in the channel.
        to: String,
    },
    /// Deliver to the last channel the agent interacted on.
    LastChannel,
    /// Deliver via HTTP webhook.
    Webhook {
        /// Webhook URL (must start with `http://` or `https://`).
        url: String,
    },
}

// ---------------------------------------------------------------------------
// CronDeliveryTarget (multi-destination fan-out)
// ---------------------------------------------------------------------------

/// A single destination for multi-destination cron output fan-out.
///
/// A cron job may declare zero or more `CronDeliveryTarget`s on its
/// `delivery_targets` field. When the job fires and produces output, the
/// delivery engine sends the same output to every target concurrently.
/// Failures in one target do not abort delivery to the others.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CronDeliveryTarget {
    /// Deliver via an existing channel adapter (Telegram/Slack/Discord/etc.).
    Channel {
        /// Which adapter to use (e.g. `"telegram"`, `"slack"`).
        channel_type: String,
        /// Platform-specific recipient (chat ID, user ID, etc.).
        recipient: String,
    },
    /// Deliver via HTTP POST to a webhook URL with a JSON payload.
    Webhook {
        /// Destination URL (`http://` or `https://`).
        url: String,
        /// Optional `Authorization` header value sent verbatim.
        #[serde(default)]
        auth_header: Option<String>,
    },
    /// Append or overwrite a local file on disk.
    LocalFile {
        /// Absolute or relative path to the output file.
        path: String,
        /// If `true`, append to the file; if `false`, overwrite.
        #[serde(default)]
        append: bool,
    },
    /// Deliver via the existing email channel adapter.
    Email {
        /// Recipient email address.
        to: String,
        /// Optional subject template (e.g. `"Cron: {job}"`). Literal `{job}`
        /// placeholders are replaced with the job name at send time.
        #[serde(default)]
        subject_template: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// CronJob
// ---------------------------------------------------------------------------

/// A scheduled job belonging to a specific agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJob {
    /// Unique job identifier.
    pub id: CronJobId,
    /// Owning agent.
    pub agent_id: AgentId,
    /// Human-readable name (max 128 chars, alphanumeric + spaces/hyphens/underscores).
    pub name: String,
    /// Whether the job is active.
    pub enabled: bool,
    /// When to fire.
    pub schedule: CronSchedule,
    /// What to do when fired.
    pub action: CronAction,
    /// Where to deliver the result (single legacy destination).
    pub delivery: CronDelivery,
    /// Additional fan-out destinations. May be empty; each target is
    /// delivered concurrently after the job produces its output.
    #[serde(default)]
    pub delivery_targets: Vec<CronDeliveryTarget>,
    /// When the job was created.
    pub created_at: DateTime<Utc>,
    /// When the job last fired (if ever).
    pub last_run: Option<DateTime<Utc>>,
    /// When the job is next expected to fire.
    pub next_run: Option<DateTime<Utc>>,
}

impl CronJob {
    /// Validate this job's fields.
    ///
    /// `existing_count` is the number of jobs the owning agent already has
    /// (excluding this job if it already exists). Returns `Ok(())` or an
    /// error message describing the first validation failure.
    pub fn validate(&self, existing_count: usize) -> Result<(), String> {
        // -- job count cap --
        if existing_count >= MAX_JOBS_PER_AGENT {
            return Err(format!(
                "agent already has {existing_count} jobs (max {MAX_JOBS_PER_AGENT})"
            ));
        }

        // -- name --
        if self.name.is_empty() {
            return Err("name must not be empty".into());
        }
        if self.name.len() > MAX_NAME_LEN {
            return Err(format!(
                "name too long ({} chars, max {MAX_NAME_LEN})",
                self.name.len()
            ));
        }
        if !self
            .name
            .chars()
            .all(|c| c.is_alphanumeric() || c == ' ' || c == '-' || c == '_')
        {
            return Err(
                "name may only contain alphanumeric characters, spaces, hyphens, and underscores"
                    .into(),
            );
        }

        // -- schedule --
        self.validate_schedule()?;

        // -- action --
        self.validate_action()?;

        // -- delivery --
        self.validate_delivery()?;

        Ok(())
    }

    fn validate_schedule(&self) -> Result<(), String> {
        match &self.schedule {
            CronSchedule::Every { every_secs } => {
                if *every_secs < MIN_EVERY_SECS {
                    return Err(format!(
                        "every_secs too small ({every_secs}, min {MIN_EVERY_SECS})"
                    ));
                }
                if *every_secs > MAX_EVERY_SECS {
                    return Err(format!(
                        "every_secs too large ({every_secs}, max {MAX_EVERY_SECS})"
                    ));
                }
            }
            CronSchedule::At { at } => {
                let now = Utc::now();
                if *at <= now {
                    return Err("scheduled time must be in the future".into());
                }
                let delta = (*at - now).num_seconds();
                if delta > MAX_AT_HORIZON_SECS {
                    return Err(format!(
                        "scheduled time too far in the future (max {MAX_AT_HORIZON_SECS}s / ~1 year)"
                    ));
                }
            }
            CronSchedule::Cron { expr, .. } => {
                validate_cron_expr(expr)?;
            }
        }
        Ok(())
    }

    fn validate_action(&self) -> Result<(), String> {
        match &self.action {
            CronAction::SystemEvent { text } => {
                if text.is_empty() {
                    return Err("system event text must not be empty".into());
                }
                if text.len() > MAX_EVENT_TEXT_LEN {
                    return Err(format!(
                        "system event text too long ({} chars, max {MAX_EVENT_TEXT_LEN})",
                        text.len()
                    ));
                }
            }
            CronAction::AgentTurn {
                message,
                timeout_secs,
                ..
            } => {
                if message.is_empty() {
                    return Err("agent turn message must not be empty".into());
                }
                if message.len() > MAX_TURN_MESSAGE_LEN {
                    return Err(format!(
                        "agent turn message too long ({} chars, max {MAX_TURN_MESSAGE_LEN})",
                        message.len()
                    ));
                }
                validate_turn_timeout(*timeout_secs)?;
            }
            CronAction::Probe {
                source,
                message,
                env,
                timeout_secs,
                ..
            } => {
                match source {
                    ProbeSource::Command { argv } => {
                        if argv.is_empty() {
                            return Err("probe argv must not be empty".into());
                        }
                        if argv.len() > MAX_PROBE_ARGV_ITEMS {
                            return Err(format!(
                                "probe argv has too many items ({}, max {MAX_PROBE_ARGV_ITEMS})",
                                argv.len()
                            ));
                        }
                        if let Some(arg) =
                            argv.iter().find(|a| a.chars().count() > MAX_PROBE_ARG_LEN)
                        {
                            return Err(format!(
                                "probe argv item too long ({} chars, max {MAX_PROBE_ARG_LEN})",
                                arg.chars().count()
                            ));
                        }
                    }
                    ProbeSource::Http { url, .. } => {
                        if !url.starts_with("http://") && !url.starts_with("https://") {
                            return Err("probe URL must start with http:// or https://".into());
                        }
                    }
                }
                if message.is_empty() {
                    return Err("probe message must not be empty".into());
                }
                if message.len() > MAX_TURN_MESSAGE_LEN {
                    return Err(format!(
                        "probe message too long ({} chars, max {MAX_TURN_MESSAGE_LEN})",
                        message.len()
                    ));
                }
                if env.len() > MAX_PROBE_ENV_ENTRIES {
                    return Err(format!(
                        "probe env has too many entries ({}, max {MAX_PROBE_ENV_ENTRIES})",
                        env.len()
                    ));
                }
                for entry in env {
                    parse_probe_env_entry(entry)?;
                }
                validate_turn_timeout(*timeout_secs)?;
            }
            CronAction::WorkflowRun {
                workflow_id,
                input,
                timeout_secs,
            } => {
                if workflow_id.is_empty() {
                    return Err("workflow_id must not be empty".into());
                }
                if let Some(i) = input {
                    if i.len() > MAX_TURN_MESSAGE_LEN {
                        return Err(format!(
                            "workflow input too long ({} chars, max {MAX_TURN_MESSAGE_LEN})",
                            i.len()
                        ));
                    }
                }
                if let Some(t) = timeout_secs {
                    if *t < MIN_TIMEOUT_SECS {
                        return Err(format!(
                            "timeout_secs too small ({t}, min {MIN_TIMEOUT_SECS})"
                        ));
                    }
                    // Workflows can run longer than agent turns (max 3600s = 1h)
                    if *t > 3600 {
                        return Err(format!("timeout_secs too large ({t}, max 3600)"));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_delivery(&self) -> Result<(), String> {
        match &self.delivery {
            CronDelivery::Channel { channel, to } => {
                if channel.is_empty() {
                    return Err("delivery channel must not be empty".into());
                }
                if to.is_empty() {
                    return Err("delivery recipient must not be empty".into());
                }
            }
            CronDelivery::Webhook { url } => {
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err("webhook URL must start with http:// or https://".into());
                }
                if url.len() > MAX_WEBHOOK_URL_LEN {
                    return Err(format!(
                        "webhook URL too long ({} chars, max {MAX_WEBHOOK_URL_LEN})",
                        url.len()
                    ));
                }
            }
            CronDelivery::None | CronDelivery::LastChannel => {}
        }
        Ok(())
    }
}

/// Check an agent-turn timeout (shared by `AgentTurn` and `Probe`).
fn validate_turn_timeout(timeout_secs: Option<u64>) -> Result<(), String> {
    if let Some(t) = timeout_secs {
        if t < MIN_TIMEOUT_SECS {
            return Err(format!(
                "timeout_secs too small ({t}, min {MIN_TIMEOUT_SECS})"
            ));
        }
        if t > MAX_TIMEOUT_SECS {
            return Err(format!(
                "timeout_secs too large ({t}, max {MAX_TIMEOUT_SECS})"
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Cron expression basic format validation
// ---------------------------------------------------------------------------

/// Basic cron expression format validation: must have exactly 5 whitespace-separated fields.
/// Actual parsing and scheduling is done in the kernel crate.
fn validate_cron_expr(expr: &str) -> Result<(), String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("cron expression must not be empty".into());
    }
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "cron expression must have exactly 5 fields (got {}): \"{}\"",
            fields.len(),
            trimmed
        ));
    }
    // Basic character validation per field — allow digits, *, /, -, and ,.
    for (i, field) in fields.iter().enumerate() {
        if field.is_empty() {
            return Err(format!("cron field {i} is empty"));
        }
        if !field
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '*' | '/' | '-' | ',' | '?'))
        {
            return Err(format!(
                "cron field {i} contains invalid characters: \"{field}\""
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    /// Helper: build a minimal valid CronJob.
    fn valid_job() -> CronJob {
        CronJob {
            id: CronJobId::new(),
            agent_id: AgentId::new(),
            name: "daily-report".into(),
            enabled: true,
            schedule: CronSchedule::Every { every_secs: 3600 },
            action: CronAction::SystemEvent {
                text: "ping".into(),
            },
            delivery: CronDelivery::None,
            delivery_targets: Vec::new(),
            created_at: Utc::now(),
            last_run: None,
            next_run: None,
        }
    }

    // -- CronJobId --

    #[test]
    fn cron_job_id_display_roundtrip() {
        let id = CronJobId::new();
        let s = id.to_string();
        let parsed: CronJobId = s.parse().unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn cron_job_id_default() {
        let a = CronJobId::default();
        let b = CronJobId::default();
        assert_ne!(a, b);
    }

    // -- Valid job --

    #[test]
    fn valid_job_passes() {
        assert!(valid_job().validate(0).is_ok());
    }

    // -- Name validation --

    #[test]
    fn empty_name_rejected() {
        let mut job = valid_job();
        job.name = String::new();
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("empty"), "{err}");
    }

    #[test]
    fn long_name_rejected() {
        let mut job = valid_job();
        job.name = "a".repeat(129);
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn name_128_chars_ok() {
        let mut job = valid_job();
        job.name = "a".repeat(128);
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn name_special_chars_rejected() {
        let mut job = valid_job();
        job.name = "my job!".into();
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("alphanumeric"), "{err}");
    }

    #[test]
    fn name_with_spaces_hyphens_underscores_ok() {
        let mut job = valid_job();
        job.name = "My Daily-Report_v2".into();
        assert!(job.validate(0).is_ok());
    }

    // -- Job count cap --

    #[test]
    fn max_jobs_rejected() {
        let job = valid_job();
        let err = job.validate(50).unwrap_err();
        assert!(err.contains("50"), "{err}");
    }

    #[test]
    fn under_max_jobs_ok() {
        let job = valid_job();
        assert!(job.validate(49).is_ok());
    }

    // -- Schedule: Every --

    #[test]
    fn every_too_small() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Every { every_secs: 59 };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too small"), "{err}");
    }

    #[test]
    fn every_too_large() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Every { every_secs: 86_401 };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn every_min_boundary_ok() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Every { every_secs: 60 };
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn every_max_boundary_ok() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Every { every_secs: 86_400 };
        assert!(job.validate(0).is_ok());
    }

    // -- Schedule: At --

    #[test]
    fn at_in_past_rejected() {
        let mut job = valid_job();
        job.schedule = CronSchedule::At {
            at: Utc::now() - Duration::seconds(10),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("future"), "{err}");
    }

    #[test]
    fn at_too_far_future_rejected() {
        let mut job = valid_job();
        job.schedule = CronSchedule::At {
            at: Utc::now() + Duration::days(366),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too far"), "{err}");
    }

    #[test]
    fn at_near_future_ok() {
        let mut job = valid_job();
        job.schedule = CronSchedule::At {
            at: Utc::now() + Duration::hours(1),
        };
        assert!(job.validate(0).is_ok());
    }

    // -- Schedule: Cron --

    #[test]
    fn cron_valid_expr() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Cron {
            expr: "0 9 * * 1-5".into(),
            tz: Some("America/New_York".into()),
        };
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn cron_empty_expr() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Cron {
            expr: String::new(),
            tz: None,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("empty"), "{err}");
    }

    #[test]
    fn cron_wrong_field_count() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Cron {
            expr: "0 9 * *".into(),
            tz: None,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("5 fields"), "{err}");
    }

    #[test]
    fn cron_invalid_chars() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Cron {
            expr: "0 9 * * MON".into(),
            tz: None,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("invalid characters"), "{err}");
    }

    // -- Action: SystemEvent --

    #[test]
    fn system_event_empty_text() {
        let mut job = valid_job();
        job.action = CronAction::SystemEvent {
            text: String::new(),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("empty"), "{err}");
    }

    #[test]
    fn system_event_text_too_long() {
        let mut job = valid_job();
        job.action = CronAction::SystemEvent {
            text: "x".repeat(4097),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn system_event_max_text_ok() {
        let mut job = valid_job();
        job.action = CronAction::SystemEvent {
            text: "x".repeat(4096),
        };
        assert!(job.validate(0).is_ok());
    }

    // -- Action: AgentTurn --

    #[test]
    fn agent_turn_empty_message() {
        let mut job = valid_job();
        job.action = CronAction::AgentTurn {
            message: String::new(),
            model_override: None,
            timeout_secs: None,
            fresh_session: false,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("empty"), "{err}");
    }

    #[test]
    fn agent_turn_message_too_long() {
        let mut job = valid_job();
        job.action = CronAction::AgentTurn {
            message: "x".repeat(16_385),
            model_override: None,
            timeout_secs: None,
            fresh_session: false,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn agent_turn_timeout_too_small() {
        let mut job = valid_job();
        job.action = CronAction::AgentTurn {
            message: "hello".into(),
            model_override: None,
            timeout_secs: Some(9),
            fresh_session: false,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too small"), "{err}");
    }

    #[test]
    fn agent_turn_timeout_too_large() {
        let mut job = valid_job();
        job.action = CronAction::AgentTurn {
            message: "hello".into(),
            model_override: None,
            timeout_secs: Some(601),
            fresh_session: false,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn agent_turn_timeout_boundaries_ok() {
        let mut job = valid_job();
        job.action = CronAction::AgentTurn {
            message: "hello".into(),
            model_override: Some("claude-haiku-4-5-20251001".into()),
            timeout_secs: Some(10),
            fresh_session: false,
        };
        assert!(job.validate(0).is_ok());

        job.action = CronAction::AgentTurn {
            message: "hello".into(),
            model_override: None,
            timeout_secs: Some(600),
            fresh_session: false,
        };
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn agent_turn_no_timeout_ok() {
        let mut job = valid_job();
        job.action = CronAction::AgentTurn {
            message: "hello".into(),
            model_override: None,
            timeout_secs: None,
            fresh_session: false,
        };
        assert!(job.validate(0).is_ok());
    }

    // -- Delivery: Channel --

    #[test]
    fn delivery_channel_empty_channel() {
        let mut job = valid_job();
        job.delivery = CronDelivery::Channel {
            channel: String::new(),
            to: "user123".into(),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("channel must not be empty"), "{err}");
    }

    #[test]
    fn delivery_channel_empty_to() {
        let mut job = valid_job();
        job.delivery = CronDelivery::Channel {
            channel: "slack".into(),
            to: String::new(),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("recipient must not be empty"), "{err}");
    }

    #[test]
    fn delivery_channel_ok() {
        let mut job = valid_job();
        job.delivery = CronDelivery::Channel {
            channel: "telegram".into(),
            to: "chat_12345".into(),
        };
        assert!(job.validate(0).is_ok());
    }

    // -- Delivery: Webhook --

    #[test]
    fn webhook_bad_scheme() {
        let mut job = valid_job();
        job.delivery = CronDelivery::Webhook {
            url: "ftp://example.com/hook".into(),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("http://"), "{err}");
    }

    #[test]
    fn webhook_too_long() {
        let mut job = valid_job();
        job.delivery = CronDelivery::Webhook {
            url: format!("https://example.com/{}", "a".repeat(2048)),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn webhook_http_ok() {
        let mut job = valid_job();
        job.delivery = CronDelivery::Webhook {
            url: "http://localhost:8080/hook".into(),
        };
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn webhook_https_ok() {
        let mut job = valid_job();
        job.delivery = CronDelivery::Webhook {
            url: "https://example.com/hook".into(),
        };
        assert!(job.validate(0).is_ok());
    }

    // -- Delivery: None / LastChannel --

    #[test]
    fn delivery_none_ok() {
        let mut job = valid_job();
        job.delivery = CronDelivery::None;
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn delivery_last_channel_ok() {
        let mut job = valid_job();
        job.delivery = CronDelivery::LastChannel;
        assert!(job.validate(0).is_ok());
    }

    // -- Serde roundtrip --

    #[test]
    fn serde_roundtrip_every() {
        let job = valid_job();
        let json = serde_json::to_string(&job).unwrap();
        let back: CronJob = serde_json::from_str(&json).unwrap();
        assert_eq!(back.name, job.name);
        assert_eq!(back.id, job.id);
    }

    #[test]
    fn serde_roundtrip_cron_schedule() {
        let schedule = CronSchedule::Cron {
            expr: "*/5 * * * *".into(),
            tz: Some("UTC".into()),
        };
        let json = serde_json::to_string(&schedule).unwrap();
        assert!(json.contains("\"kind\":\"cron\""));
        let back: CronSchedule = serde_json::from_str(&json).unwrap();
        if let CronSchedule::Cron { expr, tz } = back {
            assert_eq!(expr, "*/5 * * * *");
            assert_eq!(tz, Some("UTC".into()));
        } else {
            panic!("expected Cron variant");
        }
    }

    #[test]
    fn serde_action_tags() {
        let action = CronAction::AgentTurn {
            message: "hi".into(),
            model_override: None,
            timeout_secs: Some(30),
            fresh_session: false,
        };
        let json = serde_json::to_string(&action).unwrap();
        assert!(json.contains("\"kind\":\"agent_turn\""));
    }

    #[test]
    fn serde_agent_turn_fresh_session_defaults_false() {
        // Jobs persisted before `fresh_session` existed must still load.
        let old = r#"{"kind":"agent_turn","message":"hi","model_override":null,"timeout_secs":30}"#;
        match serde_json::from_str::<CronAction>(old).unwrap() {
            CronAction::AgentTurn { fresh_session, .. } => assert!(!fresh_session),
            other => panic!("expected AgentTurn, got {other:?}"),
        }
    }

    #[test]
    fn serde_agent_turn_fresh_session_round_trips() {
        let action = CronAction::AgentTurn {
            message: "hi".into(),
            model_override: None,
            timeout_secs: None,
            fresh_session: true,
        };
        let json = serde_json::to_string(&action).unwrap();
        assert!(json.contains("\"fresh_session\":true"), "{json}");
        match serde_json::from_str::<CronAction>(&json).unwrap() {
            CronAction::AgentTurn { fresh_session, .. } => assert!(fresh_session),
            other => panic!("expected AgentTurn, got {other:?}"),
        }
    }

    #[test]
    fn serde_delivery_tags() {
        let d = CronDelivery::LastChannel;
        let json = serde_json::to_string(&d).unwrap();
        assert!(json.contains("\"kind\":\"last_channel\""));

        let d2 = CronDelivery::Webhook {
            url: "https://x.com".into(),
        };
        let json2 = serde_json::to_string(&d2).unwrap();
        assert!(json2.contains("\"kind\":\"webhook\""));
    }

    // -- Cron expression edge cases --

    #[test]
    fn cron_extra_whitespace_ok() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Cron {
            expr: "  0  9  *  *  *  ".into(),
            tz: None,
        };
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn cron_six_fields_rejected() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Cron {
            expr: "0 0 9 * * 1".into(),
            tz: None,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("5 fields"), "{err}");
    }

    #[test]
    fn cron_slash_and_comma_ok() {
        let mut job = valid_job();
        job.schedule = CronSchedule::Cron {
            expr: "*/15 0,12 1-15 * 1,3,5".into(),
            tz: None,
        };
        assert!(job.validate(0).is_ok());
    }

    // -- Action: WorkflowRun --

    #[test]
    fn workflow_run_valid() {
        let mut job = valid_job();
        job.action = CronAction::WorkflowRun {
            workflow_id: "my-report-pipeline".into(),
            input: Some("generate daily metrics".into()),
            timeout_secs: Some(300),
        };
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn workflow_run_empty_id() {
        let mut job = valid_job();
        job.action = CronAction::WorkflowRun {
            workflow_id: String::new(),
            input: None,
            timeout_secs: None,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("workflow_id"), "{err}");
    }

    #[test]
    fn workflow_run_input_too_long() {
        let mut job = valid_job();
        job.action = CronAction::WorkflowRun {
            workflow_id: "test".into(),
            input: Some("x".repeat(16_385)),
            timeout_secs: None,
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn workflow_run_timeout_too_small() {
        let mut job = valid_job();
        job.action = CronAction::WorkflowRun {
            workflow_id: "test".into(),
            input: None,
            timeout_secs: Some(9),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too small"), "{err}");
    }

    #[test]
    fn workflow_run_timeout_too_large() {
        let mut job = valid_job();
        job.action = CronAction::WorkflowRun {
            workflow_id: "test".into(),
            input: None,
            timeout_secs: Some(3601),
        };
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn workflow_run_max_timeout_ok() {
        let mut job = valid_job();
        job.action = CronAction::WorkflowRun {
            workflow_id: "test".into(),
            input: None,
            timeout_secs: Some(3600),
        };
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn workflow_run_no_input_ok() {
        let mut job = valid_job();
        job.action = CronAction::WorkflowRun {
            workflow_id: "550e8400-e29b-41d4-a716-446655440000".into(),
            input: None,
            timeout_secs: None,
        };
        assert!(job.validate(0).is_ok());
    }

    // -- Action: Probe --

    fn probe_action(source: ProbeSource) -> CronAction {
        CronAction::Probe {
            source,
            message: "New: {{count}} {{items}}".into(),
            env: vec!["GH_TOKEN=GH_NOTIFY_TOKEN".into()],
            fresh_session: true,
            timeout_secs: Some(300),
            wake_on_first: false,
        }
    }

    fn command_source() -> ProbeSource {
        ProbeSource::Command {
            argv: vec!["gh".into(), "api".into(), "notifications".into()],
        }
    }

    #[test]
    fn serde_probe_command_round_trip() {
        let mut job = valid_job();
        job.action = probe_action(command_source());
        let json = serde_json::to_string(&job).unwrap();
        assert!(json.contains("\"kind\":\"probe\""), "{json}");
        assert!(json.contains("\"type\":\"command\""), "{json}");
        let back: CronJob = serde_json::from_str(&json).unwrap();
        match back.action {
            CronAction::Probe {
                source,
                message,
                env,
                fresh_session,
                timeout_secs,
                wake_on_first,
            } => {
                assert_eq!(source, command_source());
                assert_eq!(message, "New: {{count}} {{items}}");
                assert_eq!(env, vec!["GH_TOKEN=GH_NOTIFY_TOKEN".to_string()]);
                assert!(fresh_session);
                assert_eq!(timeout_secs, Some(300));
                assert!(!wake_on_first);
            }
            other => panic!("expected Probe, got {other:?}"),
        }
    }

    #[test]
    fn serde_probe_http_round_trip() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer ${GH_TOKEN}".to_string(),
        );
        let source = ProbeSource::Http {
            url: "https://api.github.com/notifications".into(),
            headers,
        };
        let action = probe_action(source.clone());
        let json = serde_json::to_string(&action).unwrap();
        assert!(json.contains("\"type\":\"http\""), "{json}");
        match serde_json::from_str::<CronAction>(&json).unwrap() {
            CronAction::Probe { source: back, .. } => assert_eq!(back, source),
            other => panic!("expected Probe, got {other:?}"),
        }
    }

    #[test]
    fn serde_probe_defaults() {
        let json =
            r#"{"kind":"probe","source":{"type":"http","url":"https://x.com/a"},"message":"hi"}"#;
        match serde_json::from_str::<CronAction>(json).unwrap() {
            CronAction::Probe {
                source,
                env,
                fresh_session,
                timeout_secs,
                wake_on_first,
                ..
            } => {
                assert!(fresh_session);
                assert!(!wake_on_first);
                assert!(env.is_empty());
                assert_eq!(timeout_secs, None);
                match source {
                    ProbeSource::Http { headers, .. } => assert!(headers.is_empty()),
                    other => panic!("expected Http, got {other:?}"),
                }
            }
            other => panic!("expected Probe, got {other:?}"),
        }
    }

    #[test]
    fn probe_valid_ok() {
        let mut job = valid_job();
        job.action = probe_action(command_source());
        assert!(job.validate(0).is_ok());
    }

    #[test]
    fn probe_empty_argv_rejected() {
        let mut job = valid_job();
        job.action = probe_action(ProbeSource::Command { argv: Vec::new() });
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("argv must not be empty"), "{err}");
    }

    #[test]
    fn probe_bad_url_scheme_rejected() {
        let mut job = valid_job();
        job.action = probe_action(ProbeSource::Http {
            url: "ftp://example.com/feed".into(),
            headers: BTreeMap::new(),
        });
        let err = job.validate(0).unwrap_err();
        assert!(err.contains("http://"), "{err}");
    }

    #[test]
    fn probe_bad_env_name_rejected() {
        for bad in ["gh_token", "1TOKEN", "GH-TOKEN", "GH_TOKEN=gh", "=X", ""] {
            let mut job = valid_job();
            job.action = CronAction::Probe {
                source: command_source(),
                message: "hi".into(),
                env: vec![bad.into()],
                fresh_session: true,
                timeout_secs: None,
                wake_on_first: false,
            };
            let err = job.validate(0).unwrap_err();
            assert!(err.contains("invalid probe env entry"), "{bad}: {err}");
        }
    }

    #[test]
    fn parse_probe_env_entry_forms() {
        assert_eq!(
            parse_probe_env_entry("GH_TOKEN=GH_NOTIFY_TOKEN").unwrap(),
            ("GH_TOKEN", "GH_NOTIFY_TOKEN")
        );
        assert_eq!(
            parse_probe_env_entry("GH_TOKEN").unwrap(),
            ("GH_TOKEN", "GH_TOKEN")
        );
        assert!(parse_probe_env_entry(&format!("A{}", "B".repeat(63))).is_ok());
        assert!(parse_probe_env_entry(&format!("A{}", "B".repeat(64))).is_err());
    }

    #[test]
    fn probe_source_describe() {
        assert_eq!(command_source().describe(), "command:gh");
        let http = ProbeSource::Http {
            url: "https://user@api.github.com:443/notifications?all=1".into(),
            headers: BTreeMap::new(),
        };
        assert_eq!(http.describe(), "http:api.github.com:443");
    }

    #[test]
    fn serde_workflow_run_tag() {
        let action = CronAction::WorkflowRun {
            workflow_id: "my-wf".into(),
            input: Some("go".into()),
            timeout_secs: Some(60),
        };
        let json = serde_json::to_string(&action).unwrap();
        assert!(json.contains("\"kind\":\"workflow_run\""));
        let back: CronAction = serde_json::from_str(&json).unwrap();
        if let CronAction::WorkflowRun { workflow_id, .. } = back {
            assert_eq!(workflow_id, "my-wf");
        } else {
            panic!("expected WorkflowRun variant");
        }
    }
}
