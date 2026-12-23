use crate::protocol::{McpServer, contains_initialize_request};
use crate::skill::SKILL_MD;
use anyhow::Result;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tracing::info;

const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";
const MAX_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
/// JSON envelope limit large enough for a 128 MiB artifact encoded as base64 plus MCP wrapper.
const MAX_MCP_JSON_BYTES: usize = MAX_UPLOAD_BYTES * 4 / 3 + 1024 * 1024;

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
/// and shuts down all running emulator sessions + deletes ephemeral files upon EOF.
pub async fn serve_stdio_io<R, W>(server: Arc<McpServer>, reader: R, mut writer: W) -> Result<()>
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
    base_server: Arc<McpServer>,
    mode: &'static str,
    mcp_path: String,
    session_counter: AtomicU64,
    http_sessions: AsyncMutex<HashMap<String, Arc<McpServer>>>,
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

    async fn shutdown_all(&self) {
        let sessions: Vec<Arc<McpServer>> = {
            let mut guard = self.http_sessions.lock().await;
            guard.drain().map(|(_, srv)| srv).collect()
        };
        for srv in sessions {
            srv.shutdown().await;
        }
        self.base_server.shutdown().await;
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
) -> (Router, Arc<HttpState>) {
    let normalized_path = normalize_mcp_path(mcp_path);
    let state = Arc::new(HttpState {
        base_server: server,
        mode,
        mcp_path: normalized_path.clone(),
        session_counter: AtomicU64::new(0),
        http_sessions: AsyncMutex::new(HashMap::new()),
    });

    let router = Router::new()
        .route(
            &normalized_path,
            post(mcp_http_post)
                .layer(DefaultBodyLimit::max(MAX_MCP_JSON_BYTES))
                .delete(mcp_http_delete),
        )
        .route("/health", get(health_handler))
        .route("/skill", get(skill_handler))
        .route("/SKILL.md", get(skill_handler))
        .with_state(Arc::clone(&state));
    (router, state)
}

/// Build the MCP-only Axum router (NO Web UI and NO REST API):
/// - Streamable HTTP MCP endpoint at `mcp_path` (`POST`, `DELETE`)
/// - Health check (`GET /health`)
/// - Shipped Agent Skill (`GET /skill`, `GET /SKILL.md`)
pub fn build_mcp_http_router(server: Arc<McpServer>, mcp_path: &str) -> Router {
    build_mcp_router_inner(server, mcp_path, "mcp").0
}

/// Build the unified `serve` Axum router serving:
/// - Embedded Web UI workbench (`GET /`, `GET /static/esp_flasher.js`)
/// - Stateless board/CPU/crash endpoints and connection-scoped WebSocket (`GET /api/session/ws`)
/// - Streamable HTTP MCP endpoint at `mcp_path` (`POST`, `DELETE`)
/// - Health check (`GET /health`)
/// - Shipped Agent Skill (`GET /skill`, `GET /SKILL.md`, `GET /api/skill`)
pub fn build_http_router(server: Arc<McpServer>, mcp_path: &str) -> Router {
    let rest_router = crate::rest::build_rest_router(Arc::clone(&server));
    build_mcp_router_inner(server, mcp_path, "serve")
        .0
        .merge(rest_router)
}

/// Serve the MCP-only HTTP router on an already-bound `TcpListener` with graceful shutdown.
/// Drains and shuts down all active HTTP MCP sessions and `server` before returning.
pub async fn serve_mcp_http_on_listener_with_shutdown<F>(
    listener: TcpListener,
    server: Arc<McpServer>,
    mcp_path: &str,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let normalized = normalize_mcp_path(mcp_path);
    let (app, state) = build_mcp_router_inner(server, &normalized, "mcp");
    if let Ok(addr) = listener.local_addr() {
        info!("microemu MCP server listening (HTTP, MCP-only):");
        info!("  MCP:    http://{addr}{normalized} (skill: /skill, health: /health)");
    }
    let res = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await;
    state.shutdown_all().await;
    res?;
    Ok(())
}

