//! Generic Slack Socket Mode connection.
//!
//! Opens a Socket Mode WebSocket with an app-level token, keeps it alive
//! across reconnects with exponential backoff, acknowledges and dedupes
//! `events_api` envelopes, and forwards everything to a consumer as
//! [`SocketEvent`]s. It knows nothing about what the events mean, so the bot
//! adapter and other consumers (such as an archive service) can share it.

use dashmap::DashMap;
use futures::{SinkExt, StreamExt};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, warn};
use zeroize::Zeroizing;

const MAX_BACKOFF: Duration = Duration::from_secs(60);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// TTL for envelope_id dedup entries. Well above the typical Slack
/// connection-rotation overlap window (< 10s).
const ENVELOPE_TTL: Duration = Duration::from_secs(60);
/// Soft cap on the dedup cache size. When exceeded we GC expired entries.
/// Recent envelope IDs are not reused by Slack, so 10k is more than enough.
const ENVELOPE_CACHE_CAP: usize = 10_000;

/// An event emitted by [`run_socket_mode`] to its consumer.
#[derive(Debug, Clone)]
pub enum SocketEvent {
    /// A WebSocket connection was established.
    Connected,
    /// The connection ended and a reconnect will follow (unless shutting
    /// down). `error` is `Some` for failures, `None` for a clean close or a
    /// Slack disconnect request.
    Disconnected { error: Option<String> },
    /// A Socket Mode envelope other than `hello` / `disconnect`.
    /// `events_api` envelopes are already acknowledged and deduplicated;
    /// other types are forwarded as-is without acknowledgement.
    Envelope {
        envelope_type: String,
        payload: serde_json::Value,
    },
}

/// Returns true if `envelope_id` was already seen within `ENVELOPE_TTL`.
/// On first sight, records the timestamp and returns false. Performs
/// opportunistic GC of expired entries when the cache grows large.
///
/// Slack Socket Mode delivers the same event to multiple active WebSocket
/// connections during connection rotation. Apps must dedupe on `envelope_id`
/// to avoid double-processing.
pub(crate) fn is_duplicate_envelope(cache: &DashMap<String, Instant>, envelope_id: &str) -> bool {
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

/// Get a fresh Socket Mode WebSocket URL via `apps.connections.open`.
async fn get_socket_mode_url(
    client: &reqwest::Client,
    base_url: &str,
    app_token: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let resp: serde_json::Value = client
        .post(format!("{base_url}/apps.connections.open"))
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

/// Run the Socket Mode connect/read/reconnect loop until `shutdown` turns
/// true or the consumer drops the receiving end of `tx`.
///
/// `base_url` is the Slack Web API base (e.g. `https://slack.com/api`).
pub async fn run_socket_mode(
    client: reqwest::Client,
    app_token: String,
    base_url: String,
    tx: mpsc::Sender<SocketEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let app_token = Zeroizing::new(app_token);
    let seen_envelopes: DashMap<String, Instant> = DashMap::new();
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if *shutdown.borrow() {
            break;
        }

        // Get a fresh WebSocket URL
        let ws_url_result = get_socket_mode_url(&client, &base_url, &app_token)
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

        let ws_stream = match tokio_tungstenite::connect_async(&ws_url).await {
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

        if tx.send(SocketEvent::Connected).await.is_err() {
            let _ = ws_tx.close().await;
            return;
        }

        // Each `break` yields the disconnect error (None for a clean close).
        let disconnect_error: Option<String> = loop {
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
                    break Some(e.to_string());
                }
                None => {
                    info!("Slack WebSocket closed");
                    break None;
                }
            };

            let text = match msg {
                Message::Text(t) => t,
                Message::Close(_) => {
                    info!("Slack Socket Mode closed by server");
                    break None;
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

            let envelope_type = payload["type"].as_str().unwrap_or("").to_string();

            match envelope_type.as_str() {
                "hello" => {
                    debug!("Slack Socket Mode hello received");
                    continue;
                }

                "disconnect" => {
                    let reason = payload["reason"].as_str().unwrap_or("unknown");
                    info!("Slack disconnect request: {reason}");
                    break None;
                }

                "events_api" => {
                    // Acknowledge the envelope
                    let envelope_id = payload["envelope_id"].as_str().unwrap_or("");
                    if !envelope_id.is_empty() {
                        let ack = serde_json::json!({ "envelope_id": envelope_id });
                        if let Err(e) = ws_tx
                            .send(Message::Text(serde_json::to_string(&ack).unwrap()))
                            .await
                        {
                            error!("Slack: failed to send ack: {e}");
                            break Some(format!("failed to send ack: {e}"));
                        }
                    }

                    // Dedup: Slack redelivers the same event on the new
                    // connection during the rotation overlap. Ack on both,
                    // but only forward to the consumer once.
                    if is_duplicate_envelope(&seen_envelopes, envelope_id) {
                        debug!("Slack: skipping duplicate envelope_id {envelope_id}");
                        continue;
                    }
                }

                _ => {
                    debug!("Slack envelope type: {envelope_type}");
                }
            }

            let event = SocketEvent::Envelope {
                envelope_type,
                payload,
            };
            if tx.send(event).await.is_err() {
                let _ = ws_tx.close().await;
                return;
            }
        };

        if tx
            .send(SocketEvent::Disconnected {
                error: disconnect_error,
            })
            .await
            .is_err()
        {
            return;
        }

        if *shutdown.borrow() {
            break;
        }

        warn!("Slack: reconnecting in {backoff:?}");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }

    info!("Slack Socket Mode loop stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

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
