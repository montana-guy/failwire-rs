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
    if !parsed.is_object() || !parsed.get("messages").is_some_and(Value::is_array) {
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
            // Ask for token usage, but never overwrite options the caller sent.
            obj.entry("stream_options")
                .or_insert_with(|| json!({ "include_usage": true }));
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
        Err(e) => {
            // Headers arrived but the body didn't: treat it like a network failure.
            state.usage.record(provider, &model, false, start.elapsed().as_millis() as u64, 0, 0);
            state.pool.record_failure(&provider.name, None, None, &e.to_string());
            return Forward::Failed("unreachable".to_string());
        }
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

const TAIL_BYTES: usize = 8192;

/// Records a streamed answer's usage exactly once: when the stream ends normally,
/// or, if the client hangs up mid-answer, when the stream is dropped.
struct StreamRecorder {
    usage: Arc<Usage>,
    provider: Provider,
    model: String,
    start: Instant,
    /// Last bytes of the stream, kept as raw bytes so a multi-byte character split
    /// across two chunks can't make a chunk unreadable.
    tail: Mutex<Vec<u8>>,
    done: Mutex<bool>,
}

impl StreamRecorder {
    fn push(&self, chunk: &[u8]) {
        let mut t = self.tail.lock().unwrap();
        t.extend_from_slice(chunk);
        if t.len() > TAIL_BYTES {
            let cut = t.len() - TAIL_BYTES;
            t.drain(..cut);
        }
    }

    fn finish(&self) {
        let mut done = self.done.lock().unwrap();
        if *done {
            return;
        }
        *done = true;
        let tail = self.tail.lock().unwrap();
        let (prompt, completion) = extract_usage(&String::from_utf8_lossy(&tail));
        self.usage.record(
            &self.provider,
            &self.model,
            true,
            self.start.elapsed().as_millis() as u64,
            prompt,
            completion,
        );
    }
}

impl Drop for StreamRecorder {
    fn drop(&mut self) {
        self.finish();
    }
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
    let recorder = Arc::new(StreamRecorder {
        usage: state.usage.clone(),
        provider: provider.clone(),
        model: model.to_string(),
        start,
        tail: Mutex::new(Vec::new()),
        done: Mutex::new(false),
    });
    // Box::pin: StreamExt::next needs an Unpin stream.
    let inner = Box::pin(resp.bytes_stream());
    let stream = futures_util::stream::unfold((inner, recorder), |(mut inner, recorder)| async move {
        match inner.next().await {
            Some(Ok(chunk)) => {
                recorder.push(&chunk);
                Some((Ok(chunk), (inner, recorder)))
            }
            Some(Err(e)) => Some((Err(io::Error::other(e)), (inner, recorder))),
            None => {
                recorder.finish();
                None
            }
        }
    });
    let headers = response_headers(provider, &content_type);
    (status, headers, Body::from_stream(stream)).into_response()
}

/// End-to-end: the real gateway on a real port, in front of fake upstream providers.
#[cfg(test)]
mod e2e {
    use super::*;
    use crate::failover::Pool;
    use crate::usage::Usage;
    use axum::extract::State as AxState;
    use std::time::Duration;

    type Seen = Arc<Mutex<Vec<Value>>>;

    #[derive(Clone)]
    struct Fake {
        seen: Seen,
        status: u16,
        slow: bool,
    }

    /// A fake OpenAI-style provider. Records every request body it receives.
    async fn fake_chat(AxState(f): AxState<Fake>, body: Bytes) -> Response {
        let v: Value = serde_json::from_slice(&body).unwrap();
        f.seen.lock().unwrap().push(v.clone());
        if f.status != 200 {
            return (StatusCode::from_u16(f.status).unwrap(), Json(json!({"error": {"message": "nope"}}))).into_response();
        }
        if v.get("stream").and_then(Value::as_bool).unwrap_or(false) {
            let slow = f.slow;
            let parts = vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"hé\"}}]}\n\n".to_string(),
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n".to_string(),
                "data: [DONE]\n\n".to_string(),
            ];
            let stream = futures_util::stream::iter(parts).then(move |p| async move {
                if slow {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                Ok::<_, io::Error>(Bytes::from(p))
            });
            return ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(stream)).into_response();
        }
        Json(json!({"choices": [{"message": {"content": "hello"}}],
                    "usage": {"prompt_tokens": 7, "completion_tokens": 3}})).into_response()
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    async fn fake(status: u16, slow: bool) -> (String, Seen) {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/v1/chat/completions", post(fake_chat))
            .with_state(Fake { seen: seen.clone(), status, slow });
        (format!("{}/v1", serve(app).await), seen)
    }

    fn provider(name: &str, base_url: &str) -> Provider {
        Provider {
            name: name.into(),
            base_url: base_url.into(),
            model: format!("{name}-model"),
            tier: "cheap".into(),
            models: vec![format!("{name}-model")],
            api_key: None,
            price_per_mtok: None,
            disabled: false,
        }
    }

    async fn gateway(providers: Vec<Provider>) -> (String, AppState) {
        let state = AppState {
            pool: Arc::new(Pool::new(providers)),
            usage: Arc::new(Usage::new(None)),
            client: reqwest::Client::new(),
            access_token: None,
        };
        (serve(build_app(state.clone())).await, state)
    }

    fn stats(state: &AppState, name: &str) -> Value {
        state.usage.summary()["providers"][name].clone()
    }

    async fn post_chat(base: &str, body: Value) -> reqwest::Response {
        reqwest::Client::new().post(format!("{base}/v1/chat/completions")).json(&body).send().await.unwrap()
    }

    #[tokio::test]
    async fn fails_over_from_a_dead_provider() {
        let (good, _) = fake(200, false).await;
        let (base, state) = gateway(vec![provider("dead", "http://127.0.0.1:1/v1"), provider("good", &good)]).await;
        let r = post_chat(&base, json!({"model": "auto", "messages": []})).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["x-failwire-provider"], "good");
        assert!(r.text().await.unwrap().contains("hello"));
        assert_eq!(stats(&state, "dead")["failures"], 1);
        assert_eq!(stats(&state, "good")["prompt_tokens"], 7);
    }

    #[tokio::test]
    async fn rate_limited_provider_is_skipped_and_bad_requests_pass_through() {
        let (limited, limited_seen) = fake(429, false).await;
        let (good, _) = fake(200, false).await;
        let (base, _) = gateway(vec![provider("limited", &limited), provider("good", &good)]).await;
        assert_eq!(post_chat(&base, json!({"messages": []})).await.status(), 200);
        assert_eq!(post_chat(&base, json!({"messages": []})).await.status(), 200);
        assert_eq!(limited_seen.lock().unwrap().len(), 1, "cooling provider must not be retried");

        let (bad, _) = fake(400, false).await;
        let (other, other_seen) = fake(200, false).await;
        let (base, _) = gateway(vec![provider("bad", &bad), provider("other", &other)]).await;
        assert_eq!(post_chat(&base, json!({"messages": []})).await.status(), 400);
        assert!(other_seen.lock().unwrap().is_empty(), "a bad request must not fail over");
        assert_eq!(post_chat(&base, json!({"model": "x"})).await.status(), 400, "missing messages");
    }

    #[tokio::test]
    async fn streams_pass_through_and_usage_is_counted() {
        let (up, seen) = fake(200, false).await;
        let (base, state) = gateway(vec![provider("s", &up)]).await;
        let text = post_chat(&base, json!({"stream": true, "messages": []})).await.text().await.unwrap();
        assert!(text.contains("hé") && text.contains("[DONE]"));
        assert_eq!(seen.lock().unwrap()[0]["stream_options"], json!({"include_usage": true}));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(stats(&state, "s")["completion_tokens"], 3);
    }

    #[tokio::test]
    async fn caller_stream_options_are_not_overwritten() {
        let (up, seen) = fake(200, false).await;
        let (base, _) = gateway(vec![provider("s", &up)]).await;
        let mine = json!({"include_usage": false, "custom": 1});
        post_chat(&base, json!({"stream": true, "stream_options": mine, "messages": []})).await.text().await.unwrap();
        assert_eq!(seen.lock().unwrap()[0]["stream_options"], mine);
    }

    #[tokio::test]
    async fn usage_is_recorded_when_the_client_hangs_up_mid_stream() {
        let (up, _) = fake(200, true).await;
        let (base, state) = gateway(vec![provider("s", &up)]).await;
        let mut r = post_chat(&base, json!({"stream": true, "messages": []})).await;
        let first = r.chunk().await.unwrap();
        assert!(first.is_some());
        drop(r); // hang up before the stream finishes
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(stats(&state, "s")["requests"], 1, "an abandoned stream still counts as a request");
    }
}
