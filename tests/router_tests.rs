use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use nika::config::{Config, ModelTarget, ProviderConfig};
use nika::proxy::router;
use nika::state::AppState;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;

#[derive(Clone)]
struct FakeRule {
    status: StatusCode,
    body: String,
    retry_after: Option<String>,
    delay_ms: u64,
    stream_chunks: Vec<String>,
}

#[derive(Default)]
struct FakeState {
    calls: Mutex<Vec<(String, String)>>,
    rules: Mutex<BTreeMap<String, Vec<FakeRule>>>,
}

async fn fake_chat(
    State(state): State<Arc<FakeState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    state
        .calls
        .lock()
        .unwrap()
        .push((auth.clone(), model.clone()));

    let rule = {
        let mut rules = state.rules.lock().unwrap();
        if let Some(queue) = rules.get_mut(&auth) {
            if !queue.is_empty() {
                queue.remove(0)
            } else {
                FakeRule {
                    status: StatusCode::OK,
                    body: json!({"id":"ok","choices":[{"message":{"role":"assistant","content":"hi"}}]}).to_string(),
                    retry_after: None,
                    delay_ms: 0,
                    stream_chunks: vec![],
                }
            }
        } else {
            FakeRule {
                status: StatusCode::OK,
                body:
                    json!({"id":"ok","choices":[{"message":{"role":"assistant","content":"hi"}}]})
                        .to_string(),
                retry_after: None,
                delay_ms: 0,
                stream_chunks: vec![],
            }
        }
    };

    if rule.delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(rule.delay_ms)).await;
    }

    if !rule.stream_chunks.is_empty() && rule.status.is_success() {
        let combined = rule.stream_chunks.join("");
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from(combined))
            .unwrap();
    }

    let mut builder = Response::builder()
        .status(rule.status)
        .header("content-type", "application/json");
    if let Some(ra) = rule.retry_after {
        builder = builder.header("retry-after", ra);
    }
    builder.body(Body::from(rule.body)).unwrap()
}

async fn spawn_fake() -> (String, Arc<FakeState>) {
    let state = Arc::new(FakeState::default());
    let app = Router::new()
        .route("/v1/chat/completions", post(fake_chat))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{}/v1", addr), state)
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_key_file(keys: &[&str]) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("nika_test_keys_{}_{}.txt", id, nanos));
    fs::write(&path, keys.join("\n")).unwrap();
    path
}

