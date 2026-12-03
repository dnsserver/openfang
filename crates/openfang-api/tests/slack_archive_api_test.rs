//! HTTP integration tests for the Slack archive endpoints.
//!
//! Boots a real kernel with the default (disabled) Slack archive config, serves
//! the three archive routes on a random port and hits them with reqwest.
//!
//! Run: cargo test -p openfang-api --test slack_archive_api_test

use axum::Router;
use openfang_api::routes::{self, AppState};
use openfang_kernel::slack_archive::SlackArchive;
use openfang_kernel::OpenFangKernel;
use openfang_memory::slack_archive::SlackArchiveStore;
use openfang_types::config::{DefaultModelConfig, KernelConfig};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

struct TestServer {
    base_url: String,
    state: Arc<AppState>,
    tmp: tempfile::TempDir,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.state.kernel.shutdown();
    }
}

async fn start_test_server() -> TestServer {
    let tmp = tempfile::tempdir().expect("Failed to create temp dir");

    let config = KernelConfig {
        home_dir: tmp.path().to_path_buf(),
        data_dir: tmp.path().join("data"),
        default_model: DefaultModelConfig {
            provider: "ollama".to_string(),
            model: "test-model".to_string(),
            api_key_env: "OLLAMA_API_KEY".to_string(),
            base_url: None,
            subprocess_timeout_secs: None,
        },
        ..KernelConfig::default()
    };

    let kernel = OpenFangKernel::boot_with_config(config).expect("Kernel should boot");
    let kernel = Arc::new(kernel);
    kernel.set_self_handle();

    let state = Arc::new(AppState {
        kernel,
        started_at: Instant::now(),
        peer_registry: None,
        bridge_manager: tokio::sync::Mutex::new(None),
        channels_config: tokio::sync::RwLock::new(Default::default()),
        shutdown_notify: Arc::new(tokio::sync::Notify::new()),
        clawhub_cache: dashmap::DashMap::new(),
        provider_probe_cache: openfang_runtime::provider_health::ProbeCache::new(),
        budget_config: Arc::new(tokio::sync::RwLock::new(Default::default())),
    });

    let app = Router::new()
        .route(
            "/api/slack-archive/status",
            axum::routing::get(routes::slack_archive_status),
        )
        .route(
            "/api/slack-archive/summaries",
            axum::routing::get(routes::slack_archive_summaries),
        )
        .route(
            "/api/slack-archive/summaries/{id}",
            axum::routing::get(routes::slack_archive_summary),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind test server");
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    TestServer {
        base_url: format!("http://{addr}"),
        state,
        tmp,
    }
}

async fn get(server: &TestServer, path: &str) -> (u16, serde_json::Value) {
    let resp = reqwest::get(format!("{}{}", server.base_url, path))
        .await
        .expect("request failed");
    let status = resp.status().as_u16();
    let body: serde_json::Value = resp.json().await.expect("body is not JSON");
    (status, body)
}

const STATUS_FIELDS: &[&str] = &[
    "enabled",
    "running",
    "connected",
    "last_event_at",
    "conversations",
    "messages",
    "users",
    "summaries",
    "backfill",
    "last_error",
];

fn assert_status_shape(body: &serde_json::Value) {
    let obj = body.as_object().expect("status is an object");
    for field in STATUS_FIELDS {
        assert!(obj.contains_key(*field), "missing field {field}: {body}");
    }
    assert!(body["backfill"]["done"].is_u64(), "backfill.done: {body}");
    assert!(body["backfill"]["total"].is_u64(), "backfill.total: {body}");
}

// ---------------------------------------------------------------------------
// Disabled archive (default config)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn disabled_status_has_every_field_and_enabled_false() {
    let server = start_test_server().await;
    let (status, body) = get(&server, "/api/slack-archive/status").await;
    assert_eq!(status, 200, "{body}");
    assert_status_shape(&body);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["running"], false);
    assert_eq!(body["connected"], false);
    assert!(body["last_event_at"].is_null());
    assert_eq!(body["conversations"], 0);
    assert_eq!(body["messages"], 0);
    assert_eq!(body["users"], 0);
    assert_eq!(body["summaries"], 0);
    assert_eq!(body["backfill"]["done"], 0);
    assert_eq!(body["backfill"]["total"], 0);
    assert!(body["last_error"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_summaries_is_empty_list() {
    let server = start_test_server().await;
    let (status, body) = get(&server, "/api/slack-archive/summaries").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, serde_json::json!({"summaries": []}));
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_summary_by_id_is_404_json_error() {
    let server = start_test_server().await;
    let (status, body) = get(&server, "/api/slack-archive/summaries/1").await;
    assert_eq!(status, 404, "{body}");
    assert!(body["error"].is_string(), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn non_numeric_summary_id_is_400() {
    let server = start_test_server().await;
    let (status, body) = get(&server, "/api/slack-archive/summaries/abc").await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].is_string(), "{body}");
}

// ---------------------------------------------------------------------------
// Archive set on the handle with a seeded in-memory store
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn seeded_archive_lists_and_gets_summaries() {
    let server = start_test_server().await;

    let store = SlackArchiveStore::open_in_memory(HashSet::new()).expect("store");
    let first = store
        .save_summary("2026-11-01", "2026-11-01", "# Day one\nBody one")
        .expect("save 1");
    let second = store
        .save_summary("2026-11-02", "2026-11-02", "# Day two\nBody two")
        .expect("save 2");
    let archive = SlackArchive::new(Arc::new(store), None, server.tmp.path());
    server.state.kernel.slack_archive.set(Arc::new(archive));

    // Status: report what it shows when the handle was created disabled.
    let (status, body) = get(&server, "/api/slack-archive/status").await;
    assert_eq!(status, 200, "{body}");
    assert_status_shape(&body);
    println!("SEEDED STATUS: {body}");
    assert_eq!(body["summaries"], 2, "{body}");

    // List: both summaries, no markdown.
    let (status, body) = get(&server, "/api/slack-archive/summaries").await;
    assert_eq!(status, 200, "{body}");
    let list = body["summaries"].as_array().expect("summaries array");
    assert_eq!(list.len(), 2, "{body}");
    for item in list {
        let obj = item.as_object().unwrap();
        assert!(!obj.contains_key("markdown"), "markdown leaked: {item}");
        for key in ["id", "window_start", "window_end", "created_at"] {
            assert!(obj.contains_key(key), "missing {key}: {item}");
        }
    }
    let ids: HashSet<i64> = list.iter().map(|s| s["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, HashSet::from([first.id, second.id]));

    // Get: full summary with markdown.
    let (status, body) = get(
        &server,
        &format!("/api/slack-archive/summaries/{}", second.id),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["id"], second.id);
    assert_eq!(body["window_start"], "2026-11-02");
    assert_eq!(body["window_end"], "2026-11-02");
    assert_eq!(body["markdown"], "# Day two\nBody two");
    assert!(body["created_at"].is_string());

    // Unknown id: 404 with JSON error.
    let (status, body) = get(&server, "/api/slack-archive/summaries/9999").await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], "Summary not found");
}
