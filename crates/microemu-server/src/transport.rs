use crate::protocol::{McpServer, contains_initialize_request};
use crate::skill::SKILL_MD;
use anyhow::Result;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tracing::info;

const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";

/// Serve MCP JSON-RPC 2.0 over process `stdin` / `stdout` (newline-delimited JSON).
///
/// Logs MUST be directed to `stderr` when using this transport so `stdout` carries
/// strictly valid JSON-RPC frames.
pub async fn serve_stdio(server: Arc<McpServer>) -> Result<()> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    serve_stdio_io(server, stdin, stdout).await
}

/// Generic newline-delimited JSON-RPC 2.0 stdio loop over any `AsyncRead` / `AsyncWrite`.
/// Supports both single requests and JSON-RPC batch arrays, flushes every response line,
/// and shuts down all running emulator sessions upon EOF.
pub async fn serve_stdio_io<R, W>(
    server: Arc<McpServer>,
    reader: R,
    mut writer: W,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let result: Result<()> = async {
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(reply) = server.handle_raw_json(trimmed).await {
                let mut serialized = serde_json::to_string(&reply)?;
                serialized.push('\n');
                writer.write_all(serialized.as_bytes()).await?;
                writer.flush().await?;
            }
        }
        Ok(())
    }
    .await;
    server.shutdown().await;
    result
}

struct HttpState {
    server: Arc<McpServer>,
    mode: &'static str,
    mcp_path: String,
    session_counter: AtomicU64,
    http_sessions: StdMutex<HashSet<String>>,
    sse_senders: StdMutex<HashMap<String, mpsc::UnboundedSender<String>>>,
}

impl HttpState {
    fn next_id(&self, prefix: &str) -> String {
        let seq = self.session_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{prefix}-{seq}-{ts:x}")
    }
}

fn normalize_mcp_path(mcp_path: &str) -> String {
    let trimmed = mcp_path.trim();
    if trimmed.is_empty() {
        return "/mcp".to_string();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn build_mcp_router_inner(
    server: Arc<McpServer>,
    mcp_path: &str,
    mode: &'static str,
) -> Router {
    let normalized_path = normalize_mcp_path(mcp_path);
    let state = Arc::new(HttpState {
        server,
        mode,
        mcp_path: normalized_path.clone(),
        session_counter: AtomicU64::new(0),
        http_sessions: StdMutex::new(HashSet::new()),
        sse_senders: StdMutex::new(HashMap::new()),
    });

    Router::new()
        .route(
            &normalized_path,
            post(mcp_http_post)
                .get(mcp_http_get_sse)
                .delete(mcp_http_delete),
        )
        .route("/sse", get(legacy_sse_connect))
        .route("/messages", post(legacy_sse_messages))
        .route("/health", get(health_handler))
        .route("/skill", get(skill_handler))
        .route("/SKILL.md", get(skill_handler))
        .with_state(state)
}

/// Build the MCP-only Axum router (NO Web UI and NO REST API):
/// - Streamable HTTP MCP endpoint at `mcp_path` (`POST`, `GET`, `DELETE`)
/// - Legacy HTTP+SSE compatibility (`GET /sse`, `POST /messages?sessionId=<id>`)
/// - Health check (`GET /health`)
/// - Shipped Agent Skill (`GET /skill`, `GET /SKILL.md`)
pub fn build_mcp_http_router(server: Arc<McpServer>, mcp_path: &str) -> Router {
    build_mcp_router_inner(server, mcp_path, "mcp")
}

/// Build the unified `serve` Axum router serving:
/// - Embedded Web UI workbench (`GET /`, `GET /static/esp_flasher.js`)
/// - Full REST API, artifact uploads, virtual FAT32 SD card endpoints, crash analyzer & per-session WebSockets (`/api/...`)
/// - Streamable HTTP MCP endpoint at `mcp_path` (`POST`, `GET`, `DELETE`)
/// - Legacy HTTP+SSE compatibility (`GET /sse`, `POST /messages?sessionId=<id>`)
/// - Health check (`GET /health`)
/// - Shipped Agent Skill (`GET /skill`, `GET /SKILL.md`, `GET /api/skill`)
pub fn build_http_router(server: Arc<McpServer>, mcp_path: &str) -> Router {
    let rest_router = crate::rest::build_rest_router(Arc::clone(&server));
    build_mcp_router_inner(server, mcp_path, "serve").merge(rest_router)
}

/// Serve the MCP-only HTTP router (no Web UI / REST API) on an already-bound `TcpListener`.
pub async fn serve_mcp_http_on_listener(
    listener: TcpListener,
    server: Arc<McpServer>,
    mcp_path: &str,
) -> Result<()> {
    let normalized = normalize_mcp_path(mcp_path);
    let app = build_mcp_http_router(server, &normalized);
    if let Ok(addr) = listener.local_addr() {
        info!("microemu MCP server listening (HTTP, MCP-only):");
        info!("  MCP:    http://{addr}{normalized} (legacy SSE: /sse, skill: /skill, health: /health)");
    }
    axum::serve(listener, app).await?;
    Ok(())
}

/// Bind `bind_addr` and serve the MCP-only HTTP router (no Web UI / REST API).
pub async fn serve_mcp_http(
    bind_addr: &str,
    server: Arc<McpServer>,
    mcp_path: &str,
) -> Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    serve_mcp_http_on_listener(listener, server, mcp_path).await
}

/// Serve the unified Web UI + REST API + MCP HTTP router on an already-bound `TcpListener`.
pub async fn serve_http_on_listener(
    listener: TcpListener,
    server: Arc<McpServer>,
    mcp_path: &str,
) -> Result<()> {
    let normalized = normalize_mcp_path(mcp_path);
    let app = build_http_router(server, &normalized);
    if let Ok(addr) = listener.local_addr() {
        info!("microemu server listening:");
        info!("  Web UI:   http://{addr}/");
        info!("  REST API: http://{addr}/api");
        info!("  MCP:      http://{addr}{normalized} (legacy SSE: /sse, skill: /skill)");
    }
    axum::serve(listener, app).await?;
    Ok(())
}

/// Bind `bind_addr` and serve the unified Web UI + REST API + MCP HTTP router.
pub async fn serve_http(bind_addr: &str, server: Arc<McpServer>, mcp_path: &str) -> Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    serve_http_on_listener(listener, server, mcp_path).await
}

