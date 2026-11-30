//! Slack Socket Mode adapter for the OpenFang channel bridge.
//!
//! Uses Slack Socket Mode WebSocket (app token) for receiving events and the
//! Web API (bot token) for sending responses. No external Slack crate.

use crate::types::{
    split_message, ChannelAdapter, ChannelContent, ChannelMessage, ChannelType, ChannelUser,
    HomeTabSnapshot,
};
use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use futures::{SinkExt, Stream, StreamExt};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, RwLock};
use tracing::{debug, error, info, warn};
use zeroize::Zeroizing;

const SLACK_API_BASE: &str = "https://slack.com/api";
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const SLACK_MSG_LIMIT: usize = 3000;
/// TTL for envelope_id dedup entries. Well above the typical Slack
/// connection-rotation overlap window (< 10s).
const ENVELOPE_TTL: Duration = Duration::from_secs(60);
/// Soft cap on the dedup cache size. When exceeded we GC expired entries.
/// Recent envelope IDs are not reused by Slack, so 10k is more than enough.
const ENVELOPE_CACHE_CAP: usize = 10_000;

/// Returns true if `envelope_id` was already seen within `ENVELOPE_TTL`.
/// On first sight, records the timestamp and returns false. Performs
/// opportunistic GC of expired entries when the cache grows large.
///
/// Slack Socket Mode delivers the same event to multiple active WebSocket
/// connections during connection rotation. Apps must dedupe on `envelope_id`
/// to avoid double-processing.
fn is_duplicate_envelope(cache: &DashMap<String, Instant>, envelope_id: &str) -> bool {
    if envelope_id.is_empty() {
        return false;
    }

    // Opportunistic GC: bound growth without per-call work.
    if cache.len() > ENVELOPE_CACHE_CAP {
        cache.retain(|_, ts| ts.elapsed() < ENVELOPE_TTL);
    }

    if let Some(prev) = cache.get(envelope_id) {
        if prev.elapsed() < ENVELOPE_TTL {
            return true;
        }
    }
    cache.insert(envelope_id.to_string(), Instant::now());
    false
}

/// Shared bot access token + refresh token pair. Zeroized on drop and
/// rotated in place when Slack's token-rotation refresh succeeds.
type TokenPair = Arc<RwLock<(Zeroizing<String>, Option<Zeroizing<String>>)>>;

/// Slack Socket Mode adapter.
pub struct SlackAdapter {
    /// SECURITY: Tokens are zeroized on drop to prevent memory disclosure.
    app_token: Zeroizing<String>,
    /// Bot access token + optional refresh token. The app-level token above
    /// is not part of Slack's token-rotation feature and never expires, so
    /// only the bot token pair needs to rotate.
    bot_tokens: TokenPair,
    /// Slack app client ID, required (with `client_secret`) to call
    /// `oauth.v2.access` for token refresh. `None` disables auto-refresh.
    client_id: Option<String>,
    client_secret: Option<Zeroizing<String>>,
    client: reqwest::Client,
    allowed_channels: Vec<String>,
    shutdown_tx: Arc<watch::Sender<bool>>,
    shutdown_rx: watch::Receiver<bool>,
    /// Bot's own user ID (populated after auth.test).
    bot_user_id: Arc<RwLock<Option<String>>>,
    /// Threads where the bot was @-mentioned. Maps thread_ts -> last interaction time.
    active_threads: Arc<DashMap<String, Instant>>,
    /// How long to track a thread after last interaction.
    thread_ttl: Duration,
    /// Whether auto-thread-reply is enabled.
    auto_thread_reply: bool,
    /// Whether to unfurl (expand previews for) links in posted messages.
    unfurl_links: bool,
    /// Recently-seen envelope_ids. Slack Socket Mode redelivers the same event
    /// across rotated WebSocket connections; this prevents double-processing.
    seen_envelopes: Arc<DashMap<String, Instant>>,
    /// Slack user ID -> resolved display name, so `users.info` is called at
    /// most once per user per process lifetime rather than on every message.
    user_name_cache: Arc<DashMap<String, String>>,
}

impl SlackAdapter {
    pub fn new(
        app_token: String,
        bot_token: String,
        allowed_channels: Vec<String>,
        auto_thread_reply: bool,
        thread_ttl_hours: u64,
        unfurl_links: bool,
    ) -> Self {
        Self::with_refresh_token(
            app_token,
            bot_token,
            None,
            None,
            None,
            allowed_channels,
            auto_thread_reply,
            thread_ttl_hours,
            unfurl_links,
        )
    }

    /// Create a new Slack adapter with optional token-rotation support.
    ///
    /// When `refresh_token`, `client_id`, and `client_secret` are all
    /// `Some`, the adapter automatically calls `oauth.v2.access` with
    /// `grant_type=refresh_token` on a `token_expired` response and retries
    /// the failed call once. Slack rotates the refresh token on every use,
    /// so the new value replaces the old one in memory (not persisted back
    /// to config — same tradeoff as the Matrix MSC2918 refresh flow).
    #[allow(clippy::too_many_arguments)]
    pub fn with_refresh_token(
        app_token: String,
        bot_token: String,
        refresh_token: Option<String>,
        client_id: Option<String>,
        client_secret: Option<String>,
        allowed_channels: Vec<String>,
        auto_thread_reply: bool,
        thread_ttl_hours: u64,
        unfurl_links: bool,
    ) -> Self {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Self {
            app_token: Zeroizing::new(app_token),
            bot_tokens: Arc::new(RwLock::new((
                Zeroizing::new(bot_token),
                refresh_token.map(Zeroizing::new),
            ))),
            client_id,
            client_secret: client_secret.map(Zeroizing::new),
            client: reqwest::Client::new(),
            allowed_channels,
            shutdown_tx: Arc::new(shutdown_tx),
            shutdown_rx,
            bot_user_id: Arc::new(RwLock::new(None)),
            active_threads: Arc::new(DashMap::new()),
            thread_ttl: Duration::from_secs(thread_ttl_hours * 3600),
            auto_thread_reply,
            unfurl_links,
            seen_envelopes: Arc::new(DashMap::new()),
            user_name_cache: Arc::new(DashMap::new()),
        }
    }

