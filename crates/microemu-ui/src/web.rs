use anyhow::Result;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_core::{DisplayKind, DisplayShape, HostCommand};
use microemu_machine::{MachineHandle, Screenshot, ScreenshotOptions};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::info;

const INDEX_HTML: &str = include_str!("static/index.html");
const MAX_SCREENSHOT_TIMEOUT_MS: u64 = 60_000;

#[derive(Debug, Deserialize)]
struct CommandRequest {
    peripheral_id: String,
    command: HostCommand,
}

#[derive(Debug, Deserialize)]
struct ResetRequest {
    #[serde(default)]
    soft: bool,
}

fn deserialize_opt_bool<'de, D>(deserializer: D) -> std::result::Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "" => Ok(Some(true)),
            "false" | "0" | "no" | "off" => Ok(Some(false)),
            other => Err(serde::de::Error::custom(format!(
                "invalid boolean value '{other}'"
            ))),
        },
    }
}

#[derive(Debug, Deserialize)]
struct ScreenshotQuery {
    format: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool")]
    download: Option<bool>,
    display: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool")]
    wait_idle: Option<bool>,
    min_generation: Option<u64>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ScreenshotPostRequest {
    display: Option<String>,
    wait_idle: bool,
    min_generation: Option<u64>,
    timeout_ms: Option<u64>,
    save_path: Option<String>,
    include_base64: Option<bool>,
}

#[derive(Debug, Serialize)]
struct ScreenshotJsonResponse {
    ok: bool,
    board_id: String,
    peripheral_id: String,
    width: u32,
    height: u32,
    kind: DisplayKind,
    shape: DisplayShape,
    rotation: u16,
    generation: u64,
    refresh_count: u64,
    busy: bool,
    sim_time_ns: u64,
    mime_type: &'static str,
    size_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_base64: Option<String>,
}

impl ScreenshotJsonResponse {
    fn from_screenshot(
        shot: &Screenshot,
        saved_path: Option<String>,
        include_base64: bool,
    ) -> Self {
        Self {
            ok: true,
            board_id: shot.board_id.clone(),
            peripheral_id: shot.peripheral_id.clone(),
            width: shot.width,
            height: shot.height,
            kind: shot.kind,
            shape: shot.shape,
            rotation: shot.rotation,
            generation: shot.generation,
            refresh_count: shot.refresh_count,
            busy: shot.busy,
            sim_time_ns: shot.sim_time_ns,
            mime_type: "image/png",
            size_bytes: shot.png.len(),
            saved_path,
            data_base64: include_base64.then(|| BASE64_STANDARD.encode(&shot.png)),
        }
    }
}

fn sanitize_filename_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "display".to_string()
    } else {
        cleaned
    }
}

fn insert_header(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(val) = HeaderValue::from_str(value) {
        headers.insert(name, val);
    }
}

fn png_screenshot_response(shot: Screenshot, download: bool) -> Response {
    let disposition_kind = if download { "attachment" } else { "inline" };
    let filename = format!(
        "{}-{}-gen{}.png",
        sanitize_filename_component(&shot.board_id),
        sanitize_filename_component(&shot.peripheral_id),
        shot.generation
    );

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_header(
        &mut headers,
        header::ETAG,
        &format!("\"{}\"", shot.generation),
    );
    insert_header(
        &mut headers,
        header::CONTENT_DISPOSITION,
        &format!("{disposition_kind}; filename=\"{filename}\""),
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-board-id"),
        &shot.board_id,
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-display-id"),
        &shot.peripheral_id,
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-display-width"),
        &shot.width.to_string(),
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-display-height"),
        &shot.height.to_string(),
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-display-generation"),
        &shot.generation.to_string(),
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-display-refresh-count"),
        &shot.refresh_count.to_string(),
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-display-busy"),
        &shot.busy.to_string(),
    );
    insert_header(
        &mut headers,
        HeaderName::from_static("x-sim-time-ns"),
        &shot.sim_time_ns.to_string(),
    );

    (StatusCode::OK, headers, shot.png).into_response()
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({ "ok": false, "error": msg.into() })),
    )
        .into_response()
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn api_state(State(handle): State<MachineHandle>) -> impl IntoResponse {
    Json(handle.snapshot())
}

async fn api_frame_png(State(handle): State<MachineHandle>) -> Response {
    match handle.primary_frame_png() {
        Ok(Some((generation, png))) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/png".to_string()),
                (header::CACHE_CONTROL, "no-store".to_string()),
                (header::ETAG, format!("\"{generation}\"")),
            ],
            png,
        )
            .into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no display peripheral").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn api_screenshot_get(
    State(handle): State<MachineHandle>,
    Query(query): Query<ScreenshotQuery>,
) -> Response {
    let format = query
        .format
        .as_deref()
        .unwrap_or("png")
        .to_ascii_lowercase();
    if format != "png" && format != "json" {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid format '{format}'; expected 'png' or 'json'"),
        );
    }

    let opts = ScreenshotOptions {
        display_id: query.display,
        wait_idle: query.wait_idle.unwrap_or(false),
        min_generation: query.min_generation,
        timeout_ms: query.timeout_ms.unwrap_or(0).min(MAX_SCREENSHOT_TIMEOUT_MS),
    };

    match handle.capture_screenshot(opts).await {
        Ok(None) => json_error(StatusCode::NOT_FOUND, "display peripheral not found"),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Ok(Some(shot)) => {
            if format == "json" {
                let body = ScreenshotJsonResponse::from_screenshot(&shot, None, true);
                (StatusCode::OK, Json(body)).into_response()
            } else {
                png_screenshot_response(shot, query.download.unwrap_or(false))
            }
        }
    }
}

