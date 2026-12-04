//! OpenAI-compatible gateway that fails over across a pool of providers.

use crate::failover::Pool;
use crate::provider::{authorization_header, upstream_model, Provider};
use crate::usage::{extract_usage, Usage};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MAX_BODY: usize = 20 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub pool: Arc<Pool>,
    pub usage: Arc<Usage>,
    pub client: reqwest::Client,
    pub access_token: Option<String>,
}

pub fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/index.html", get(dashboard))
        .route("/api/status", get(api_status))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

fn error_json(status: StatusCode, message: &str, kind: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "message": message, "type": kind } })),
    )
        .into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorized(headers: &HeaderMap, token: &Option<String>) -> bool {
    let Some(token) = token else {
        return true;
    };
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let got = got.strip_prefix("Bearer ").unwrap_or("").trim();
    constant_time_eq(got.as_bytes(), token.as_bytes())
}

async fn dashboard() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        crate::dashboard::HTML,
    )
}

async fn api_status(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "providers": state.pool.status(),
        "usage": state.usage.summary(),
    }))
}

async fn list_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.access_token) {
        return error_json(
            StatusCode::UNAUTHORIZED,
            "Missing or wrong access token.",
            "auth_error",
        );
    }
    let names = state.pool.model_names();
    let data: Vec<Value> = names
        .iter()
        .map(|n| json!({ "id": n, "object": "model", "owned_by": "failwire-rs" }))
        .collect();
    (
        StatusCode::OK,
        Json(json!({ "object": "list", "data": data })),
    )
        .into_response()
}

enum Forward {
    /// A response was sent to the client (success, or an upstream error passed through).
    Done(Response),
    /// The provider failed; try the next one. Carries the failure reason.
    Failed(String),
}

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.access_token) {
        return error_json(
            StatusCode::UNAUTHORIZED,
            "Missing or wrong access token.",
            "auth_error",
        );
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Body must be JSON with a \"messages\" list.",
                "failwire_error",
            )
        }
    };
    if !parsed.is_object() || !parsed.get("messages").map_or(false, Value::is_array) {
        return error_json(
            StatusCode::BAD_REQUEST,
            "Body must be JSON with a \"messages\" list.",
            "failwire_error",
        );
    }
    let requested = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();

    let mut tried: Vec<String> = Vec::new();
    for provider in state.pool.candidates(&requested) {
        match forward(&state, &provider, &requested, &parsed).await {
            Forward::Done(resp) => return resp,
            Forward::Failed(reason) => tried.push(format!("{} ({})", provider.name, reason)),
        }
    }
    if tried.is_empty() {
        return error_json(
            StatusCode::NOT_FOUND,
            &format!("No enabled provider serves model \"{requested}\"."),
            "failwire_error",
        );
    }
    error_json(
        StatusCode::SERVICE_UNAVAILABLE,
        &format!("Every provider failed: {}", tried.join("; ")),
        "pool_exhausted",
    )
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

fn response_headers(provider: &Provider, content_type: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/json")),
    );
    if let Ok(v) = HeaderValue::from_str(&provider.name) {
        headers.insert(
            header::HeaderName::from_static("x-failwire-provider"),
            v,
        );
    }
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    headers
}

async fn forward(
    state: &AppState,
    provider: &Provider,
    requested: &str,
    body: &Value,
) -> Forward {
    let model = upstream_model(provider, requested);
    let mut payload = body.clone();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("model".to_string(), Value::String(model.clone()));
        if obj.get("stream").and_then(Value::as_bool).unwrap_or(false) {
            obj.insert(
                "stream_options".to_string(),
                json!({ "include_usage": true }),
            );
        }
    }
    let url = format!("{}/chat/completions", provider.base_url);
    let mut req = state.client.post(&url).json(&payload);
    if let Some(auth) = authorization_header(provider) {
        req = req.header(header::AUTHORIZATION, auth);
    }
    let start = Instant::now();
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            state.usage.record(
                provider,
                &model,
                false,
                start.elapsed().as_millis() as u64,
                0,
                0,
            );
            state
                .pool
                .record_failure(&provider.name, None, None, &e.to_string());
            return Forward::Failed("unreachable".to_string());
        }
    };

    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let content_type = resp_headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    if !status.is_success() {
        let bytes = resp.bytes().await.unwrap_or_default();
        let detail = String::from_utf8_lossy(&bytes).into_owned();
        let retry_after = parse_retry_after(&resp_headers);
        let ms = start.elapsed().as_millis() as u64;
        state.usage.record(provider, &model, false, ms, 0, 0);
        if state
            .pool
            .record_failure(&provider.name, Some(status.as_u16()), retry_after, &detail)
        {
            return Forward::Failed(format!("HTTP {}", status.as_u16()));
        }
        // Request problem: pass the upstream error straight back.
        let mut headers = HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(&content_type) {
            headers.insert(header::CONTENT_TYPE, v);
        }
        return Forward::Done((status, headers, detail).into_response());
    }

    // Upstream accepted: from here on we commit to this provider.
    state.pool.record_success(&provider.name);
    let wants_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false)
        || content_type.contains("text/event-stream");

    if wants_stream {
        return Forward::Done(stream_response(
            state,
            provider,
            &model,
            start,
            status,
            content_type,
            resp,
        ));
    }

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return Forward::Failed("unreachable".to_string()),
    };
    let (prompt, completion) = extract_usage(std::str::from_utf8(&bytes).unwrap_or(""));
    state.usage.record(
        provider,
        &model,
        true,
        start.elapsed().as_millis() as u64,
        prompt,
        completion,
    );
    let headers = response_headers(provider, &content_type);
    Forward::Done((status, headers, bytes).into_response())
}

fn stream_response(
    state: &AppState,
    provider: &Provider,
    model: &str,
    start: Instant,
    status: StatusCode,
    content_type: String,
    resp: reqwest::Response,
) -> Response {
    let tail = Arc::new(Mutex::new(String::new()));
    let usage = state.usage.clone();
    let stream_provider = provider.clone();
    let model = model.to_string();
    // Box::pin: StreamExt::next needs an Unpin stream.
    let inner = Box::pin(resp.bytes_stream());
    let stream = futures_util::stream::unfold(inner, move |mut inner| {
        let tail = tail.clone();
        let usage = usage.clone();
        let provider = stream_provider.clone();
        let model = model.clone();
        async move {
            match inner.next().await {
                Some(Ok(chunk)) => {
                    if let Ok(text) = std::str::from_utf8(&chunk) {
                        let mut t = tail.lock().unwrap();
                        t.push_str(text);
                        if t.len() > 8192 {
                            // Drain to the last 8192 bytes without splitting a UTF-8 char.
                            let mut cut = t.len() - 8192;
                            while !t.is_char_boundary(cut) {
                                cut += 1;
                            }
                            t.drain(..cut);
                        }
                    }
                    Some((Ok(chunk), inner))
                }
                Some(Err(e)) => Some((
                    Err(io::Error::new(io::ErrorKind::Other, e)),
                    inner,
                )),
                None => {
                    let (prompt, completion) = extract_usage(&tail.lock().unwrap());
                    usage.record(
                        &provider,
                        &model,
                        true,
                        start.elapsed().as_millis() as u64,
                        prompt,
                        completion,
                    );
                    None
                }
            }
        }
    });
    let headers = response_headers(&provider, &content_type);
    (status, headers, Body::from_stream(stream)).into_response()
}