    /// Read the current bot access token (cloned).
    async fn current_bot_token(&self) -> String {
        self.bot_tokens.read().await.0.as_str().to_string()
    }

    /// Call `oauth.v2.access` with `grant_type=refresh_token` and rotate the
    /// stored bot token pair. Returns an error if refresh isn't configured
    /// (no refresh token, client ID, or client secret) or the call fails.
    async fn try_refresh_bot_token(&self) -> Result<(), String> {
        let (client_id, client_secret) = match (&self.client_id, &self.client_secret) {
            (Some(id), Some(secret)) => (id.as_str(), secret.as_str()),
            _ => return Err("Slack token refresh not configured (missing client_id/client_secret)".to_string()),
        };
        let refresh_token = {
            let guard = self.bot_tokens.read().await;
            match guard.1.as_ref() {
                Some(rt) => rt.as_str().to_string(),
                None => return Err("no refresh token configured".to_string()),
            }
        };

        let resp = self
            .client
            .post(format!("{SLACK_API_BASE}/oauth.v2.access"))
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("refresh request failed: {e}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("refresh response parse error: {e}"))?;

        if body["ok"].as_bool() != Some(true) {
            let err = body["error"].as_str().unwrap_or("unknown error");
            return Err(format!("oauth.v2.access refresh failed: {err}"));
        }

        let new_access = body["access_token"]
            .as_str()
            .ok_or_else(|| "refresh response missing access_token".to_string())?;
        let new_refresh = body["refresh_token"].as_str().map(String::from);

        let mut guard = self.bot_tokens.write().await;
        guard.0 = Zeroizing::new(new_access.to_string());
        if let Some(rt) = new_refresh {
            guard.1 = Some(Zeroizing::new(rt));
        }
        info!("Slack bot token refreshed via token rotation");
        Ok(())
    }

    /// Validate the bot token by calling auth.test.
    async fn validate_bot_token(&self) -> Result<String, Box<dyn std::error::Error>> {
        let mut token = self.current_bot_token().await;

        for attempt in 0..2 {
            let resp: serde_json::Value = self
                .client
                .post(format!("{SLACK_API_BASE}/auth.test"))
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await?
                .json()
                .await?;

            if resp["ok"].as_bool() == Some(true) {
                let user_id = resp["user_id"].as_str().unwrap_or("unknown").to_string();
                return Ok(user_id);
            }

            let err = resp["error"].as_str().unwrap_or("unknown error");
            if attempt == 0 && err == "token_expired" && self.try_refresh_bot_token().await.is_ok() {
                token = self.current_bot_token().await;
                continue;
            }
            return Err(format!("Slack auth.test failed: {err}").into());
        }
        unreachable!()
    }

    /// Send a message to a Slack channel via chat.postMessage.
    async fn api_send_message(
        &self,
        channel_id: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let chunks = split_message(text, SLACK_MSG_LIMIT);

        for chunk in chunks {
            let mut body = serde_json::json!({
                "channel": channel_id,
                "text": chunk,
                "unfurl_links": self.unfurl_links,
                "unfurl_media": self.unfurl_links,
            });
            if let Some(ts) = thread_ts {
                body["thread_ts"] = serde_json::json!(ts);
            }

            let mut token = self.current_bot_token().await;
            for attempt in 0..2 {
                let resp: serde_json::Value = self
                    .client
                    .post(format!("{SLACK_API_BASE}/chat.postMessage"))
                    .header("Authorization", format!("Bearer {token}"))
                    .json(&body)
                    .send()
                    .await?
                    .json()
                    .await?;

                if resp["ok"].as_bool() == Some(true) {
                    break;
                }

                let err = resp["error"].as_str().unwrap_or("unknown");
                if attempt == 0 && err == "token_expired" && self.try_refresh_bot_token().await.is_ok() {
                    token = self.current_bot_token().await;
                    continue;
                }
                warn!("Slack chat.postMessage failed: {err}");
                break;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ChannelAdapter for SlackAdapter {
    fn name(&self) -> &str {
        "slack"
    }

    fn channel_type(&self) -> ChannelType {
        ChannelType::Slack
    }

    async fn start(
        &self,
    ) -> Result<Pin<Box<dyn Stream<Item = ChannelMessage> + Send>>, Box<dyn std::error::Error>>
    {
        // Validate bot token first
        let bot_user_id_val = self.validate_bot_token().await?;
        *self.bot_user_id.write().await = Some(bot_user_id_val.clone());
        info!("Slack bot authenticated (user_id: {bot_user_id_val})");

        let (tx, rx) = mpsc::channel::<ChannelMessage>(256);

        let app_token = self.app_token.clone();
        let bot_user_id = self.bot_user_id.clone();
        let bot_tokens = self.bot_tokens.clone();
        let user_name_cache = self.user_name_cache.clone();
        let allowed_channels = self.allowed_channels.clone();
        let client = self.client.clone();
        let mut shutdown = self.shutdown_rx.clone();
        let active_threads = self.active_threads.clone();
        let auto_thread_reply = self.auto_thread_reply;
        let seen_envelopes = self.seen_envelopes.clone();

        // Spawn periodic cleanup of expired thread entries.
        {
            let active_threads = self.active_threads.clone();
            let thread_ttl = self.thread_ttl;
            let mut cleanup_shutdown = self.shutdown_rx.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(300));
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            active_threads.retain(|_, last| last.elapsed() < thread_ttl);
                        }
                        _ = cleanup_shutdown.changed() => {
                            if *cleanup_shutdown.borrow() {
                                return;
                            }
                        }
                    }
                }
            });
        }