async fn api_screenshot_post(
    State(handle): State<MachineHandle>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req: ScreenshotPostRequest = if body.is_empty()
        || body.iter().all(|b| b.is_ascii_whitespace())
    {
        ScreenshotPostRequest::default()
    } else {
        let is_json_ct = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"));
        if !is_json_ct {
            return json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json",
            );
        }
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return json_error(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}"));
            }
        }
    };

    let opts = ScreenshotOptions {
        display_id: req.display,
        wait_idle: req.wait_idle,
        min_generation: req.min_generation,
        timeout_ms: req.timeout_ms.unwrap_or(0).min(MAX_SCREENSHOT_TIMEOUT_MS),
    };

    let shot = match handle.capture_screenshot(opts).await {
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "display peripheral not found"),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Ok(Some(shot)) => shot,
    };

    let saved_path = if let Some(path) = req.save_path {
        let path_buf = PathBuf::from(&path);
        if let Some(parent) = path_buf.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to create parent directory for '{path}': {e}"),
            );
        }
        if let Err(e) = tokio::fs::write(&path_buf, &shot.png).await {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to write screenshot to '{path}': {e}"),
            );
        }
        Some(path)
    } else {
        None
    };

    let include_base64 = req.include_base64.unwrap_or(true);
    let resp = ScreenshotJsonResponse::from_screenshot(&shot, saved_path, include_base64);
    (StatusCode::OK, Json(resp)).into_response()
}

async fn api_command(
    State(handle): State<MachineHandle>,
    Json(req): Json<CommandRequest>,
) -> Response {
    match handle.send_peripheral_command(req.peripheral_id, req.command) {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_crash(State(handle): State<MachineHandle>) -> Response {
    match handle.last_crash() {
        Some(crash) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "crashed": true,
                "crash": crash,
            })),
        )
            .into_response(),
        None => (
            StatusCode::OK,
            Json(serde_json::json!({
                "crashed": false,
                "crash": serde_json::Value::Null,
            })),
        )
            .into_response(),
    }
}

async fn api_reset(State(handle): State<MachineHandle>, Json(req): Json<ResetRequest>) -> Response {
    match handle.reset(req.soft).await {
        Ok(msg) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "reply": msg })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn ws_stream(ws: WebSocketUpgrade, State(handle): State<MachineHandle>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, handle))
}

pub async fn handle_ws(mut socket: WebSocket, handle: MachineHandle) {
    let mut last_gen: Option<u64> = None;
    let mut frame_tick = tokio::time::interval(Duration::from_millis(16)); // up to ~60 FPS
    let mut state_tick = tokio::time::interval(Duration::from_millis(100)); // 10 Hz HUD telemetry

    // Push initial state + frame immediately upon connect
    if let Ok(json) = serde_json::to_string(&handle.snapshot())
        && socket.send(Message::Text(json.into())).await.is_err()
    {
        return;
    }
    if let Ok(Some((generation, png))) = handle.primary_frame_png() {
        last_gen = Some(generation);
        if socket.send(Message::Binary(png.into())).await.is_err() {
            return;
        }
    }

    loop {
        tokio::select! {
            _ = frame_tick.tick() => {
                let current_gen = handle.primary_display_generation();
                if current_gen != last_gen
                    && let Ok(Some((generation, png))) = handle.primary_frame_png() {
                        last_gen = Some(generation);
                        if socket.send(Message::Binary(png.into())).await.is_err() {
                            break;
                        }
                    }
            }
            _ = state_tick.tick() => {
                if let Ok(json) = serde_json::to_string(&handle.snapshot())
                    && socket.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

/// Build the Axum router for the embedded HTTP/REST + WebSocket emulator dashboard.
pub fn build_router(handle: MachineHandle) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/ws", get(ws_stream))
        .route("/api/state", get(api_state))
        .route("/api/crash", get(api_crash))
        .route("/api/frame.png", get(api_frame_png))
        .route(
            "/api/screenshot",
            get(api_screenshot_get).post(api_screenshot_post),
        )
        .route("/api/command", post(api_command))
        .route("/api/reset", post(api_reset))
        .with_state(handle)
}

/// Serve the embedded Web UI on an already-bound `TcpListener`.
pub async fn serve_ui_on_listener(listener: TcpListener, handle: MachineHandle) -> Result<()> {
    let app = build_router(handle);
    if let Ok(addr) = listener.local_addr() {
        info!("microemu Web UI listening on http://{addr}");
    }
    axum::serve(listener, app).await?;
    Ok(())
}

/// Start the embedded HTTP/REST + WebSocket (60 FPS live display) emulator dashboard.
pub async fn serve_ui(bind_addr: &str, handle: MachineHandle) -> Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    serve_ui_on_listener(listener, handle).await
}
