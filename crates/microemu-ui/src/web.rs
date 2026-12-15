use anyhow::Result;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use microemu_core::HostCommand;
use microemu_machine::MachineHandle;
use serde::Deserialize;
use tokio::net::TcpListener;
use tracing::info;

const INDEX_HTML: &str = include_str!("static/index.html");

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

async fn api_reset(
    State(handle): State<MachineHandle>,
    Json(req): Json<ResetRequest>,
) -> Response {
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

/// Start the embedded HTTP/REST live emulator dashboard.
pub async fn serve_ui(bind_addr: &str, handle: MachineHandle) -> Result<()> {
    let app = Router::new()
        .route("/", get(index))
        .route("/api/state", get(api_state))
        .route("/api/frame.png", get(api_frame_png))
        .route("/api/command", post(api_command))
        .route("/api/reset", post(api_reset))
        .with_state(handle);

    let listener = TcpListener::bind(bind_addr).await?;
    info!("microemu Web UI listening on http://{bind_addr}");
    axum::serve(listener, app).await?;
    Ok(())
}