        tokio::spawn(async move {
            let mut backoff = INITIAL_BACKOFF;

            loop {
                if *shutdown.borrow() {
                    break;
                }

                // Get a fresh WebSocket URL
                let ws_url_result = get_socket_mode_url(&client, &app_token)
                    .await
                    .map_err(|e| e.to_string());
                let ws_url = match ws_url_result {
                    Ok(url) => url,
                    Err(err_msg) => {
                        warn!("Slack: failed to get WebSocket URL: {err_msg}, retrying in {backoff:?}");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                };

                info!("Connecting to Slack Socket Mode...");

                let ws_result = tokio_tungstenite::connect_async(&ws_url).await;
                let ws_stream = match ws_result {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        warn!("Slack WebSocket connection failed: {e}, retrying in {backoff:?}");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                };

                backoff = INITIAL_BACKOFF;
                info!("Slack Socket Mode connected");

                let (mut ws_tx, mut ws_rx) = ws_stream.split();

                let should_reconnect = 'inner: loop {
                    let msg = tokio::select! {
                        msg = ws_rx.next() => msg,
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                let _ = ws_tx.close().await;
                                return;
                            }
                            continue;
                        }
                    };

                    let msg = match msg {
                        Some(Ok(m)) => m,
                        Some(Err(e)) => {
                            warn!("Slack WebSocket error: {e}");
                            break 'inner true;
                        }
                        None => {
                            info!("Slack WebSocket closed");
                            break 'inner true;
                        }
                    };

                    let text = match msg {
                        tokio_tungstenite::tungstenite::Message::Text(t) => t,
                        tokio_tungstenite::tungstenite::Message::Close(_) => {
                            info!("Slack Socket Mode closed by server");
                            break 'inner true;
                        }
                        _ => continue,
                    };

                    let payload: serde_json::Value = match serde_json::from_str(&text) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("Slack: failed to parse message: {e}");
                            continue;
                        }
                    };

                    let envelope_type = payload["type"].as_str().unwrap_or("");

                    match envelope_type {
                        "hello" => {
                            debug!("Slack Socket Mode hello received");
                        }

                        "events_api" => {
                            // Acknowledge the envelope
                            let envelope_id = payload["envelope_id"].as_str().unwrap_or("");
                            if !envelope_id.is_empty() {
                                let ack = serde_json::json!({ "envelope_id": envelope_id });
                                if let Err(e) = ws_tx
                                    .send(tokio_tungstenite::tungstenite::Message::Text(
                                        serde_json::to_string(&ack).unwrap(),
                                    ))
                                    .await
                                {
                                    error!("Slack: failed to send ack: {e}");
                                    break 'inner true;
                                }
                            }

                            // Dedup: Slack redelivers the same event on the new
                            // connection during the rotation overlap. Ack on
                            // both, but only forward to the agent once.
                            if is_duplicate_envelope(&seen_envelopes, envelope_id) {
                                debug!("Slack: skipping duplicate envelope_id {envelope_id}");
                                continue;
                            }

                            // Extract the event
                            let event = &payload["payload"]["event"];

                            // Slack fires this whenever a user opens (or
                            // returns to) the app's Home tab. Until an app
                            // calls views.publish at least once for a given
                            // user, Slack shows a static "This is still a
                            // work in progress" placeholder — so we publish
                            // fresh content on every open.
                            //
                            // The actual publish needs kernel-derived stats
                            // (agent count, usage, etc.), which this raw
                            // Socket Mode loop has no access to — so it's
                            // forwarded as a sentinel `ChannelMessage` that
                            // `dispatch_message` intercepts before normal
                            // routing, where `ChannelBridgeHandle` is
                            // available.
                            if event["type"].as_str() == Some("app_home_opened")
                                && event["tab"].as_str() == Some("home")
                            {
                                if let Some(user_id) = event["user"].as_str() {
                                    let msg = ChannelMessage {
                                        channel: ChannelType::Slack,
                                        platform_message_id: format!("home-{user_id}"),
                                        sender: ChannelUser {
                                            platform_id: user_id.to_string(),
                                            display_name: user_id.to_string(),
                                            openfang_user: None,
                                        },
                                        content: ChannelContent::Command {
                                            name: crate::bridge::HOME_VIEW_REQUEST_COMMAND
                                                .to_string(),
                                            args: vec![],
                                        },
                                        target_agent: None,
                                        timestamp: Utc::now(),
                                        is_group: false,
                                        thread_id: None,
                                        metadata: HashMap::new(),
                                    };
                                    if tx.send(msg).await.is_err() {
                                        return;
                                    }
                                }
                                continue;
                            }

                            if let Some(mut msg) = parse_slack_event(
                                event,
                                &bot_user_id,
                                &allowed_channels,
                                &active_threads,
                                auto_thread_reply,
                            )
                            .await
                            {
                                // parse_slack_event sets display_name to the raw Slack
                                // user ID (it has no network access); resolve it to an
                                // actual name here so the agent doesn't see every
                                // sender as an opaque "U0123456" — and, in a shared
                                // context, doesn't have to guess who's who.
                                if let Some(user_id) =
                                    msg.metadata.get("sender_user_id").and_then(|v| v.as_str())
                                {
                                    let token = bot_tokens.read().await.0.as_str().to_string();
                                    msg.sender.display_name =
                                        resolve_display_name(&client, &token, &user_name_cache, user_id)
                                            .await;
                                }

                                debug!(
                                    "Slack message from {}: {:?}",
                                    msg.sender.display_name, msg.content
                                );
                                if tx.send(msg).await.is_err() {
                                    return;
                                }
                            }
                        }

                        "disconnect" => {
                            let reason = payload["reason"].as_str().unwrap_or("unknown");
                            info!("Slack disconnect request: {reason}");
                            break 'inner true;
                        }

                        _ => {
                            debug!("Slack envelope type: {envelope_type}");
                        }
                    }
                };

                if !should_reconnect || *shutdown.borrow() {
                    break;
                }

                warn!("Slack: reconnecting in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }

            info!("Slack Socket Mode loop stopped");
        });

        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Box::pin(stream))
    }

    async fn send(
        &self,
        user: &ChannelUser,
        content: ChannelContent,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let channel_id = &user.platform_id;
        match content {
            ChannelContent::Text(text) => {
                self.api_send_message(channel_id, &text, None).await?;
            }
            _ => {
                self.api_send_message(channel_id, "(Unsupported content type)", None)
                    .await?;
            }
        }
        Ok(())
    }

    async fn send_in_thread(
        &self,
        user: &ChannelUser,
        content: ChannelContent,
        thread_id: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let channel_id = &user.platform_id;
        match content {
            ChannelContent::Text(text) => {
                self.api_send_message(channel_id, &text, Some(thread_id))
                    .await?;
            }
            _ => {
                self.api_send_message(channel_id, "(Unsupported content type)", Some(thread_id))
                    .await?;
            }
        }
        Ok(())
    }

    async fn stop(&self) -> Result<(), Box<dyn std::error::Error>> {
        let _ = self.shutdown_tx.send(true);
        Ok(())
    }

    async fn publish_home_view(
        &self,
        user_platform_id: &str,
        stats: &HomeTabSnapshot,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let token = self.current_bot_token().await;
        publish_home_tab(&self.client, &token, user_platform_id, stats)
            .await
            .map_err(|e| e.into())
    }
}

