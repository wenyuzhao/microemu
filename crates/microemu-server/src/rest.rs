use crate::protocol::McpServer;
use crate::skill::SKILL_MD;
use crate::tools::{list_boards_json, list_cpus_json};
use crate::uploads::allocate_workspace_dir;
use crate::ws_session::ws_session_upgrade;
use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_config::{load_board_file, parse_board_toml, validate_board};
use microemu_core::CpuBackendRegistry;
use microemu_machine::{Machine, analyze_crash};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

const WORKBENCH_HTML: &str = include_str!("../static/workbench.html");
const ESP_FLASHER_JS: &str = include_str!("../static/esp_flasher.js");
const MAX_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
/// JSON envelope limit large enough for a 128 MiB ELF encoded as base64 plus logs.
const MAX_CRASH_JSON_BYTES: usize = MAX_UPLOAD_BYTES * 4 / 3 + 1024 * 1024;

/// Build the stateless Axum sub-router for the embedded Web UI workbench,
/// board discovery/validation, standalone crash analysis, and the
/// connection-scoped ephemeral WebSocket session (`GET /api/session/ws`).
pub fn build_rest_router(server: Arc<McpServer>) -> Router {
    Router::new()
        // Embedded Web UI & static assets
        .route("/", get(ui_workbench))
        .route("/static/esp_flasher.js", get(ui_esp_flasher_js))
        .route("/api/skill", get(api_skill))
        // Stateless CPUs & Boards
        .route("/api/cpus", get(api_cpus))
        .route("/api/boards", get(api_boards))
        .route("/api/boards/validate", post(api_boards_validate))
        .route("/api/boards/{board}", get(api_board_detail))
        // Stateless crash analyzer (real hardware Web Serial / inline ELF)
        .route(
            "/api/crash/analyze",
            post(api_crash_analyze).layer(DefaultBodyLimit::max(MAX_CRASH_JSON_BYTES)),
        )
        // Connection-scoped ephemeral emulator session WebSocket
        .route("/api/session/ws", get(ws_session_upgrade))
        .with_state(server)
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "ok": false, "error": msg.into() })),
    )
        .into_response()
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// =========================================================================
// Embedded Web UI & Skill
// =========================================================================

async fn ui_workbench() -> Html<&'static str> {
    Html(WORKBENCH_HTML)
}

async fn ui_esp_flasher_js() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        ESP_FLASHER_JS,
    )
}

async fn api_skill() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        SKILL_MD,
    )
}

// =========================================================================
// Stateless CPUs & Boards
// =========================================================================

async fn api_cpus() -> impl IntoResponse {
    Json(list_cpus_json())
}

async fn api_boards(State(server): State<Arc<McpServer>>) -> Response {
    match list_boards_json(server.sessions()) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

async fn api_board_detail(
    State(server): State<Arc<McpServer>>,
    AxumPath(board): AxumPath<String>,
) -> Response {
    match server.sessions().inspect_board_with_toml(&board) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ValidateBoardRequest {
    toml_content: Option<String>,
    path: Option<String>,
}

async fn api_boards_validate(Json(req): Json<ValidateBoardRequest>) -> Response {
    let cfg = match (&req.toml_content, &req.path) {
        (Some(content), _) if !content.trim().is_empty() => parse_board_toml(content),
        (_, Some(path_str)) if !path_str.trim().is_empty() => {
            let path = PathBuf::from(path_str);
            load_board_file(&path)
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": false,
                    "valid": false,
                    "error": "request requires either 'toml_content' or 'path'",
                })),
            )
                .into_response();
        }
    };

    let cfg = match cfg {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::OK,
                Json(json!({
                    "valid": false,
                    "error": format!("{e:#}"),
                })),
            )
                .into_response();
        }
    };

    let cpus = CpuBackendRegistry::with_builtins();
    let snap = match cpus
        .get(&cfg.soc.chip)
        .and_then(|backend| validate_board(&cfg, backend))
        .and_then(|()| Machine::build_offline(cfg.clone(), &cpus))
    {
        Ok(machine) => machine.handle().snapshot(),
        Err(e) => {
            return (
                StatusCode::OK,
                Json(json!({
                    "valid": false,
                    "error": format!("{e:#}"),
                })),
            )
                .into_response();
        }
    };

    let summary = format!(
        "{} ({}, {} peripherals)",
        cfg.board.name,
        cfg.soc.chip,
        snap.peripherals.len()
    );

    (
        StatusCode::OK,
        Json(json!({
            "valid": true,
            "summary": summary,
            "board_id": cfg.board.id,
            "board_name": cfg.board.name,
            "chip": cfg.soc.chip,
            "peripheral_count": snap.peripherals.len(),
            "peripherals_count": snap.peripherals.len(),
            "storage_count": cfg.storage.len(),
            "display": snap.display,
        })),
    )
        .into_response()
}

// =========================================================================
// Stateless Crash Symbolizer (Web Serial Real Hardware / inline ELF)
// =========================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CrashAnalyzeRequest {
    uart_lines: Vec<String>,
    stderr_lines: Vec<String>,
    exit_code: Option<i32>,
    elf_base64: Option<String>,
}

async fn api_crash_analyze(
    State(server): State<Arc<McpServer>>,
    Json(req): Json<CrashAnalyzeRequest>,
) -> Response {
    let (_temp_guard, elf_path): (Option<TempDirGuard>, Option<PathBuf>) =
        if let Some(b64) = req
            .elf_base64
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let elf_bytes = match BASE64_STANDARD.decode(b64) {
                Ok(b) => b,
                Err(e) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        format!("invalid base64 in 'elf_base64': {e}"),
                    );
                }
            };
            if elf_bytes.len() > MAX_UPLOAD_BYTES {
                return json_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!(
                        "decoded elf_base64 exceeds maximum size of {} bytes",
                        MAX_UPLOAD_BYTES
                    ),
                );
            }
            let cfg = server.sessions().config();
            let (dir, _) = match allocate_workspace_dir(
                cfg.upload_storage,
                cfg.uploads_dir.as_deref(),
                "crash",
            ) {
                Ok(pair) => pair,
                Err(e) => {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed to allocate ephemeral crash dir: {e:#}"),
                    );
                }
            };
            let guard = TempDirGuard(dir.clone());
            let path = dir.join("firmware.elf");
            if let Err(e) = tokio::fs::write(&path, &elf_bytes).await {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to write temporary ELF: {e}"),
                );
            }
            (Some(guard), Some(path))
        } else {
            (None, None)
        };

    let uart_lines = req.uart_lines;
    let stderr_lines = req.stderr_lines;
    let exit_code = req.exit_code;

    let res = tokio::task::spawn_blocking(move || {
        analyze_crash(&uart_lines, &stderr_lines, exit_code, 0, elf_path.as_deref())
    })
    .await;

    // Immediately remove the single-request temp directory before returning.
    drop(_temp_guard);

    match res {
        Ok(crash) => (
            StatusCode::OK,
            Json(json!({
                "crashed": crash.is_some(),
                "crash": crash,
            })),
        )
            .into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}