async fn mcp_http_post(
    State(state): State<Arc<HttpState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let parsed: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {e}")
                    }
                })),
            )
                .into_response();
        }
    };

    let incoming_session = headers
        .get(MCP_SESSION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let session_id = if contains_initialize_request(&parsed) {
        let sid = state.next_id("mcp");
        state.http_sessions.lock().unwrap().insert(sid.clone());
        Some(sid)
    } else if let Some(sid) = incoming_session {
        if !state.http_sessions.lock().unwrap().contains(&sid) {
            let req_id = parsed
                .as_object()
                .and_then(|o| o.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32001,
                        "message": format!("Unknown or expired MCP session '{sid}'")
                    }
                })),
            )
                .into_response();
        }
        Some(sid)
    } else {
        None
    };

    let reply = state.server.handle_value(parsed).await;

    let mut resp_headers = HeaderMap::new();
    if let Some(ref sid) = session_id
        && let Ok(val) = HeaderValue::from_str(sid)
    {
        resp_headers.insert(HeaderName::from_static(MCP_SESSION_ID_HEADER), val);
    }

    match reply {
        None => (StatusCode::ACCEPTED, resp_headers).into_response(),
        Some(val) => (StatusCode::OK, resp_headers, Json(val)).into_response(),
    }
}

async fn mcp_http_get_sse(
    State(_state): State<Arc<HttpState>>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let stream = stream::pending::<std::result::Result<Event, Infallible>>();
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

async fn mcp_http_delete(State(state): State<Arc<HttpState>>, headers: HeaderMap) -> Response {
    let sid = headers
        .get(MCP_SESSION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let deleted = if let Some(id) = sid {
        state.http_sessions.lock().unwrap().remove(id)
    } else {
        false
    };

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "deleted": deleted,
        })),
    )
        .into_response()
}

struct SseCleanupStream<S> {
    inner: Pin<Box<S>>,
    session_id: String,
    state: Arc<HttpState>,
}

impl<S: Stream> Stream for SseCleanupStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl<S> Drop for SseCleanupStream<S> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.sse_senders.lock() {
            guard.remove(&self.session_id);
        }
    }
}

async fn legacy_sse_connect(
    State(state): State<Arc<HttpState>>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let session_id = state.next_id("sse");
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    state
        .sse_senders
        .lock()
        .unwrap()
        .insert(session_id.clone(), tx);

    let endpoint_event = Event::default()
        .event("endpoint")
        .data(format!("/messages?sessionId={session_id}"));

    let initial = stream::once(async move { Ok::<Event, Infallible>(endpoint_event) });
    let message_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|msg| {
            let ev = Event::default().event("message").data(msg);
            (Ok::<Event, Infallible>(ev), rx)
        })
    });

    use futures_util::StreamExt;
    let combined = SseCleanupStream {
        inner: Box::pin(initial.chain(message_stream)),
        session_id,
        state: Arc::clone(&state),
    };
    Sse::new(combined).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

#[derive(Debug, Deserialize)]
struct LegacyMessagesQuery {
    #[serde(rename = "sessionId")]
    session_id: String,
}

async fn legacy_sse_messages(
    State(state): State<Arc<HttpState>>,
    Query(query): Query<LegacyMessagesQuery>,
    body: String,
) -> Response {
    let sender = {
        let guard = state.sse_senders.lock().unwrap();
        guard.get(&query.session_id).cloned()
    };
    let Some(tx) = sender else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": format!("unknown SSE sessionId '{}'", query.session_id)
            })),
        )
            .into_response();
    };

    let parsed: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {e}")
                    }
                })),
            )
                .into_response();
        }
    };

    if let Some(reply) = state.server.handle_value(parsed).await
        && let Ok(serialized) = serde_json::to_string(&reply)
        && tx.send(serialized).is_err()
    {
        state.sse_senders.lock().unwrap().remove(&query.session_id);
        return (
            StatusCode::GONE,
            Json(json!({ "error": "SSE stream closed" })),
        )
            .into_response();
    }

    StatusCode::ACCEPTED.into_response()
}

async fn health_handler(State(state): State<Arc<HttpState>>) -> impl IntoResponse {
    let (active, sessions) = state.server.sessions().list_sessions().await;
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "service": "microemu-server",
            "mode": state.mode,
            "version": env!("CARGO_PKG_VERSION"),
            "mcp_path": state.mcp_path,
            "active_session": active,
            "session_count": sessions.len(),
        })),
    )
}

async fn skill_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        )],
        SKILL_MD,
    )
}