/// Helper to get Socket Mode WebSocket URL.
async fn get_socket_mode_url(
    client: &reqwest::Client,
    app_token: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let resp: serde_json::Value = client
        .post(format!("{SLACK_API_BASE}/apps.connections.open"))
        .header("Authorization", format!("Bearer {app_token}"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send()
        .await?
        .json()
        .await?;

    if resp["ok"].as_bool() != Some(true) {
        let err = resp["error"].as_str().unwrap_or("unknown error");
        return Err(format!("Slack apps.connections.open failed: {err}").into());
    }

    resp["url"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| "Missing 'url' in connections.open response".into())
}

/// Format a second count as "Xh Ym" (or "Ym" under an hour).
fn format_uptime(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Build the Block Kit blocks for the App Home "Home" tab from a live
/// `HomeTabSnapshot`.
///
/// Slack slash-command syntax (`/agent`, `/help`, ...) only works for
/// commands an app has registered with Slack itself — openfang's own chat
/// commands are plain text starting with `/`, which Slack's client
/// intercepts and rejects before it ever reaches the bot. So this shows
/// live system stats instead of a command list that wouldn't actually work
/// when clicked/typed.
fn build_home_tab_blocks(stats: &HomeTabSnapshot) -> Vec<serde_json::Value> {
    let health = if stats.healthy { "🟢 Healthy" } else { "🔴 Degraded" };
    let channels_text = if stats.active_channels.is_empty() {
        "_none connected_".to_string()
    } else {
        stats
            .active_channels
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let providers_text = if stats.providers.is_empty() {
        "_none configured_".to_string()
    } else {
        stats
            .providers
            .iter()
            .map(|(id, name)| format!("• {name} (`{id}`)"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    vec![
        serde_json::json!({
            "type": "header",
            "text": { "type": "plain_text", "text": "🦊 OpenFang", "emoji": true }
        }),
        serde_json::json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": "Send me a *direct message* to chat with your agent." }
        }),
        serde_json::json!({ "type": "divider" }),
        serde_json::json!({
            "type": "section",
            "fields": [
                { "type": "mrkdwn", "text": format!("*Agents*\n{} running / {} total", stats.agents_running, stats.agents_total) },
                { "type": "mrkdwn", "text": format!("*Uptime*\n{}", format_uptime(stats.uptime_seconds)) },
                { "type": "mrkdwn", "text": format!("*Tokens used*\n{}", stats.total_tokens) },
                { "type": "mrkdwn", "text": format!("*Total cost*\n${:.4}", stats.total_cost_usd) },
                { "type": "mrkdwn", "text": format!("*Tool calls*\n{}", stats.total_tool_calls) },
                { "type": "mrkdwn", "text": format!("*Skills installed*\n{}", stats.skills_count) },
                { "type": "mrkdwn", "text": format!("*MCP hands*\n{} active / {} available", stats.hands_active, stats.hands_total) },
                { "type": "mrkdwn", "text": format!("*System health*\n{health}") },
            ]
        }),
        serde_json::json!({ "type": "divider" }),
        serde_json::json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": format!("*Active channels*\n{channels_text}") }
        }),
        serde_json::json!({ "type": "divider" }),
        serde_json::json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": format!("*Configured providers*\n{providers_text}") }
        }),
    ]
}

/// Resolve a Slack user ID to a human display name via `users.info`.
///
/// Falls back to the raw ID on any failure (missing `users:read` scope,
/// network error, deactivated/deleted user) so a lookup failure never blocks
/// message delivery — it just means the agent sees "U0123456" instead of a
/// name for that message, same as before this existed.
///
/// A Slack profile's `display_name` is often an empty string (many users
/// never set one), so this falls back to `real_name`, then the bot-facing
/// `name`, before giving up and returning the raw ID.
async fn resolve_display_name(
    client: &reqwest::Client,
    bot_token: &str,
    cache: &DashMap<String, String>,
    user_id: &str,
) -> String {
    if let Some(name) = cache.get(user_id) {
        return name.clone();
    }

    let resp = match client
        .get(format!("{SLACK_API_BASE}/users.info"))
        .header("Authorization", format!("Bearer {bot_token}"))
        .query(&[("user", user_id)])
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("Slack users.info request failed for {user_id}: {e}");
            return user_id.to_string();
        }
    };

    let body: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            warn!("Slack users.info response parse error for {user_id}: {e}");
            return user_id.to_string();
        }
    };

    if body["ok"].as_bool() != Some(true) {
        warn!(
            "Slack users.info failed for {user_id}: {}",
            body["error"].as_str().unwrap_or("unknown error")
        );
        return user_id.to_string();
    }

    let name = extract_display_name(&body, user_id);
    cache.insert(user_id.to_string(), name.clone());
    name
}

