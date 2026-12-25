use crate::state::{now_unix, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/status", get(get_status))
        .route("/reload", post(post_reload))
        .with_state(state)
}

async fn list_models(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let data: Vec<Value> = state
        .config
        .models
        .keys()
        .map(|name| {
            json!({
                "id": name,
                "object": "model",
                "owned_by": "nika"
            })
        })
        .collect();
    Json(json!({
        "object": "list",
        "data": data
    }))
}

async fn get_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    refresh_upstream_quotas(Arc::clone(&state)).await;
    Json(state.status_snapshot())
}

async fn refresh_upstream_quotas(state: Arc<AppState>) {
    let targets: Vec<(usize, usize, String, String)> = {
        let guard = state.providers.read().expect("state lock poisoned");
        let mut out = Vec::new();
        for (p_idx, p) in guard.iter().enumerate() {
            let base = p.config.base_url.trim_end_matches('/').to_string();
            for (k_idx, k) in p.keys.iter().enumerate() {
                out.push((p_idx, k_idx, base.clone(), k.secret.clone()));
            }
        }
        out
    };

    let mut handles = Vec::with_capacity(targets.len());
    for (p_idx, k_idx, base, secret) in targets {
        let st = Arc::clone(&state);
        handles.push(tokio::spawn(async move {
            let url = format!("{}/usage", base);
            let Ok(resp) = st
                .client
                .get(&url)
                .bearer_auth(&secret)
                .timeout(std::time::Duration::from_secs(8))
                .send()
                .await
            else {
                st.record_upstream_quota_error(p_idx, k_idx, "usage check failed");
                return;
            };
            let status = resp.status();
            if status == StatusCode::NOT_FOUND
                || status == StatusCode::METHOD_NOT_ALLOWED
                || status == StatusCode::UNAUTHORIZED
            {
                st.clear_upstream_quota_error(p_idx, k_idx);
                return;
            }
            if !status.is_success() {
                st.record_upstream_quota_error(
                    p_idx,
                    k_idx,
                    &format!("usage http {}", status.as_u16()),
                );
                return;
            }
            let Ok(val) = resp.json::<Value>().await else {
                st.record_upstream_quota_error(p_idx, k_idx, "invalid usage json");
                return;
            };
            if let Some(quota) = val.get("quota") {
                let limit = quota.get("daily_tokens_limit").and_then(Value::as_u64);
                let used = quota.get("daily_tokens_used").and_then(Value::as_u64);
                if let (Some(used), Some(limit)) = (used, limit) {
                    st.record_upstream_quota(p_idx, k_idx, used, limit);
                }
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
}

async fn post_reload(State(state): State<Arc<AppState>>) -> Response {
    match state.reload_keys() {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

struct InFlightGuard {
    state: Arc<AppState>,
    p_idx: usize,
    k_idx: usize,
    active: bool,
}

impl InFlightGuard {
    fn new(state: Arc<AppState>, p_idx: usize, k_idx: usize) -> Self {
        state.record_attempt(p_idx, k_idx);
        Self {
            state,
            p_idx,
            k_idx,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.active {
            self.state.record_cancelled(self.p_idx, self.k_idx);
        }
    }
}

async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Json(mut payload): Json<Value>,
) -> Response {
    let Some(client_model) = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return json_error(StatusCode::BAD_REQUEST, "missing model field");
    };

    let Some(targets) = state.config.models.get(&client_model).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "model not found in model map");
    };

    let is_stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_stream && payload.get("stream_options").is_none() {
        payload["stream_options"] = json!({"include_usage": true});
    }
    clamp_tool_calls(&mut payload, 128);

    let mut last_status = StatusCode::SERVICE_UNAVAILABLE;
    let mut last_body = json!({"error": {"message": "no active keys available"}}).to_string();
    let mut any_tried = false;

    for target in &targets {
        let Some(p_idx) = state.provider_index(&target.provider) else {
            continue;
        };
        let base_url = {
            let guard = state.providers.read().expect("state lock poisoned");
            guard[p_idx]
                .config
                .base_url
                .trim_end_matches('/')
                .to_string()
        };
        let keys = state.active_keys_for_provider(p_idx);
        if keys.is_empty() {
            continue;
        }

        payload["model"] = Value::String(target.model_id.clone());
        let url = format!("{}/chat/completions", base_url);

        for (k_idx, secret) in keys {
            any_tried = true;
            let mut guard = InFlightGuard::new(Arc::clone(&state), p_idx, k_idx);
            let resp = match state
                .client
                .post(&url)
                .bearer_auth(&secret)
                .json(&payload)
                .send()
                .await
            {
                Ok(r) => r,
                Err(_) => {
                    guard.disarm();
                    state.record_error(p_idx, k_idx);
                    last_status = StatusCode::BAD_GATEWAY;
                    last_body =
                        json!({"error": {"message": "upstream request failed"}}).to_string();
                    break;
                }
            };

            let status = resp.status();
            let (rl_limit, rl_remaining, rl_reset) = parse_rate_limit_headers(resp.headers());
            state.record_rate_limit(p_idx, k_idx, rl_limit, rl_remaining, rl_reset);

            if status.is_success() {
                guard.disarm();
                return forward_success(Arc::clone(&state), p_idx, k_idx, resp, is_stream).await;
            }

            guard.disarm();
            state.record_error(p_idx, k_idx);

            let headers = resp.headers().clone();
            let err_text = resp.text().await.unwrap_or_default();

            if status == StatusCode::BAD_REQUEST {
                return raw_response(StatusCode::BAD_REQUEST, &err_text);
            }

            if status == StatusCode::UNAUTHORIZED {
                state.mark_disabled(p_idx, k_idx, "http_401");
                last_status = status;
                last_body = err_text;
                continue;
            }

            if status == StatusCode::PAYMENT_REQUIRED || status == StatusCode::TOO_MANY_REQUESTS {
                let reset_at = parse_reset_unix(&headers, state.config.default_cooldown_secs);
                state.mark_paused(p_idx, k_idx, reset_at, &format!("http_{}", status.as_u16()));
                last_status = status;
                last_body = err_text;
                continue;
            }

            if status == StatusCode::FORBIDDEN {
                if is_key_or_quota_403(&err_text) {
                    let reset_at = parse_reset_unix(&headers, state.config.default_cooldown_secs);
                    state.mark_paused(p_idx, k_idx, reset_at, "http_403_quota_or_key");
                    last_status = status;
                    last_body = err_text;
                    continue;
                }
                return raw_response(StatusCode::FORBIDDEN, &err_text);
            }

            if status.is_server_error() {
                last_status = status;
                last_body = err_text;
                break;
            }

            return raw_response(status, &err_text);
        }
    }

    if !any_tried {
        if let Some(next_reset) = state.next_reset_unix() {
            let wait = next_reset.saturating_sub(now_unix());
            let mut resp = json_error_with_reset(StatusCode::TOO_MANY_REQUESTS, next_reset);
            if let Ok(val) = HeaderValue::from_str(&wait.to_string()) {
                resp.headers_mut().insert("retry-after", val);
            }
            return resp;
        }
    } else if let Some(next_reset) = state.next_reset_unix() {
        if last_status == StatusCode::TOO_MANY_REQUESTS
            || last_status == StatusCode::PAYMENT_REQUIRED
        {
            let wait = next_reset.saturating_sub(now_unix());
            let mut resp = json_error_with_reset(StatusCode::TOO_MANY_REQUESTS, next_reset);
            if let Ok(val) = HeaderValue::from_str(&wait.to_string()) {
                resp.headers_mut().insert("retry-after", val);
            }
            return resp;
        }
    }

    raw_response(last_status, &last_body)
}

async fn forward_success(
    state: Arc<AppState>,
    p_idx: usize,
    k_idx: usize,
    mut resp: reqwest::Response,
    is_stream: bool,
) -> Response {
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(if is_stream {
            "text/event-stream"
        } else {
            "application/json"
        })
        .to_string();

    if is_stream {
        state.record_success(p_idx, k_idx, 0, 0, 0);
        let (tx, rx) = mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(32);
        tokio::spawn(async move {
            let mut line_buf = String::new();
            while let Ok(Some(chunk)) = resp.chunk().await {
                extract_sse_usage(&chunk, &mut line_buf, &state, p_idx, k_idx);
                if tx.send(Ok(chunk)).await.is_err() {
                    break;
                }
            }
        });
        let body = Body::from_stream(ReceiverStream::new(rx));
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", content_type)
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        match resp.bytes().await {
            Ok(bytes) => {
                let (pt, ct, tt) = parse_usage(&bytes);
                state.record_success(p_idx, k_idx, pt, ct, tt);
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", content_type)
                    .body(Body::from(bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
            Err(_) => {
                state.record_error(p_idx, k_idx);
                json_error(StatusCode::BAD_GATEWAY, "upstream read failed")
            }
        }
    }
}

fn extract_sse_usage(
    chunk: &[u8],
    line_buf: &mut String,
    state: &AppState,
    p_idx: usize,
    k_idx: usize,
) {
    let text = String::from_utf8_lossy(chunk);
    line_buf.push_str(&text);
    while let Some(pos) = line_buf.find('\n') {
        let line = line_buf[..pos].trim().to_string();
        line_buf.drain(..=pos);
        if let Some(data) = line.strip_prefix("data:") {
            let payload = data.trim();
            if payload != "[DONE]" && payload.contains("\"usage\"") {
                let (pt, ct, tt) = parse_usage(payload.as_bytes());
                state.record_tokens(p_idx, k_idx, pt, ct, tt);
            }
        }
    }
}

fn parse_usage(bytes: &[u8]) -> (u64, u64, u64) {
    let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
        return (0, 0, 0);
    };
    let Some(usage) = val.get("usage") else {
        return (0, 0, 0);
    };
    let pt = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let ct = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tt = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (pt, ct, tt)
}

fn clamp_tool_calls(payload: &mut Value, max_calls: usize) {
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let mut removed_ids = HashSet::new();
    for msg in messages.iter_mut() {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(calls) = msg.get_mut("tool_calls").and_then(Value::as_array_mut) {
            if calls.len() > max_calls {
                let drop_count = calls.len() - max_calls;
                for dropped in calls.drain(..drop_count) {
                    if let Some(id) = dropped.get("id").and_then(Value::as_str) {
                        removed_ids.insert(id.to_string());
                    }
                }
            }
        }
    }
    if !removed_ids.is_empty() {
        messages.retain(|msg| {
            if msg.get("role").and_then(Value::as_str) == Some("tool") {
                if let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) {
                    return !removed_ids.contains(id);
                }
            }
            true
        });
    }
}

fn parse_rate_limit_headers(headers: &HeaderMap) -> (Option<u64>, Option<u64>, Option<u64>) {
    let limit = headers
        .get("x-ratelimit-limit")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let remaining = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let reset = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    (limit, remaining, reset)
}

fn parse_reset_unix(headers: &HeaderMap, default_cooldown_secs: u64) -> u64 {
    let now = now_unix();
    if let Some(secs) = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return now.saturating_add(secs.max(1));
    }
    if let Some(ts) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if ts > now {
            return ts;
        }
    }
    now.saturating_add(default_cooldown_secs)
}

fn is_key_or_quota_403(body: &str) -> bool {
    let lower = body.to_lowercase();
    [
        "key",
        "quota",
        "budget",
        "limit",
        "credit",
        "balance",
        "revoked",
        "restricted",
        "billing",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn raw_response(status: StatusCode, body: &str) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| status.into_response())
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    let body = json!({"error": {"message": msg}}).to_string();
    raw_response(status, &body)
}

fn json_error_with_reset(status: StatusCode, next_reset_unix: u64) -> Response {
    let body = json!({
        "error": {
            "message": "all keys paused",
            "next_reset_unix": next_reset_unix
        }
    })
    .to_string();
    raw_response(status, &body)
}