/// Serve the MCP-only HTTP router (no Web UI / REST API) on an already-bound `TcpListener`.
pub async fn serve_mcp_http_on_listener(
    listener: TcpListener,
    server: Arc<McpServer>,
    mcp_path: &str,
) -> Result<()> {
    serve_mcp_http_on_listener_with_shutdown(listener, server, mcp_path, std::future::pending())
        .await
}

/// Bind `bind_addr` and serve the MCP-only HTTP router with graceful shutdown.
pub async fn serve_mcp_http_with_shutdown<F>(
    bind_addr: &str,
    server: Arc<McpServer>,
    mcp_path: &str,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(bind_addr).await?;
    serve_mcp_http_on_listener_with_shutdown(listener, server, mcp_path, shutdown).await
}

/// Bind `bind_addr` and serve the MCP-only HTTP router (no Web UI / REST API).
pub async fn serve_mcp_http(bind_addr: &str, server: Arc<McpServer>, mcp_path: &str) -> Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    serve_mcp_http_on_listener(listener, server, mcp_path).await
}

/// Serve the unified Web UI + stateless REST API + WS session + MCP HTTP router
/// on an already-bound `TcpListener` with graceful shutdown.
/// Drains and shuts down all active HTTP MCP sessions and `server` before returning.
pub async fn serve_http_on_listener_with_shutdown<F>(
    listener: TcpListener,
    server: Arc<McpServer>,
    mcp_path: &str,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let normalized = normalize_mcp_path(mcp_path);
    let rest_router = crate::rest::build_rest_router(Arc::clone(&server));
    let (mcp_router, state) = build_mcp_router_inner(server, &normalized, "serve");
    let app = mcp_router.merge(rest_router);
    if let Ok(addr) = listener.local_addr() {
        info!("microemu server listening:");
        info!("  Web UI:   http://{addr}/");
        info!("  REST API: http://{addr}/api (ws: /api/session/ws)");
        info!("  MCP:      http://{addr}{normalized} (skill: /skill)");
    }
    let res = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await;
    state.shutdown_all().await;
    res?;
    Ok(())
}

/// Serve the unified Web UI + REST API + MCP HTTP router on an already-bound `TcpListener`.
pub async fn serve_http_on_listener(
    listener: TcpListener,
    server: Arc<McpServer>,
    mcp_path: &str,
) -> Result<()> {
    serve_http_on_listener_with_shutdown(listener, server, mcp_path, std::future::pending()).await
}