/// Pick a display name out of a `users.info` response body, falling back
/// through `profile.display_name` -> `real_name` -> `name` -> the raw ID.
/// Pulled out of `resolve_display_name` so the fallback chain is testable
/// without a network call.
fn extract_display_name(body: &serde_json::Value, user_id: &str) -> String {
    body["user"]["profile"]["display_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| body["user"]["real_name"].as_str())
        .or_else(|| body["user"]["name"].as_str())
        .unwrap_or(user_id)
        .to_string()
}

/// Publish the App Home "Home" tab for `user_id` via `views.publish`.
///
/// Slack shows a static "This is still a work in progress" placeholder in
/// the Home tab until an app publishes a view for it, so this is called
/// every time a user opens the tab.
async fn publish_home_tab(
    client: &reqwest::Client,
    bot_token: &str,
    user_id: &str,
    stats: &HomeTabSnapshot,
) -> Result<(), String> {
    let blocks = build_home_tab_blocks(stats);

    let resp = client
        .post(format!("{SLACK_API_BASE}/views.publish"))
        .header("Authorization", format!("Bearer {bot_token}"))
        .json(&serde_json::json!({
            "user_id": user_id,
            "view": { "type": "home", "blocks": blocks }
        }))
        .send()
        .await
        .map_err(|e| format!("views.publish request failed: {e}"))?;

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("views.publish response parse error: {e}"))?;

    if body["ok"].as_bool() != Some(true) {
        let err = body["error"].as_str().unwrap_or("unknown error");
        return Err(format!("views.publish failed: {err}"));
    }
    Ok(())
}

