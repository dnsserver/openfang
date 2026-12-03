//! Token-agnostic Slack Web API client.
//!
//! [`SlackWebClient`] wraps the handful of Web API methods OpenFang needs:
//! listing the token owner's conversations, reading history and thread
//! replies, looking up users and permalinks, and posting to the token
//! owner's own self-DM. It handles cursor pagination, `Retry-After` on HTTP
//! 429 and Slack `ok: false` error codes, and returns typed errors.
//!
//! The client works with any token (bot or user); it never posts to an
//! arbitrary conversation, only to the token owner's self-DM.
//!
//! The display-name helpers shared with the Socket Mode bot adapter also
//! live here, so there is one fallback chain for Slack user names.

use crate::types::split_message;
use dashmap::DashMap;
use openfang_types::slack_archive::ArchiveUser;
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;
use tracing::{debug, warn};
use zeroize::Zeroizing;

/// Default Slack Web API base URL.
const SLACK_API_BASE: &str = "https://slack.com/api";
/// Maximum characters per posted message chunk (same as the bot adapter).
const SLACK_MSG_LIMIT: usize = 3000;
/// Page size requested from paginated methods.
const PAGE_LIMIT: &str = "200";
/// How many times a rate-limited (HTTP 429) call is retried.
const MAX_RATE_LIMIT_RETRIES: u32 = 5;
/// Wait used when a 429 response has no usable `Retry-After` header.
const DEFAULT_RETRY_AFTER_SECS: u64 = 1;
/// Upper bound on a single `Retry-After` wait.
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// Error returned by [`SlackWebClient`] methods.
#[derive(Debug)]
pub enum SlackApiError {
    /// Still rate limited (HTTP 429) after the maximum number of retries.
    RateLimited {
        /// Web API method name, e.g. `conversations.history`.
        method: String,
        /// The last `Retry-After` value (seconds, capped) Slack asked for.
        retry_after_secs: u64,
    },
    /// Slack answered `ok: false`.
    Api {
        /// Web API method name.
        method: String,
        /// Slack's `error` code, or `unknown error` if absent.
        code: String,
    },
    /// Transport failure or a non-success HTTP status.
    Http(String),
    /// The response body was not the expected JSON.
    Decode(String),
}

impl fmt::Display for SlackApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited {
                method,
                retry_after_secs,
            } => write!(
                f,
                "Slack {method} still rate limited after {MAX_RATE_LIMIT_RETRIES} retries \
                 (retry after {retry_after_secs}s)"
            ),
            Self::Api { method, code } => write!(f, "Slack {method} failed: {code}"),
            Self::Http(msg) => write!(f, "Slack HTTP error: {msg}"),
            Self::Decode(msg) => write!(f, "Slack response decode error: {msg}"),
        }
    }
}

impl std::error::Error for SlackApiError {}

/// Identity of the token owner, from `auth.test`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthInfo {
    /// User ID of the token owner (empty if Slack omitted it).
    pub user_id: String,
    /// Workspace (team) ID (empty if Slack omitted it).
    pub team_id: String,
    /// Workspace URL (empty if Slack omitted it).
    pub url: String,
}

/// Async Slack Web API client for a single token.
pub struct SlackWebClient {
    client: reqwest::Client,
    token: Zeroizing<String>,
    base_url: String,
}

impl SlackWebClient {
    /// Create a client for `token` against the public Slack API.
    pub fn new(token: String) -> Self {
        Self::with_base_url(token, SLACK_API_BASE.to_string())
    }