async fn spawn_nika(config: Config) -> String {
    let state = Arc::new(AppState::new(config).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    format!("http://{}", addr)
}

fn rule(status: StatusCode, body: &str) -> FakeRule {
    FakeRule {
        status,
        body: body.to_string(),
        retry_after: None,
        delay_ms: 0,
        stream_chunks: vec![],
    }
}

#[tokio::test]
async fn models_returns_only_mapped_names() {
    let (u1, _) = spawn_fake().await;
    let kf = temp_key_file(&["secret-one"]);
    let mut models = BTreeMap::new();
    models.insert(
        "uncensored-fast".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "upstream-a".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let resp: Value = reqwest::get(format!("{}/v1/models", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = resp["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["uncensored-fast"]);
}

#[tokio::test]
async fn rate_limit_429_and_402_pause_and_rotate_and_429_when_all_paused() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![rule(StatusCode::TOO_MANY_REQUESTS, r#"{"error":"rate"}"#)],
    );
    f1.rules.lock().unwrap().insert(
        "Bearer k2".to_string(),
        vec![rule(StatusCode::PAYMENT_REQUIRED, r#"{"error":"quota"}"#)],
    );
    let kf = temp_key_file(&["k1", "k2"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers().contains_key("retry-after"));
    let body: Value = r.json().await.unwrap();
    assert!(body["error"]["next_reset_unix"].as_u64().is_some());

    let status_text = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!status_text.contains("k1"));
    assert!(!status_text.contains("k2"));
    assert!(status_text.contains("paused"));
}

#[tokio::test]
async fn bad_key_401_disables_and_rotates() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer bad-key".to_string(),
        vec![rule(StatusCode::UNAUTHORIZED, r#"{"error":"invalid"}"#)],
    );
    let kf = temp_key_file(&["bad-key", "good-key"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let st: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["providers"][0]["keys"][0]["status"], "disabled");
    assert_eq!(st["providers"][0]["keys"][1]["status"], "current-active");
}

#[tokio::test]
async fn forbidden_403_rotates_only_on_key_or_quota() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![rule(StatusCode::FORBIDDEN, r#"{"error":"quota exceeded"}"#)],
    );
    f1.rules.lock().unwrap().insert(
        "Bearer k2".to_string(),
        vec![rule(StatusCode::FORBIDDEN, r#"{"error":"model blocked"}"#)],
    );
    let kf = temp_key_file(&["k1", "k2", "k3"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let calls = f1.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
}

#[tokio::test]
async fn bad_request_400_does_not_rotate() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![rule(StatusCode::BAD_REQUEST, r#"{"error":"bad param"}"#)],
    );
    let kf = temp_key_file(&["k1", "k2"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(f1.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn timeout_and_5xx_fall_back_to_next_site_without_pausing_key() {
    let (u1, f1) = spawn_fake().await;
    let (u2, f2) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![FakeRule {
            status: StatusCode::OK,
            body: "{}".to_string(),
            retry_after: None,
            delay_ms: 2500,
            stream_chunks: vec![],
        }],
    );
    let kf1 = temp_key_file(&["k1"]);
    let kf2 = temp_key_file(&["k2"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![
            ModelTarget {
                provider: "p1".to_string(),
                model_id: "up-1".to_string(),
            },
            ModelTarget {
                provider: "p2".to_string(),
                model_id: "up-2".to_string(),
            },
        ],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 1,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![
            ProviderConfig {
                name: "p1".to_string(),
                base_url: u1,
                key_file: kf1.to_string_lossy().to_string(),
                allow_multi_key: false,
                daily_token_limit: None,
            },
            ProviderConfig {
                name: "p2".to_string(),
                base_url: u2,
                key_file: kf2.to_string_lossy().to_string(),
                allow_multi_key: false,
                daily_token_limit: None,
            },
        ],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(f2.calls.lock().unwrap().len(), 1);

    let st: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["providers"][0]["keys"][0]["status"], "current-active");
}

#[tokio::test]
async fn streaming_rotates_before_first_byte() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![rule(StatusCode::TOO_MANY_REQUESTS, r#"{"error":"limit"}"#)],
    );
    f1.rules.lock().unwrap().insert(
        "Bearer k2".to_string(),
        vec![FakeRule {
            status: StatusCode::OK,
            body: String::new(),
            retry_after: None,
            delay_ms: 0,
            stream_chunks: vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n".to_string(),
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":12,\"total_tokens\":42}}\n\n".to_string(),
                "data: [DONE]\n\n".to_string(),
            ],
        }],
    );
    let kf = temp_key_file(&["k1", "k2"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let text = r.text().await.unwrap();
    assert!(text.contains("data: [DONE]"));
    let st: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["providers"][0]["keys"][1]["total_tokens"], 42);
}

#[tokio::test]
async fn disallow_multi_key_skips_second_key_on_same_site() {
    let (u1, f1) = spawn_fake().await;
    let (u2, f2) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer s1k1".to_string(),
        vec![rule(StatusCode::TOO_MANY_REQUESTS, r#"{"error":"limit"}"#)],
    );
    let kf1 = temp_key_file(&["s1k1", "s1k2"]);
    let kf2 = temp_key_file(&["s2k1"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![
            ModelTarget {
                provider: "p1".to_string(),
                model_id: "up-1".to_string(),
            },
            ModelTarget {
                provider: "p2".to_string(),
                model_id: "up-2".to_string(),
            },
        ],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![
            ProviderConfig {
                name: "p1".to_string(),
                base_url: u1,
                key_file: kf1.to_string_lossy().to_string(),
                allow_multi_key: false,
                daily_token_limit: None,
            },
            ProviderConfig {
                name: "p2".to_string(),
                base_url: u2,
                key_file: kf2.to_string_lossy().to_string(),
                allow_multi_key: false,
                daily_token_limit: None,
            },
        ],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(f1.calls.lock().unwrap().len(), 1);
    assert_eq!(f2.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn status_tracks_usage_and_reload_loads_new_keys() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![FakeRule {
            status: StatusCode::OK,
            body: json!({
                "id": "ok",
                "choices": [{"message": {"role": "assistant", "content": "hi"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            })
            .to_string(),
            retry_after: None,
            delay_ms: 0,
            stream_chunks: vec![],
        }],
    );
    let kf = temp_key_file(&["k1"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let st: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["providers"][0]["keys"][0]["requests"], 1);
    assert_eq!(st["providers"][0]["keys"][0]["successes"], 1);
    assert_eq!(st["providers"][0]["keys"][0]["total_tokens"], 15);

    fs::write(&kf, "k1\nk2\n").unwrap();
    let rel = client
        .post(format!("{}/reload", nika_url))
        .send()
        .await
        .unwrap();
    assert_eq!(rel.status(), StatusCode::OK);

    let st2: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st2["providers"][0]["keys"].as_array().unwrap().len(), 2);
    assert_eq!(st2["providers"][0]["keys"][1]["requests"], 0);
}

#[tokio::test]
async fn clamps_assistant_tool_calls_to_128_and_drops_orphaned_tool_results() {
    let (u1, f1) = spawn_fake().await;
    let kf = temp_key_file(&["k1"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;

    let mut tool_calls = Vec::new();
    let mut messages = Vec::new();
    for i in 0..130 {
        tool_calls.push(json!({"id": format!("call_{}", i), "type": "function"}));
    }
    messages.push(json!({"role": "assistant", "tool_calls": tool_calls}));
    for i in 0..130 {
        messages
            .push(json!({"role": "tool", "tool_call_id": format!("call_{}", i), "content": "ok"}));
    }

    let r = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model": "m", "messages": messages}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(f1.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn persists_usage_and_status_across_restarts() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![rule(StatusCode::TOO_MANY_REQUESTS, r#"{"error":"limit"}"#)],
    );
    f1.rules.lock().unwrap().insert(
        "Bearer k2".to_string(),
        vec![FakeRule {
            status: StatusCode::OK,
            body: json!({
                "id": "ok",
                "choices": [{"message": {"role": "assistant", "content": "hi"}}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30}
            })
            .to_string(),
            retry_after: None,
            delay_ms: 0,
            stream_chunks: vec![],
        }],
    );

    let kf = temp_key_file(&["k1", "k2"]);
    let state_path = kf.with_extension("state.json");
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 60,
        state_file: Some(state_path.to_string_lossy().to_string()),
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: Some(1000),
        }],
        models,
    };

    let nika_url = spawn_nika(cfg.clone()).await;
    let r = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // Simulate a server restart with a fresh AppState reading the same state_file.
    let nika_url_2 = spawn_nika(cfg).await;
    let st: Value = reqwest::get(format!("{}/status", nika_url_2))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(st["providers"][0]["keys"][0]["status"], "paused");
    assert_eq!(st["providers"][0]["keys"][0]["errors"], 1);
    assert_eq!(st["providers"][0]["keys"][1]["status"], "current-active");
    assert_eq!(st["providers"][0]["keys"][1]["successes"], 1);
    assert_eq!(st["providers"][0]["keys"][1]["total_tokens"], 30);

    let _ = fs::remove_file(state_path);
}

#[tokio::test]
async fn expired_pause_and_rate_window_clear_stale_rate_limits() {
    let state = Arc::new(FakeState::default());
    let st_clone = state.clone();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                let s = st_clone.clone();
                async move {
                    let _ = (headers, payload);
                    let calls = {
                        let mut c = s.calls.lock().unwrap();
                        c.push(("k1".into(), "m".into()));
                        c.len()
                    };
                    if calls == 1 {
                        Response::builder()
                            .status(StatusCode::TOO_MANY_REQUESTS)
                            .header("retry-after", "1")
                            .header("x-ratelimit-limit", "1500000")
                            .header("x-ratelimit-remaining", "0")
                            .body(Body::from(r#"{"error":"daily quota"}"#))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Body::from(r#"{"id":"ok","choices":[{"message":{"role":"assistant","content":"hi"}}]}"#))
                            .unwrap()
                    }
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let u1 = format!("http://{}/v1", addr);

    let kf = temp_key_file(&["k1"]);
    let state_path = kf.with_extension("exp.state.json");
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: Some(state_path.to_string_lossy().to_string()),
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let r = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);

    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let st: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["providers"][0]["keys"][0]["status"], "current-active");
    assert!(st["providers"][0]["keys"][0].get("rate_limit").is_none());
    assert!(st["providers"][0]["keys"][0]
        .get("rate_remaining")
        .is_none());
    let _ = fs::remove_file(state_path);
}

#[tokio::test]
async fn cancelled_client_request_updates_errors_and_in_flight() {
    let (u1, f1) = spawn_fake().await;
    f1.rules.lock().unwrap().insert(
        "Bearer k1".to_string(),
        vec![FakeRule {
            status: StatusCode::OK,
            body: "{}".to_string(),
            retry_after: None,
            delay_ms: 2000,
            stream_chunks: vec![],
        }],
    );
    let kf = temp_key_file(&["k1"]);
    let mut models = BTreeMap::new();
    models.insert(
        "m".to_string(),
        vec![ModelTarget {
            provider: "p1".to_string(),
            model_id: "up-m".to_string(),
        }],
    );
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![ProviderConfig {
            name: "p1".to_string(),
            base_url: u1,
            key_file: kf.to_string_lossy().to_string(),
            allow_multi_key: true,
            daily_token_limit: None,
        }],
        models,
    };
    let nika_url = spawn_nika(cfg).await;
    let _ = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(100))
        .build()
        .unwrap()
        .post(format!("{}/v1/chat/completions", nika_url))
        .json(&json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await;

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let st: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let k = &st["providers"][0]["keys"][0];
    assert_eq!(k["requests"], 1);
    assert_eq!(k["successes"], 0);
    assert_eq!(k["errors"], 1);
    assert_eq!(k["in_flight"], 0);
}

#[tokio::test]
async fn status_reports_live_quota_and_quota_check_errors() {
    let app_ok = Router::new().route(
        "/v1/usage",
        get(|| async {
            Json(json!({"quota": {"daily_tokens_used": 181, "daily_tokens_limit": 1000000}}))
        }),
    );
    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a1 = l1.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l1, app_ok).await.unwrap() });

    let app_err = Router::new().route(
        "/v1/usage",
        get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
    );
    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a2 = l2.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l2, app_err).await.unwrap() });

    let kf1 = temp_key_file(&["k1"]);
    let kf2 = temp_key_file(&["k2"]);
    let cfg = Config {
        listen_addr: "127.0.0.1:0".to_string(),
        timeout_secs: 5,
        default_cooldown_secs: 30,
        state_file: None,
        providers: vec![
            ProviderConfig {
                name: "p-ok".to_string(),
                base_url: format!("http://{}/v1", a1),
                key_file: kf1.to_string_lossy().to_string(),
                allow_multi_key: true,
                daily_token_limit: Some(1_000_000),
            },
            ProviderConfig {
                name: "p-err".to_string(),
                base_url: format!("http://{}/v1", a2),
                key_file: kf2.to_string_lossy().to_string(),
                allow_multi_key: true,
                daily_token_limit: None,
            },
        ],
        models: BTreeMap::new(),
    };
    let nika_url = spawn_nika(cfg).await;
    let st: Value = reqwest::get(format!("{}/status", nika_url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["providers"][0]["keys"][0]["daily_quota_used"], 181);
    assert!(st["providers"][0]["keys"][0]
        .get("quota_check_error")
        .is_none());
    assert_eq!(
        st["providers"][1]["keys"][0]["quota_check_error"],
        "usage http 500"
    );
}