/// Bind `bind_addr` and serve the unified HTTP router with graceful shutdown.
pub async fn serve_http_with_shutdown<F>(
    bind_addr: &str,
    server: Arc<McpServer>,
    mcp_path: &str,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(bind_addr).await?;
    serve_http_on_listener_with_shutdown(listener, server, mcp_path, shutdown).await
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

    let (session_id, target_server) = if contains_initialize_request(&parsed) {
        let sid = state.next_id("mcp");
        let base_config = state.base_server.sessions().config().clone();
        let session_server = Arc::new(McpServer::new_child(
            base_config,
            state.base_server.temp_root().to_path_buf(),
            "mcp-http",
        ));
        state
            .http_sessions
            .lock()
            .await
            .insert(sid.clone(), Arc::clone(&session_server));
        (Some(sid), session_server)
    } else if let Some(sid) = incoming_session {
        let found = state.http_sessions.lock().await.get(&sid).cloned();
        let Some(session_server) = found else {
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
        };
        (Some(sid), session_server)
    } else {
        (None, Arc::clone(&state.base_server))
    };

    let reply = target_server.handle_value(parsed).await;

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

async fn mcp_http_delete(State(state): State<Arc<HttpState>>, headers: HeaderMap) -> Response {
    let sid = headers
        .get(MCP_SESSION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let removed = if let Some(id) = sid {
        state.http_sessions.lock().await.remove(id)
    } else {
        None
    };

    let deleted = if let Some(session_server) = removed {
        session_server.shutdown().await;
        true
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

async fn health_handler(State(state): State<Arc<HttpState>>) -> impl IntoResponse {
    let (mut active, base_sessions) = state.base_server.sessions().list_sessions().await;
    let mut session_count = base_sessions.len();
    let http_servers: Vec<Arc<McpServer>> =
        state.http_sessions.lock().await.values().cloned().collect();
    let mcp_http_sessions = http_servers.len();
    for srv in http_servers {
        let (srv_active, srv_sessions) = srv.sessions().list_sessions().await;
        session_count += srv_sessions.len();
        if active.is_none() {
            active = srv_active;
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "service": "microemu-server",
            "mode": state.mode,
            "version": env!("CARGO_PKG_VERSION"),
            "mcp_path": state.mcp_path,
            "active_ws_sessions": state.base_server.active_ws_session_count(),
            "mcp_http_sessions": mcp_http_sessions,
            "active_session": active,
            "session_count": session_count,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::McpServerConfig;
    use std::path::PathBuf;

    #[tokio::test]
    async fn delete_mcp_cleans_child_workspace_and_shutdown_cleans_temp_root() {
        let parent_dir = std::env::temp_dir().join(format!(
            "microemu-transport-temp-cleanup-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&parent_dir);
        std::fs::create_dir_all(&parent_dir).unwrap();

        let base_server = Arc::new(McpServer::new(McpServerConfig {
            boards_dir: PathBuf::from("../../boards"),
            esp_emu_bin: PathBuf::from("esp-emu"),
            default_ui_addr: None,
            temp_dir: Some(parent_dir.clone()),
            allow_uploads: true,
        }));
        let temp_root = base_server.temp_root().to_path_buf();
        let base_ws = base_server.sessions().workspace_dir().to_path_buf();
        assert!(temp_root.starts_with(&parent_dir));
        assert!(base_ws.starts_with(&temp_root));
        let (_, state) = build_mcp_router_inner(base_server, "/mcp", "mcp");

        // Initialize an isolated HTTP MCP session.
        let init_body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }))
        .unwrap();
        let resp = mcp_http_post(State(Arc::clone(&state)), HeaderMap::new(), init_body).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let sid = resp
            .headers()
            .get(MCP_SESSION_ID_HEADER)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        // Inspect exact workspace directory allocated for this session.
        let session_ws = {
            let guard = state.http_sessions.lock().await;
            guard
                .get(&sid)
                .unwrap()
                .sessions()
                .workspace_dir()
                .to_path_buf()
        };
        assert_ne!(session_ws, base_ws);
        assert!(session_ws.starts_with(&temp_root));
        assert!(session_ws.exists());
        let sentinel = session_ws.join("sd-card.img");
        std::fs::write(&sentinel, b"ephemeral-sd-data").unwrap();

        // DELETE /mcp must remove the session workspace and sentinel file immediately,
        // while keeping the server temp root and base workspace alive.
        let mut del_headers = HeaderMap::new();
        del_headers.insert(
            HeaderName::from_static(MCP_SESSION_ID_HEADER),
            HeaderValue::from_str(&sid).unwrap(),
        );
        let del_resp = mcp_http_delete(State(Arc::clone(&state)), del_headers).await;
        assert_eq!(del_resp.status(), StatusCode::OK);
        assert!(
            !session_ws.exists(),
            "session workspace survived DELETE /mcp"
        );
        assert!(!sentinel.exists(), "sentinel file survived DELETE /mcp");
        assert!(
            temp_root.exists(),
            "server temp root must remain until shutdown"
        );
        assert!(
            base_ws.exists(),
            "base server workspace must remain until shutdown"
        );

        state.shutdown_all().await;
        assert!(
            !base_ws.exists(),
            "base server workspace survived shutdown_all"
        );
        assert!(
            !temp_root.exists(),
            "server temp root survived shutdown_all"
        );
        let _ = std::fs::remove_dir_all(&parent_dir);
    }
}