    /// Create a client for `token` against `base_url` (e.g. a test stub).
    pub fn with_base_url(token: String, base_url: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            token: Zeroizing::new(token),
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// Call `auth.test` and return the token owner's identity.
    pub async fn auth_test(&self) -> Result<AuthInfo, SlackApiError> {
        let body = self.post_json("auth.test", &json!({})).await?;
        parse_auth_test(&body)
    }

    /// List every non-archived conversation the token owner is a member of
    /// (public and private channels, DMs and group DMs), across all pages.
    pub async fn list_conversations(&self) -> Result<Vec<Value>, SlackApiError> {
        let params = [
            ("types", "public_channel,private_channel,im,mpim"),
            ("exclude_archived", "true"),
            ("limit", PAGE_LIMIT),
        ];
        self.paginate("users.conversations", &params, "channels")
            .await
    }

    /// Read a conversation's history, optionally only messages after
    /// `oldest` (a Slack `ts`), across all pages.
    pub async fn history(
        &self,
        channel: &str,
        oldest: Option<&str>,
    ) -> Result<Vec<Value>, SlackApiError> {
        let mut params = vec![("channel", channel), ("limit", PAGE_LIMIT)];
        if let Some(oldest) = oldest {
            params.push(("oldest", oldest));
        }
        self.paginate("conversations.history", &params, "messages")
            .await
    }

    /// Read the replies of the thread rooted at `thread_ts`, optionally only
    /// those after `oldest`, across all pages.
    pub async fn replies(
        &self,
        channel: &str,
        thread_ts: &str,
        oldest: Option<&str>,
    ) -> Result<Vec<Value>, SlackApiError> {
        let mut params = vec![
            ("channel", channel),
            ("ts", thread_ts),
            ("limit", PAGE_LIMIT),
        ];
        if let Some(oldest) = oldest {
            params.push(("oldest", oldest));
        }
        self.paginate("conversations.replies", &params, "messages")
            .await
    }

    /// List every user in the workspace, across all pages.
    pub async fn users_list(&self) -> Result<Vec<ArchiveUser>, SlackApiError> {
        let members = self
            .paginate("users.list", &[("limit", PAGE_LIMIT)], "members")
            .await?;
        Ok(members.iter().map(|m| archive_user(m, "")).collect())
    }

    /// Look up a single user by ID.
    pub async fn user_info(&self, id: &str) -> Result<ArchiveUser, SlackApiError> {
        let body = self.get("users.info", &[("user", id)]).await?;
        Ok(archive_user(&body["user"], id))
    }

    /// Get the permalink of the message `ts` in `channel`.
    pub async fn permalink(&self, channel: &str, ts: &str) -> Result<String, SlackApiError> {
        let body = self
            .get(
                "chat.getPermalink",
                &[("channel", channel), ("message_ts", ts)],
            )
            .await?;
        Ok(body["permalink"].as_str().unwrap_or_default().to_string())
    }

    /// Post `text` to the token owner's own self-DM, split into chunks of at
    /// most 3000 characters.
    pub async fn post_to_self_dm(&self, text: &str) -> Result<(), SlackApiError> {
        let auth = self.auth_test().await?;
        let opened = self
            .post_json("conversations.open", &json!({ "users": auth.user_id }))
            .await?;
        let channel = opened["channel"]["id"].as_str().unwrap_or_default();
        for chunk in split_message(text, SLACK_MSG_LIMIT) {
            self.post_message(channel, chunk).await?;
        }
        Ok(())
    }

    /// Post one message to `channel`. Private on purpose: the only public
    /// posting path is [`SlackWebClient::post_to_self_dm`].
    async fn post_message(&self, channel: &str, text: &str) -> Result<(), SlackApiError> {
        self.post_json(
            "chat.postMessage",
            &json!({ "channel": channel, "text": text }),
        )
        .await?;
        Ok(())
    }

    /// Call a paginated read method and collect `items_key` from every page.
    async fn paginate(
        &self,
        method: &str,
        params: &[(&str, &str)],
        items_key: &str,
    ) -> Result<Vec<Value>, SlackApiError> {
        let mut items = Vec::new();
        let mut cursor = String::new();
        loop {
            let mut page_params = params.to_vec();
            if !cursor.is_empty() {
                page_params.push(("cursor", cursor.as_str()));
            }
            let body = self.get(method, &page_params).await?;
            if let Some(page) = body[items_key].as_array() {
                items.extend(page.iter().cloned());
            }
            cursor = body["response_metadata"]["next_cursor"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if cursor.is_empty() {
                return Ok(items);
            }
        }
    }

    /// Call a read method with GET and query parameters.
    async fn get(&self, method: &str, params: &[(&str, &str)]) -> Result<Value, SlackApiError> {
        let url = format!("{}/{method}", self.base_url);
        self.call(method, || self.client.get(&url).query(params))
            .await
    }

    /// Call a write method with a POST JSON body.
    async fn post_json(&self, method: &str, body: &Value) -> Result<Value, SlackApiError> {
        let url = format!("{}/{method}", self.base_url);
        self.call(method, || self.client.post(&url).json(body))
            .await
    }

    /// Send the request built by `build` with the bearer token, retrying on
    /// HTTP 429, and return the body of an `ok: true` response.
    async fn call(
        &self,
        method: &str,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<Value, SlackApiError> {
        let mut retries = 0;
        loop {
            let resp = build()
                .bearer_auth(self.token.as_str())
                .send()
                .await
                .map_err(|e| SlackApiError::Http(format!("{method}: {e}")))?;

            let status = resp.status();
            if status.as_u16() == 429 {
                let retry_after_secs = retry_after_secs(&resp);
                if retries >= MAX_RATE_LIMIT_RETRIES {
                    return Err(SlackApiError::RateLimited {
                        method: method.to_string(),
                        retry_after_secs,
                    });
                }
                retries += 1;
                debug!(
                    method,
                    retry_after_secs, retries, "Slack rate limited, retrying"
                );
                tokio::time::sleep(Duration::from_secs(retry_after_secs)).await;
                continue;
            }
            if !status.is_success() {
                return Err(SlackApiError::Http(format!("{method}: HTTP {status}")));
            }

            let body: Value = resp
                .json()
                .await
                .map_err(|e| SlackApiError::Decode(format!("{method}: {e}")))?;
            if body["ok"].as_bool() != Some(true) {
                return Err(SlackApiError::Api {
                    method: method.to_string(),
                    code: body["error"]
                        .as_str()
                        .unwrap_or("unknown error")
                        .to_string(),
                });
            }
            return Ok(body);
        }
    }
}

/// Validate an `auth.test` response body: `ok: true` gives the token
/// owner's identity (missing fields become empty strings); otherwise
/// `Api { method: "auth.test", code }`.
pub fn parse_auth_test(body: &Value) -> Result<AuthInfo, SlackApiError> {
    if body["ok"].as_bool() != Some(true) {
        return Err(SlackApiError::Api {
            method: "auth.test".to_string(),
            code: body["error"]
                .as_str()
                .unwrap_or("unknown error")
                .to_string(),
        });
    }
    let field = |key: &str| body[key].as_str().unwrap_or_default().to_string();
    Ok(AuthInfo {
        user_id: field("user_id"),
        team_id: field("team_id"),
        url: field("url"),
    })
}

/// Seconds to wait from a 429 response's `Retry-After` header: default 1s
/// if absent or unparseable, capped at 60s.
fn retry_after_secs(resp: &reqwest::Response) -> u64 {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_RETRY_AFTER_SECS)
        .min(MAX_RETRY_AFTER_SECS)
}

/// Map a Slack user object to an [`ArchiveUser`]. `fallback_id` is used when
/// the object has no `id`.
fn archive_user(user: &Value, fallback_id: &str) -> ArchiveUser {
    let id = user["id"].as_str().unwrap_or(fallback_id);
    ArchiveUser {
        id: id.to_string(),
        handle: user["name"].as_str().unwrap_or_default().to_string(),
        display_name: user_display_name(user, id),
        is_bot: user["is_bot"].as_bool().unwrap_or(false),
    }
}

/// The one display-name fallback chain for a Slack user object:
/// `profile.display_name` (if non-empty) -> `real_name` -> `name` -> `user_id`.
fn user_display_name(user: &Value, user_id: &str) -> String {
    user["profile"]["display_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| user["real_name"].as_str())
        .or_else(|| user["name"].as_str())
        .unwrap_or(user_id)
        .to_string()
}

/// Resolve a Slack user ID to a display name via `users.info`, caching the
/// result.
///
/// Falls back to the raw ID on any failure (missing `users:read` scope,
/// network error, deactivated/deleted user) so a lookup failure never blocks
/// message delivery — it just means the agent sees "U0123456" instead of a
/// name for that message. Failures are not cached and not retried.
///
/// A Slack profile's `display_name` is often an empty string (many users
/// never set one), so this falls back to `real_name`, then the bot-facing
/// `name`, before giving up and returning the raw ID.
pub async fn resolve_display_name(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &str,
    cache: &DashMap<String, String>,
    user_id: &str,
) -> String {
    if let Some(name) = cache.get(user_id) {
        return name.clone();
    }

    let resp = match client
        .get(format!("{base_url}/users.info"))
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

    let body: Value = match resp.json().await {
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
pub fn extract_display_name(body: &Value, user_id: &str) -> String {
    user_display_name(&body["user"], user_id)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let name = resolve_display_name(
            &client,
            "http://invalid.invalid",
            "xoxb-fake",
            &cache,
            "U123",
        )
        .await;
        assert_eq!(name, "Denis Babani");
    }

    // -----------------------------------------------------------------------
    // Stub Slack Web API server (pattern from telegram.rs): scripted
    // (status, Retry-After, body) responses, a hit counter, and a record of
    // every request's method, path, query and body.
    // -----------------------------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    type Scripted = (u16, Option<&'static str>, String);

    #[derive(Debug, Clone)]
    struct Recorded {
        http_method: String,
        path: String,
        query: Vec<(String, String)>,
        body: String,
        auth: String,
    }

    impl Recorded {
        fn param(&self, key: &str) -> Option<&str> {
            self.query
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        }

        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }
    }

    struct StubServer {
        hits: AtomicUsize,
        responses: std::sync::Mutex<Vec<Scripted>>,
        requests: std::sync::Mutex<Vec<Recorded>>,
    }

    impl StubServer {
        fn new(responses: Vec<Scripted>) -> Arc<Self> {
            Arc::new(Self {
                hits: AtomicUsize::new(0),
                responses: std::sync::Mutex::new(responses),
                requests: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn hit_count(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        fn requests(&self) -> Vec<Recorded> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn ok(body: Value) -> Scripted {
        (200, None, body.to_string())
    }

    async fn spawn_stub_server(stub: Arc<StubServer>) -> String {
        use axum::{
            body::Body,
            extract::Request,
            http::{Response, StatusCode},
            routing::any,
            Router,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stub_for_handler = stub.clone();
        let app = Router::new().fallback(any(move |req: Request| {
            let stub = stub_for_handler.clone();
            async move {
                let http_method = req.method().to_string();
                let path = req.uri().path().to_string();
                let query: Vec<(String, String)> = req
                    .uri()
                    .query()
                    .map(|q| {
                        url::form_urlencoded::parse(q.as_bytes())
                            .into_owned()
                            .collect()
                    })
                    .unwrap_or_default();
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                stub.requests.lock().unwrap().push(Recorded {
                    http_method,
                    path,
                    query,
                    body: String::from_utf8_lossy(&bytes).to_string(),
                    auth,
                });
                let i = stub.hits.fetch_add(1, Ordering::SeqCst);
                let (status, retry_after, body) = {
                    let responses = stub.responses.lock().unwrap();
                    responses
                        .get(i)
                        .cloned()
                        .unwrap_or((200, None, r#"{"ok":true}"#.to_string()))
                };
                let mut builder = Response::builder()
                    .status(StatusCode::from_u16(status).unwrap())
                    .header("content-type", "application/json");
                if let Some(ra) = retry_after {
                    builder = builder.header("retry-after", ra);
                }
                builder.body(Body::from(body)).unwrap()
            }
        }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn client(base: String) -> SlackWebClient {
        SlackWebClient::with_base_url("xoxp-test-token".to_string(), base)
    }

    fn msg(ts: &str, text: &str) -> Value {
        json!({ "type": "message", "user": "U012AB3CDE", "text": text, "ts": ts })
    }

    fn user(id: &str, handle: &str, display_name: &str, is_bot: bool) -> ArchiveUser {
        ArchiveUser {
            id: id.into(),
            handle: handle.into(),
            display_name: display_name.into(),
            is_bot,
        }
    }

    #[test]
    fn verify_new_uses_public_slack_base() {
        let c = SlackWebClient::new("xoxp-1".to_string());
        assert_eq!(c.base_url, "https://slack.com/api");
    }

    #[tokio::test]
    async fn verify_auth_test_returns_identity() {
        let stub = StubServer::new(vec![ok(json!({
            "ok": true,
            "url": "https://acme.slack.com/",
            "team": "Acme",
            "user": "denis",
            "team_id": "T12345",
            "user_id": "U67890"
        }))]);
        let base = spawn_stub_server(stub.clone()).await;
        let info = client(base).auth_test().await.unwrap();
        assert_eq!(
            info,
            AuthInfo {
                user_id: "U67890".into(),
                team_id: "T12345".into(),
                url: "https://acme.slack.com/".into()
            }
        );
        let reqs = stub.requests();
        assert_eq!(reqs[0].path, "/auth.test");
        assert_eq!(reqs[0].auth, "Bearer xoxp-test-token");
    }

    #[tokio::test]
    async fn verify_history_follows_three_cursors() {
        let stub = StubServer::new(vec![
            ok(json!({
                "ok": true,
                "messages": [msg("1700000003.000100", "c"), msg("1700000002.000100", "b")],
                "has_more": true,
                "response_metadata": { "next_cursor": "bmV4dF90czoxNzAw" }
            })),
            ok(json!({
                "ok": true,
                "messages": [msg("1700000001.000100", "a")],
                "has_more": true,
                "response_metadata": { "next_cursor": "c2Vjb25kX2N1cnNvcg==" }
            })),
            ok(json!({
                "ok": true,
                "messages": [msg("1700000000.500000", "z")],
                "has_more": false,
                "response_metadata": { "next_cursor": "" }
            })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        let msgs = client(base)
            .history("C0123ABCD", Some("1699999999.000000"))
            .await
            .unwrap();
        let texts: Vec<&str> = msgs.iter().map(|m| m["text"].as_str().unwrap()).collect();
        assert_eq!(texts, vec!["c", "b", "a", "z"]);
        assert_eq!(stub.hit_count(), 3);
        let reqs = stub.requests();
        for r in &reqs {
            assert_eq!(r.path, "/conversations.history");
            assert_eq!(r.param("channel"), Some("C0123ABCD"));
            assert_eq!(r.param("oldest"), Some("1699999999.000000"));
        }
        assert_eq!(reqs[0].param("cursor"), None);
        assert_eq!(reqs[1].param("cursor"), Some("bmV4dF90czoxNzAw"));
        assert_eq!(reqs[2].param("cursor"), Some("c2Vjb25kX2N1cnNvcg=="));
    }

    #[tokio::test]
    async fn verify_history_without_oldest_omits_param() {
        let stub = StubServer::new(vec![ok(
            json!({ "ok": true, "messages": [msg("1.0", "x")] }),
        )]);
        let base = spawn_stub_server(stub.clone()).await;
        let msgs = client(base).history("C1", None).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(stub.requests()[0].param("oldest"), None);
    }

    #[tokio::test]
    async fn verify_list_conversations_paginates_with_types_and_exclude_archived() {
        let stub = StubServer::new(vec![
            ok(json!({
                "ok": true,
                "channels": [
                    { "id": "C012AB3CD", "name": "general", "is_channel": true, "is_private": false },
                    { "id": "G0AKFJBEU", "name": "secret", "is_group": true, "is_private": true }
                ],
                "response_metadata": { "next_cursor": "dGVhbTpDMDYxRkE1UEI=" }
            })),
            ok(json!({
                "ok": true,
                "channels": [
                    { "id": "D0C0F7S8Y", "is_im": true, "user": "U0BS9U4SV" },
                    { "id": "G0BMPJS0Z", "is_mpim": true, "name": "mpdm-a--b--c-1" }
                ],
                "response_metadata": { "next_cursor": "" }
            })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        let chans = client(base).list_conversations().await.unwrap();
        let ids: Vec<&str> = chans.iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            vec!["C012AB3CD", "G0AKFJBEU", "D0C0F7S8Y", "G0BMPJS0Z"]
        );
        let reqs = stub.requests();
        assert_eq!(reqs.len(), 2);
        for r in &reqs {
            assert_eq!(r.path, "/users.conversations");
            assert_eq!(
                r.param("types"),
                Some("public_channel,private_channel,im,mpim")
            );
            assert_eq!(r.param("exclude_archived"), Some("true"));
        }
        assert_eq!(reqs[0].param("cursor"), None);
        assert_eq!(reqs[1].param("cursor"), Some("dGVhbTpDMDYxRkE1UEI="));
    }

    #[tokio::test]
    async fn verify_replies_paginates_with_thread_ts() {
        let stub = StubServer::new(vec![
            ok(json!({
                "ok": true,
                "messages": [msg("1700000000.000100", "root"), msg("1700000001.000100", "r1")],
                "has_more": true,
                "response_metadata": { "next_cursor": "cmVwbHk=" }
            })),
            ok(json!({
                "ok": true,
                "messages": [msg("1700000002.000100", "r2")],
                "has_more": false
            })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        let msgs = client(base)
            .replies("C1", "1700000000.000100", Some("1700000000.500000"))
            .await
            .unwrap();
        assert_eq!(msgs.len(), 3);
        let reqs = stub.requests();
        assert_eq!(reqs[0].path, "/conversations.replies");
        assert_eq!(reqs[0].param("ts"), Some("1700000000.000100"));
        assert_eq!(reqs[0].param("oldest"), Some("1700000000.500000"));
        assert_eq!(reqs[1].param("cursor"), Some("cmVwbHk="));
    }

    #[tokio::test]
    async fn verify_users_list_paginates_and_maps_fallbacks() {
        let stub = StubServer::new(vec![
            ok(json!({
                "ok": true,
                "members": [
                    { "id": "U1", "name": "denis", "real_name": "Denis B",
                      "profile": { "display_name": "db", "real_name": "Denis B" }, "is_bot": false },
                    { "id": "U2", "name": "anna", "real_name": "Anna K",
                      "profile": { "display_name": "" }, "is_bot": false }
                ],
                "response_metadata": { "next_cursor": "dXNlcjpVMg==" }
            })),
            ok(json!({
                "ok": true,
                "members": [
                    { "id": "B3", "name": "deploybot", "profile": { "display_name": "" }, "is_bot": true },
                    { "id": "U4", "profile": {} }
                ],
                "response_metadata": { "next_cursor": "" }
            })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        let users = client(base).users_list().await.unwrap();
        let expected = vec![
            user("U1", "denis", "db", false),
            user("U2", "anna", "Anna K", false),
            user("B3", "deploybot", "deploybot", true),
            user("U4", "", "U4", false),
        ];
        assert_eq!(users, expected);
        let reqs = stub.requests();
        assert_eq!(reqs[0].path, "/users.list");
        assert_eq!(reqs[1].param("cursor"), Some("dXNlcjpVMg=="));
    }

    #[tokio::test]
    async fn verify_user_info_maps_user() {
        let stub = StubServer::new(vec![ok(json!({
            "ok": true,
            "user": {
                "id": "W012A3CDE", "team_id": "T012AB3C4", "name": "spengler",
                "real_name": "Egon Spengler", "is_bot": false,
                "profile": { "display_name": "", "real_name": "Egon Spengler" }
            }
        }))]);
        let base = spawn_stub_server(stub.clone()).await;
        let u = client(base).user_info("W012A3CDE").await.unwrap();
        assert_eq!(u, user("W012A3CDE", "spengler", "Egon Spengler", false));
        let r = &stub.requests()[0];
        assert_eq!(r.path, "/users.info");
        assert_eq!(r.param("user"), Some("W012A3CDE"));
    }

    #[tokio::test]
    async fn verify_permalink() {
        let stub = StubServer::new(vec![ok(json!({
            "ok": true,
            "channel": "C1H9RESGA",
            "permalink": "https://ghostbusters.slack.com/archives/C1H9RESGA/p135854651500008"
        }))]);
        let base = spawn_stub_server(stub.clone()).await;
        let link = client(base)
            .permalink("C1H9RESGA", "1358546515.000008")
            .await
            .unwrap();
        assert_eq!(
            link,
            "https://ghostbusters.slack.com/archives/C1H9RESGA/p135854651500008"
        );
        let r = &stub.requests()[0];
        assert_eq!(r.path, "/chat.getPermalink");
        assert_eq!(r.param("channel"), Some("C1H9RESGA"));
        assert_eq!(r.param("message_ts"), Some("1358546515.000008"));
    }

    #[tokio::test]
    async fn verify_429_with_retry_after_then_success() {
        let stub = StubServer::new(vec![
            (
                429,
                Some("1"),
                r#"{"ok":false,"error":"ratelimited"}"#.to_string(),
            ),
            ok(json!({ "ok": true, "messages": [msg("1.0", "x")] })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        let start = std::time::Instant::now();
        let msgs = client(base).history("C1", None).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(stub.hit_count(), 2);
        assert!(
            start.elapsed() >= Duration::from_millis(900),
            "should wait Retry-After"
        );
    }

    #[tokio::test]
    async fn verify_429_without_retry_after_defaults_then_success() {
        let stub = StubServer::new(vec![
            (
                429,
                None,
                r#"{"ok":false,"error":"ratelimited"}"#.to_string(),
            ),
            ok(
                json!({ "ok": true, "user_id": "U1", "team_id": "T1", "url": "https://x.slack.com/" }),
            ),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        let start = std::time::Instant::now();
        let info = client(base).auth_test().await.unwrap();
        assert_eq!(info.user_id, "U1");
        assert_eq!(stub.hit_count(), 2);
        assert!(
            start.elapsed() >= Duration::from_millis(900),
            "default wait is 1s"
        );
    }

    #[tokio::test]
    async fn verify_429_exhausts_five_retries_then_rate_limited() {
        let stub = StubServer::new(
            (0..10)
                .map(|_| {
                    (
                        429,
                        Some("0"),
                        r#"{"ok":false,"error":"ratelimited"}"#.to_string(),
                    )
                })
                .collect(),
        );
        let base = spawn_stub_server(stub.clone()).await;
        let err = client(base).history("C1", None).await.unwrap_err();
        match err {
            SlackApiError::RateLimited { method, .. } => {
                assert_eq!(method, "conversations.history")
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
        // Initial attempt + 5 retries.
        assert_eq!(stub.hit_count(), 6);
    }

    #[tokio::test]
    async fn verify_ok_false_is_api_error() {
        let stub = StubServer::new(vec![ok(
            json!({ "ok": false, "error": "channel_not_found" }),
        )]);
        let base = spawn_stub_server(stub.clone()).await;
        let err = client(base).history("CBOGUS", None).await.unwrap_err();
        match err {
            SlackApiError::Api { method, code } => {
                assert_eq!(method, "conversations.history");
                assert_eq!(code, "channel_not_found");
            }
            other => panic!("expected Api, got {other:?}"),
        }
        assert_eq!(stub.hit_count(), 1);
    }

    #[tokio::test]
    async fn verify_auth_test_invalid_auth_is_api_error() {
        let stub = StubServer::new(vec![ok(json!({ "ok": false, "error": "invalid_auth" }))]);
        let base = spawn_stub_server(stub.clone()).await;
        match client(base).auth_test().await.unwrap_err() {
            SlackApiError::Api { method, code } => {
                assert_eq!(method, "auth.test");
                assert_eq!(code, "invalid_auth");
            }
            other => panic!("expected Api, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn verify_http_500_is_http_error() {
        let stub = StubServer::new(vec![(500, None, "internal".to_string())]);
        let base = spawn_stub_server(stub.clone()).await;
        let err = client(base).users_list().await.unwrap_err();
        assert!(matches!(err, SlackApiError::Http(_)), "got {err:?}");
        assert_eq!(stub.hit_count(), 1);
    }

    #[tokio::test]
    async fn verify_bad_json_is_decode_error() {
        let stub = StubServer::new(vec![(200, None, "<html>not json</html>".to_string())]);
        let base = spawn_stub_server(stub.clone()).await;
        let err = client(base).user_info("U1").await.unwrap_err();
        assert!(matches!(err, SlackApiError::Decode(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn verify_connection_failure_is_http_error() {
        // Bind then drop to get a port nothing listens on.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let err = client(format!("http://{addr}"))
            .auth_test()
            .await
            .unwrap_err();
        assert!(matches!(err, SlackApiError::Http(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn verify_post_to_self_dm_sequence() {
        let stub = StubServer::new(vec![
            ok(
                json!({ "ok": true, "url": "https://acme.slack.com/", "team_id": "T1", "user_id": "U67890" }),
            ),
            ok(json!({ "ok": true, "channel": { "id": "D069C7QFK" } })),
            ok(json!({ "ok": true, "channel": "D069C7QFK", "ts": "1503435956.000247" })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        client(base)
            .post_to_self_dm("Daily digest: 3 threads need you")
            .await
            .unwrap();
        let reqs = stub.requests();
        let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/auth.test", "/conversations.open", "/chat.postMessage"]
        );
        assert_eq!(reqs[1].http_method, "POST");
        assert_eq!(reqs[1].json()["users"], "U67890");
        assert_eq!(reqs[2].http_method, "POST");
        assert_eq!(reqs[2].json()["channel"], "D069C7QFK");
        assert_eq!(reqs[2].json()["text"], "Daily digest: 3 threads need you");
        for r in &reqs {
            assert_eq!(r.auth, "Bearer xoxp-test-token");
        }
    }

    #[tokio::test]
    async fn verify_post_to_self_dm_chunks_long_text() {
        let stub = StubServer::new(vec![
            ok(json!({ "ok": true, "user_id": "U67890", "team_id": "T1", "url": "u" })),
            ok(json!({ "ok": true, "channel": { "id": "D069C7QFK" } })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        let text = "a".repeat(7000);
        client(base).post_to_self_dm(&text).await.unwrap();
        let reqs = stub.requests();
        let posts: Vec<&Recorded> = reqs
            .iter()
            .filter(|r| r.path == "/chat.postMessage")
            .collect();
        assert_eq!(posts.len(), 3);
        let mut joined = String::new();
        for p in &posts {
            let body = p.json();
            assert_eq!(body["channel"], "D069C7QFK");
            let t = body["text"].as_str().unwrap();
            assert!(t.chars().count() <= 3000);
            joined.push_str(t);
        }
        assert_eq!(joined, text);
    }

    #[tokio::test]
    async fn verify_post_to_self_dm_stops_on_open_failure() {
        let stub = StubServer::new(vec![
            ok(json!({ "ok": true, "user_id": "U67890", "team_id": "T1", "url": "u" })),
            ok(json!({ "ok": false, "error": "missing_scope", "needed": "im:write" })),
        ]);
        let base = spawn_stub_server(stub.clone()).await;
        match client(base).post_to_self_dm("hi").await.unwrap_err() {
            SlackApiError::Api { method, code } => {
                assert_eq!(method, "conversations.open");
                assert_eq!(code, "missing_scope");
            }
            other => panic!("expected Api, got {other:?}"),
        }
        assert_eq!(stub.hit_count(), 2);
    }

    #[tokio::test]
    async fn verify_resolve_display_name_via_stub_and_caches() {
        let stub = StubServer::new(vec![ok(json!({
            "ok": true,
            "user": { "id": "U1", "name": "denis", "real_name": "Denis B", "profile": { "display_name": "" } }
        }))]);
        let base = spawn_stub_server(stub.clone()).await;
        let cache = DashMap::new();
        let http = reqwest::Client::new();
        assert_eq!(
            resolve_display_name(&http, &base, "xoxb-1", &cache, "U1").await,
            "Denis B"
        );
        assert_eq!(
            resolve_display_name(&http, &base, "xoxb-1", &cache, "U1").await,
            "Denis B"
        );
        assert_eq!(stub.hit_count(), 1);
        assert_eq!(stub.requests()[0].auth, "Bearer xoxb-1");
    }

    #[tokio::test]
    async fn verify_resolve_display_name_failure_returns_id_uncached() {
        let stub = StubServer::new(vec![ok(json!({ "ok": false, "error": "user_not_found" }))]);
        let base = spawn_stub_server(stub.clone()).await;
        let cache = DashMap::new();
        let http = reqwest::Client::new();
        assert_eq!(
            resolve_display_name(&http, &base, "t", &cache, "U9").await,
            "U9"
        );
        assert!(cache.get("U9").is_none());
    }

    #[test]
    fn verify_parse_auth_test_missing_fields_empty_and_error_code() {
        let info = parse_auth_test(&json!({ "ok": true })).unwrap();
        assert_eq!(info.user_id, "");
        match parse_auth_test(&json!({ "ok": false })).unwrap_err() {
            SlackApiError::Api { method, code } => {
                assert_eq!(method, "auth.test");
                assert_eq!(code, "unknown error");
            }
            other => panic!("got {other:?}"),
        }
    }
}