/// Parse a Slack event into a `ChannelMessage`.
async fn parse_slack_event(
    event: &serde_json::Value,
    bot_user_id: &Arc<RwLock<Option<String>>>,
    allowed_channels: &[String],
    active_threads: &Arc<DashMap<String, Instant>>,
    auto_thread_reply: bool,
) -> Option<ChannelMessage> {
    let event_type = event["type"].as_str()?;
    if event_type != "message" && event_type != "app_mention" {
        return None;
    }

    // Handle message_changed subtype: extract inner message
    let subtype = event["subtype"].as_str();
    let (msg_data, is_edit) = match subtype {
        Some("message_changed") => {
            // Edited messages have the new content in event.message
            match event.get("message") {
                Some(inner) => (inner, true),
                None => return None,
            }
        }
        Some(_) => return None, // Skip other subtypes (joins, leaves, etc.)
        None => (event, false),
    };

    // Filter out bot's own messages
    if msg_data.get("bot_id").is_some() {
        return None;
    }
    let user_id = msg_data["user"]
        .as_str()
        .or_else(|| event["user"].as_str())?;
    if let Some(ref bid) = *bot_user_id.read().await {
        if user_id == bid {
            return None;
        }
    }

    let channel = event["channel"].as_str()?;

    // Filter by allowed channels
    if !allowed_channels.is_empty() && !allowed_channels.contains(&channel.to_string()) {
        return None;
    }

    let text = msg_data["text"].as_str().unwrap_or("");
    if text.is_empty() {
        return None;
    }

    let ts = if is_edit {
        msg_data["ts"]
            .as_str()
            .unwrap_or(event["ts"].as_str().unwrap_or("0"))
    } else {
        event["ts"].as_str().unwrap_or("0")
    };

    // Parse timestamp (Slack uses epoch.microseconds format)
    let timestamp = ts
        .split('.')
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .and_then(|epoch| chrono::DateTime::from_timestamp(epoch, 0))
        .unwrap_or_else(chrono::Utc::now);

    // Parse commands (messages starting with /)
    let content = if text.starts_with('/') {
        let parts: Vec<&str> = text.splitn(2, ' ').collect();
        let cmd_name = &parts[0][1..];
        let args = if parts.len() > 1 {
            parts[1].split_whitespace().map(String::from).collect()
        } else {
            vec![]
        };
        ChannelContent::Command {
            name: cmd_name.to_string(),
            args,
        }
    } else {
        ChannelContent::Text(text.to_string())
    };

    // Extract thread_id: threaded replies have `thread_ts`, top-level messages
    // use their own `ts` so the reply will start a thread under the original.
    let thread_id = msg_data["thread_ts"]
        .as_str()
        .or_else(|| event["thread_ts"].as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(ts.to_string()));

    // Check if the bot was @-mentioned (for group_policy = "mention_only")
    let mut metadata = HashMap::new();
    // Stash the Slack user ID so the router can key bindings on user, not channel.
    // (`sender.platform_id` below is the channel ID, used for the send path.)
    metadata.insert("sender_user_id".to_string(), serde_json::json!(user_id));
    if event_type == "app_mention" {
        metadata.insert("was_mentioned".to_string(), serde_json::Value::Bool(true));
    }

    // Determine the real thread_ts from the event (None for top-level messages).
    let real_thread_ts = msg_data["thread_ts"]
        .as_str()
        .or_else(|| event["thread_ts"].as_str());

    let mut explicitly_mentioned = false;
    if let Some(ref bid) = *bot_user_id.read().await {
        let mention_tag = format!("<@{bid}>");
        if text.contains(&mention_tag) {
            explicitly_mentioned = true;
            metadata.insert("was_mentioned".to_string(), serde_json::json!(true));

            // Track thread for auto-reply on subsequent messages.
            if let Some(tts) = real_thread_ts {
                active_threads.insert(tts.to_string(), Instant::now());
            }
        }
    }

    // Auto-reply to follow-up messages in tracked threads.
    if !explicitly_mentioned && auto_thread_reply {
        if let Some(tts) = real_thread_ts {
            if let Some(mut entry) = active_threads.get_mut(tts) {
                // Refresh TTL and mark as mentioned so dispatch proceeds.
                *entry = Instant::now();
                metadata.insert("was_mentioned".to_string(), serde_json::json!(true));
            }
        }
    }

    // Slack tags `message` events with `channel_type`: "im" for 1:1 DMs,
    // "mpim"/"group"/"channel" otherwise. `app_mention` events omit it, but
    // those only ever fire in channels (you can't @-mention a bot in a DM),
    // so treat a missing value as non-DM. Fall back to the channel ID prefix
    // ("D..." = DM) for the rare event that omits both.
    //
    // Getting this wrong routes DMs through `group_policy` (which defaults
    // to mention-only) instead of `dm_policy`, silently dropping every DM
    // that doesn't @-mention the bot.
    let is_group = match event["channel_type"].as_str() {
        Some(ct) => ct != "im",
        None => !channel.starts_with('D'),
    };

    Some(ChannelMessage {
        channel: ChannelType::Slack,
        platform_message_id: ts.to_string(),
        sender: ChannelUser {
            platform_id: channel.to_string(),
            display_name: user_id.to_string(), // Slack user IDs as display name
            openfang_user: None,
        },
        content,
        target_agent: None,
        timestamp,
        is_group,
        thread_id,
        metadata,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_parse_slack_event_basic() {
        let bot_id = Arc::new(RwLock::new(Some("B123".to_string())));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "C789",
            "text": "Hello agent!",
            "ts": "1700000000.000100"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true)
            .await
            .unwrap();
        assert_eq!(msg.channel, ChannelType::Slack);
        assert_eq!(msg.sender.platform_id, "C789");
        assert!(matches!(msg.content, ChannelContent::Text(ref t) if t == "Hello agent!"));
        assert!(msg.is_group, "channel message with no channel_type should default to group");
    }

    #[tokio::test]
    async fn test_parse_slack_event_dm_via_channel_type() {
        let bot_id = Arc::new(RwLock::new(Some("B123".to_string())));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "D789",
            "channel_type": "im",
            "text": "hey there",
            "ts": "1700000000.000100"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true)
            .await
            .unwrap();
        assert!(!msg.is_group, "channel_type=im must not be routed as a group message");
    }

    #[tokio::test]
    async fn test_parse_slack_event_dm_via_channel_id_fallback() {
        // Some DM-shaped events omit channel_type; fall back to the "D" ID prefix.
        let bot_id = Arc::new(RwLock::new(Some("B123".to_string())));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "D789",
            "text": "hey there",
            "ts": "1700000000.000100"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true)
            .await
            .unwrap();
        assert!(!msg.is_group, "channel ID starting with D must not be routed as a group message");
    }

    #[tokio::test]
    async fn test_parse_slack_event_mpim_is_group() {
        let bot_id = Arc::new(RwLock::new(Some("B123".to_string())));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "G789",
            "channel_type": "mpim",
            "text": "hey team",
            "ts": "1700000000.000100"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true)
            .await
            .unwrap();
        assert!(msg.is_group, "mpim must still be routed as a group message");
    }

    #[tokio::test]
    async fn test_parse_slack_event_filters_bot() {
        let bot_id = Arc::new(RwLock::new(Some("B123".to_string())));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "C789",
            "text": "Bot message",
            "ts": "1700000000.000100",
            "bot_id": "B999"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true).await;
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn test_parse_slack_event_filters_own_user() {
        let bot_id = Arc::new(RwLock::new(Some("U456".to_string())));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "C789",
            "text": "My message",
            "ts": "1700000000.000100"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true).await;
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn test_parse_slack_event_channel_filter() {
        let bot_id = Arc::new(RwLock::new(None));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "C789",
            "text": "Hello",
            "ts": "1700000000.000100"
        });

        // Not in allowed channels
        let msg = parse_slack_event(
            &event,
            &bot_id,
            &["C111".to_string(), "C222".to_string()],
            &Arc::new(DashMap::new()),
            true,
        )
        .await;
        assert!(msg.is_none());

        // In allowed channels
        let msg = parse_slack_event(
            &event,
            &bot_id,
            &["C789".to_string()],
            &Arc::new(DashMap::new()),
            true,
        )
        .await;
        assert!(msg.is_some());
    }

    #[tokio::test]
    async fn test_parse_slack_event_skips_other_subtypes() {
        let bot_id = Arc::new(RwLock::new(None));
        // Non-message_changed subtypes should still be filtered
        let event = serde_json::json!({
            "type": "message",
            "subtype": "channel_join",
            "user": "U456",
            "channel": "C789",
            "text": "joined",
            "ts": "1700000000.000100"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true).await;
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn test_parse_slack_command() {
        let bot_id = Arc::new(RwLock::new(None));
        let event = serde_json::json!({
            "type": "message",
            "user": "U456",
            "channel": "C789",
            "text": "/agent hello-world",
            "ts": "1700000000.000100"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true)
            .await
            .unwrap();
        match &msg.content {
            ChannelContent::Command { name, args } => {
                assert_eq!(name, "agent");
                assert_eq!(args, &["hello-world"]);
            }
            other => panic!("Expected Command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_parse_slack_event_message_changed() {
        let bot_id = Arc::new(RwLock::new(Some("B123".to_string())));
        let event = serde_json::json!({
            "type": "message",
            "subtype": "message_changed",
            "channel": "C789",
            "message": {
                "user": "U456",
                "text": "Edited message text",
                "ts": "1700000000.000100"
            },
            "ts": "1700000001.000200"
        });

        let msg = parse_slack_event(&event, &bot_id, &[], &Arc::new(DashMap::new()), true)
            .await
            .unwrap();
        assert_eq!(msg.channel, ChannelType::Slack);
        assert_eq!(msg.sender.platform_id, "C789");
        assert!(matches!(msg.content, ChannelContent::Text(ref t) if t == "Edited message text"));
    }

    #[test]
    fn test_slack_adapter_creation() {
        let adapter = SlackAdapter::new(
            "xapp-test".to_string(),
            "xoxb-test".to_string(),
            vec!["C123".to_string()],
            true,
            24,
            true,
        );
        assert_eq!(adapter.name(), "slack");
        assert_eq!(adapter.channel_type(), ChannelType::Slack);
    }

    #[tokio::test]
    async fn test_refresh_without_client_credentials_errors() {
        // `new()` never sets refresh_token/client_id/client_secret, so a
        // refresh attempt must fail fast instead of hitting the network.
        let adapter = SlackAdapter::new(
            "xapp-test".to_string(),
            "xoxb-test".to_string(),
            vec![],
            true,
            24,
            true,
        );
        let err = adapter.try_refresh_bot_token().await.unwrap_err();
        assert!(err.contains("not configured"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn test_refresh_without_refresh_token_errors() {
        // client_id/client_secret alone aren't enough without a refresh token.
        let adapter = SlackAdapter::with_refresh_token(
            "xapp-test".to_string(),
            "xoxb-test".to_string(),
            None,
            Some("client-id".to_string()),
            Some("client-secret".to_string()),
            vec![],
            true,
            24,
            true,
        );
        let err = adapter.try_refresh_bot_token().await.unwrap_err();
        assert_eq!(err, "no refresh token configured");
    }

    #[tokio::test]
    async fn test_current_bot_token_reflects_constructor_value() {
        let adapter = SlackAdapter::with_refresh_token(
            "xapp-test".to_string(),
            "xoxb-initial".to_string(),
            Some("xoxe-1-refresh".to_string()),
            Some("client-id".to_string()),
            Some("client-secret".to_string()),
            vec![],
            true,
            24,
            true,
        );
        assert_eq!(adapter.current_bot_token().await, "xoxb-initial");
    }

    #[test]
    fn test_extract_display_name_prefers_profile_display_name() {
        let body = serde_json::json!({
            "user": {
                "profile": { "display_name": "denis" },
                "real_name": "Denis Babani",
                "name": "denis.babani"
            }
        });
        assert_eq!(extract_display_name(&body, "U123"), "denis");
    }

    #[test]
    fn test_extract_display_name_falls_back_to_real_name_when_display_name_empty() {
        // Common case: most Slack users never set a custom display name,
        // so profile.display_name is present but an empty string, not absent.
        let body = serde_json::json!({
            "user": {
                "profile": { "display_name": "" },
                "real_name": "Denis Babani",
                "name": "denis.babani"
            }
        });
        assert_eq!(extract_display_name(&body, "U123"), "Denis Babani");
    }

    #[test]
    fn test_extract_display_name_falls_back_to_name_when_real_name_missing() {
        let body = serde_json::json!({
            "user": { "profile": {}, "name": "denis.babani" }
        });
        assert_eq!(extract_display_name(&body, "U123"), "denis.babani");
    }

    #[test]
    fn test_extract_display_name_falls_back_to_raw_id_when_all_missing() {
        let body = serde_json::json!({ "user": {} });
        assert_eq!(extract_display_name(&body, "U123"), "U123");
    }

    #[tokio::test]
    async fn test_resolve_display_name_cache_hit_skips_network() {
        // A bogus base URL would fail immediately if this ever tried to hit
        // the network — the cache hit must return before that's possible.
        let cache = DashMap::new();
        cache.insert("U123".to_string(), "Denis Babani".to_string());
        let client = reqwest::Client::new();
        let name = resolve_display_name(&client, "xoxb-fake", &cache, "U123").await;
        assert_eq!(name, "Denis Babani");
    }

    fn sample_home_tab_stats() -> HomeTabSnapshot {
        HomeTabSnapshot {
            agents_total: 3,
            agents_running: 2,
            uptime_seconds: 3725, // 1h 2m
            active_channels: vec!["slack".to_string(), "discord".to_string()],
            total_tokens: 123_456,
            total_cost_usd: 4.5678,
            total_tool_calls: 42,
            skills_count: 7,
            hands_total: 5,
            hands_active: 2,
            providers: vec![("anthropic".to_string(), "Anthropic".to_string())],
            healthy: true,
        }
    }

    #[test]
    fn test_home_tab_blocks_within_slack_limits() {
        let blocks = build_home_tab_blocks(&sample_home_tab_stats());
        // Slack caps a view at 100 blocks, 10 fields per section, and 2000
        // chars per field text (3000 for a plain section "text").
        assert!(blocks.len() <= 100, "{} blocks exceeds Slack's limit", blocks.len());
        for block in &blocks {
            if let Some(text) = block["text"]["text"].as_str() {
                assert!(text.len() <= 3000, "block text exceeds 3000 chars: {text}");
            }
            if let Some(fields) = block["fields"].as_array() {
                assert!(fields.len() <= 10, "section has {} fields, Slack caps at 10", fields.len());
                for f in fields {
                    let text = f["text"].as_str().unwrap_or("");
                    assert!(text.len() <= 2000, "field text exceeds 2000 chars: {text}");
                }
            }
        }
    }

    #[test]
    fn test_home_tab_blocks_show_live_stats_not_commands() {
        // Slack intercepts unregistered `/word` input client-side before it
        // ever reaches the bot, so a command list here would be misleading.
        // The tab must show real stats instead.
        let stats = sample_home_tab_stats();
        let blocks = build_home_tab_blocks(&stats);
        let rendered = serde_json::to_string(&blocks).unwrap();

        assert!(rendered.contains("2 running / 3 total"), "missing agent counts");
        assert!(rendered.contains("1h 2m"), "missing formatted uptime");
        assert!(rendered.contains("123456"), "missing token count");
        assert!(rendered.contains("4.5678"), "missing cost");
        assert!(rendered.contains("42"), "missing tool call count");
        assert!(rendered.contains("Anthropic"), "missing provider list");
        assert!(rendered.contains("slack") && rendered.contains("discord"), "missing active channels");
        for spec in crate::bridge::channel_command_specs() {
            assert!(
                !rendered.contains(&format!("`/{}`", spec.name)),
                "Home tab should not list /{} as a runnable command",
                spec.name
            );
        }
    }

    #[test]
    fn test_home_tab_starts_with_header() {
        let blocks = build_home_tab_blocks(&sample_home_tab_stats());
        assert_eq!(blocks[0]["type"], "header");
    }

    #[test]
    fn test_home_tab_empty_channels_and_providers_render_placeholder() {
        let stats = HomeTabSnapshot::default();
        let blocks = build_home_tab_blocks(&stats);
        let rendered = serde_json::to_string(&blocks).unwrap();
        assert!(rendered.contains("none connected"));
        assert!(rendered.contains("none configured"));
    }

    #[test]
    fn test_slack_adapter_unfurl_links_enabled() {
        let adapter = SlackAdapter::new(
            "xapp-test".to_string(),
            "xoxb-test".to_string(),
            vec![],
            true,
            24,
            true,
        );
        assert!(adapter.unfurl_links);
    }

    #[test]
    fn test_slack_adapter_unfurl_links_disabled() {
        let adapter = SlackAdapter::new(
            "xapp-test".to_string(),
            "xoxb-test".to_string(),
            vec![],
            true,
            24,
            false,
        );
        assert!(!adapter.unfurl_links);
    }

    #[test]
    fn test_envelope_dedup_skips_second_delivery() {
        // Simulates Slack redelivering the same event across a connection
        // rotation: the envelope is acked on both connections but the agent
        // must only see it once.
        let cache: DashMap<String, Instant> = DashMap::new();
        let envelope_id = "8d2e1c5a-4f3b-49a1-b6e2-7c0a9f1234ab";

        // First delivery on the old connection: not a duplicate, forward.
        assert!(
            !is_duplicate_envelope(&cache, envelope_id),
            "first sight of envelope must not be flagged as duplicate"
        );

        // Second delivery on the new connection: duplicate, skip.
        assert!(
            is_duplicate_envelope(&cache, envelope_id),
            "second sight of same envelope must be flagged as duplicate"
        );

        // Simulate the receive-loop pattern: count how many times the agent
        // would actually be invoked across two deliveries.
        let mut agent_invocations = 0;
        for _delivery in 0..2 {
            if !is_duplicate_envelope(&cache, envelope_id) {
                agent_invocations += 1;
            }
        }
        assert_eq!(
            agent_invocations, 0,
            "after initial double-delivery, no further invocations should occur within TTL"
        );
    }

    #[test]
    fn test_envelope_dedup_distinct_ids_pass_through() {
        let cache: DashMap<String, Instant> = DashMap::new();
        assert!(!is_duplicate_envelope(&cache, "envelope-a"));
        assert!(!is_duplicate_envelope(&cache, "envelope-b"));
        assert!(!is_duplicate_envelope(&cache, "envelope-c"));
        // Each unique envelope_id should be seen exactly once.
        assert_eq!(cache.len(), 3);
    }

    #[test]
    fn test_envelope_dedup_empty_id_never_dedupes() {
        // Defensive: malformed payloads with no envelope_id should not poison
        // the cache or short-circuit forwarding.
        let cache: DashMap<String, Instant> = DashMap::new();
        assert!(!is_duplicate_envelope(&cache, ""));
        assert!(!is_duplicate_envelope(&cache, ""));
        assert_eq!(cache.len(), 0);
    }
}
