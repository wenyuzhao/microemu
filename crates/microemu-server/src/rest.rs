use crate::protocol::McpServer;
use crate::sdcard;
use crate::session::StartMachineRequest;
use crate::skill::SKILL_MD;
use crate::tools::{
    ButtonRequest, TouchRequest, apply_button_json, apply_touch_json, crash_report_json,
    list_boards_json, list_cpus_json, query_logs_json, wait_for_display_json, wait_for_uart_json,
};
use crate::uploads::{ArtifactKind, sanitize_filename};
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State, WebSocketUpgrade};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_config::{load_board_file, parse_board_toml, validate_board};
use microemu_core::{CpuBackendRegistry, DisplayKind, DisplayShape, HostCommand};
use microemu_machine::{Machine, Screenshot, ScreenshotOptions, analyze_crash};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

const WORKBENCH_HTML: &str = include_str!("../static/workbench.html");
const ESP_FLASHER_JS: &str = include_str!("../static/esp_flasher.js");
const MAX_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
const MAX_SCREENSHOT_TIMEOUT_MS: u64 = 60_000;

/// Build the Axum sub-router for the embedded Web UI workbench, REST API,
/// artifact uploads, FAT32 SD card management, standalone crash analyzer,
/// and per-session WebSocket streaming.
pub fn build_rest_router(server: Arc<McpServer>) -> Router {
    Router::new()
        // Embedded Web UI & static assets
        .route("/", get(ui_workbench))
        .route("/static/esp_flasher.js", get(ui_esp_flasher_js))
        .route("/api/skill", get(api_skill))
        // CPUs & Boards
        .route("/api/cpus", get(api_cpus))
        .route("/api/boards", get(api_boards))
        .route("/api/boards/validate", post(api_boards_validate))
        .route("/api/boards/{board}", get(api_board_detail))
        // Uploads / Artifact Store
        .route(
            "/api/uploads",
            get(api_uploads_list)
                .post(api_uploads_post)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route(
            "/api/uploads/{id}",
            get(api_uploads_download).delete(api_uploads_delete),
        )
        // Pre-launch FAT32 SD images
        .route("/api/sd/images", post(api_sd_images_create))
        .route("/api/sd/images/{upload_id}/files", get(api_sd_image_files))
        .route(
            "/api/sd/images/{upload_id}/file",
            get(api_sd_image_file_get)
                .put(api_sd_image_file_put)
                .delete(api_sd_image_file_delete)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route(
            "/api/sd/images/{upload_id}/mkdir",
            post(api_sd_image_mkdir),
        )
        // Sessions
        .route("/api/sessions", get(api_sessions_list).post(api_sessions_create))
        .route("/api/sessions/{id}", delete(api_session_delete))
        .route("/api/sessions/{id}/stop", post(api_session_stop))
        .route("/api/sessions/{id}/reset", post(api_session_reset))
        .route("/api/sessions/{id}/control", post(api_session_control))
        .route("/api/sessions/{id}/state", get(api_session_state))
        .route(
            "/api/sessions/{id}/screenshot",
            get(api_session_screenshot_get).post(api_session_screenshot_post),
        )
        .route("/api/sessions/{id}/frame.png", get(api_session_frame_png))
        .route("/api/sessions/{id}/ws", get(api_session_ws))
        .route("/api/sessions/{id}/uart", get(api_session_uart))
        .route("/api/sessions/{id}/events", get(api_session_events))
        .route(
            "/api/sessions/{id}/crash",
            get(api_session_crash_get).post(api_session_crash_post),
        )
        .route("/api/sessions/{id}/wait/uart", post(api_session_wait_uart))
        .route(
            "/api/sessions/{id}/wait/display",
            post(api_session_wait_display),
        )
        .route("/api/sessions/{id}/touch", post(api_session_touch))
        .route("/api/sessions/{id}/button", post(api_session_button))
        .route("/api/sessions/{id}/command", post(api_session_command))
        // Session SD card
        .route("/api/sessions/{id}/sd/attach", post(api_session_sd_attach))
        .route("/api/sessions/{id}/sd/files", get(api_session_sd_files))
        .route(
            "/api/sessions/{id}/sd/file",
            get(api_session_sd_file_get)
                .put(api_session_sd_file_put)
                .delete(api_session_sd_file_delete)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/api/sessions/{id}/sd/mkdir", post(api_session_sd_mkdir))
        // Standalone crash analyzer (real hardware Web Serial)
        .route("/api/crash/analyze", post(api_crash_analyze))
        .with_state(server)
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "ok": false, "error": msg.into() })),
    )
        .into_response()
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

fn parse_optional_json<T>(body: &Bytes) -> std::result::Result<T, Response>
where
    T: Default + for<'de> Deserialize<'de>,
{
    if body.is_empty() || body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(body)
        .map_err(|e| json_error(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))
}

fn insert_header(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(val) = HeaderValue::from_str(value) {
        headers.insert(name, val);
    }
}

fn binary_download_response(filename: &str, bytes: Vec<u8>) -> Response {
    let safe = sanitize_filename(filename);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_header(
        &mut headers,
        header::CONTENT_DISPOSITION,
        &format!("attachment; filename=\"{safe}\""),
    );
    (StatusCode::OK, headers, bytes).into_response()
}

fn basename_of_sd_path(sd_path: &str) -> &str {
    sd_path
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or("file.bin")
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
// CPUs & Boards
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
    save_path: Option<String>,
    save_name: Option<String>,
}

async fn api_boards_validate(
    State(server): State<Arc<McpServer>>,
    Json(req): Json<ValidateBoardRequest>,
) -> Response {
    let raw_and_cfg = match (&req.toml_content, &req.path) {
        (Some(content), _) if !content.trim().is_empty() => {
            parse_board_toml(content).map(|cfg| (content.clone(), cfg))
        }
        (_, Some(path_str)) if !path_str.trim().is_empty() => {
            let path = PathBuf::from(path_str);
            std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("reading board config '{}': {e}", path.display()))
                .and_then(|raw| load_board_file(&path).map(|cfg| (raw, cfg)))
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

    let (raw_toml, cfg) = match raw_and_cfg {
        Ok(pair) => pair,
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

    let mut saved_path: Option<String> = None;
    let mut artifact_record = None;

    if let Some(save_name) = req
        .save_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut safe_name = sanitize_filename(save_name);
        if !safe_name.to_ascii_lowercase().ends_with(".toml") {
            safe_name.push_str(".toml");
        }
        let boards_dir = server.sessions().saved_boards_dir();
        if let Err(e) = std::fs::create_dir_all(&boards_dir) {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to create saved boards dir: {e}"),
            );
        }
        let dest_path = boards_dir.join(&safe_name);
        if let Err(e) = std::fs::write(&dest_path, &raw_toml) {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to write board TOML '{}': {e}", dest_path.display()),
            );
        }
        match server.sessions().artifacts().register_existing_file(
            &safe_name,
            ArtifactKind::Board,
            dest_path.clone(),
        ) {
            Ok(rec) => {
                saved_path = Some(dest_path.display().to_string());
                artifact_record = Some(rec);
            }
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to register saved board artifact: {e:#}"),
                );
            }
        }
    } else if let Some(dest) = req
        .save_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let dest_path = PathBuf::from(dest);
        if let Some(parent) = dest_path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to create parent directory: {e}"),
            );
        }
        if let Err(e) = std::fs::write(&dest_path, &raw_toml) {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to write board TOML '{}': {e}", dest_path.display()),
            );
        }
        saved_path = Some(dest.to_string());
    }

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
            "saved_path": saved_path,
            "artifact": artifact_record,
        })),
    )
        .into_response()
}

// =========================================================================
// Uploads / Artifact Store
// =========================================================================

#[derive(Debug, Default, Deserialize)]
struct UploadsListQuery {
    kind: Option<String>,
}

async fn api_uploads_list(
    State(server): State<Arc<McpServer>>,
    Query(query): Query<UploadsListQuery>,
) -> Response {
    let kind_filter = match query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match ArtifactKind::from_str(raw) {
            Ok(k) => Some(k),
            Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        },
        None => None,
    };

    let uploads = server.sessions().artifacts().list(kind_filter);
    (
        StatusCode::OK,
        Json(json!({
            "count": uploads.len(),
            "uploads": uploads,
        })),
    )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
struct UploadPostQuery {
    filename: Option<String>,
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UploadJsonRequest {
    filename: String,
    #[serde(default)]
    kind: Option<String>,
    data_base64: String,
}

async fn api_uploads_post(
    State(server): State<Arc<McpServer>>,
    headers: HeaderMap,
    Query(query): Query<UploadPostQuery>,
    body: Bytes,
) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|mt| mt.trim().eq_ignore_ascii_case("application/json"));

    let (filename, kind_str, bytes): (String, Option<String>, Vec<u8>) = if is_json {
        let req: UploadJsonRequest = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return json_error(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}"));
            }
        };
        let decoded = match BASE64_STANDARD.decode(req.data_base64.trim()) {
            Ok(d) => d,
            Err(e) => {
                return json_error(StatusCode::BAD_REQUEST, format!("invalid base64 data: {e}"));
            }
        };
        (req.filename, req.kind, decoded)
    } else {
        let filename = query
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("upload.bin")
            .to_string();
        (filename, query.kind, body.to_vec())
    };

    let kind = match kind_str
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match ArtifactKind::from_str(raw) {
            Ok(k) => Some(k),
            Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        },
        None => None,
    };

    let artifacts = Arc::clone(server.sessions().artifacts());
    let stored = tokio::task::spawn_blocking(move || artifacts.store_bytes(&filename, kind, &bytes))
        .await;

    match stored {
        Ok(Ok(record)) => (StatusCode::OK, Json(record)).into_response(),
        Ok(Err(e)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn api_uploads_download(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let Some(record) = server.sessions().artifacts().get(&id) else {
        return json_error(StatusCode::NOT_FOUND, format!("upload '{id}' not found"));
    };

    match tokio::fs::read(&record.path).await {
        Ok(bytes) => binary_download_response(&record.filename, bytes),
        Err(e) => json_error(
            StatusCode::NOT_FOUND,
            format!("failed to read upload '{id}': {e}"),
        ),
    }
}

async fn api_uploads_delete(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match server.sessions().artifacts().delete(&id) {
        Ok(true) => (StatusCode::OK, Json(json!({ "ok": true, "id": id }))).into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, format!("upload '{id}' not found")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

// =========================================================================
// Pre-Launch Virtual FAT32 SD Image Management
// =========================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreateSdImageRequest {
    name: Option<String>,
    size_mb: Option<u32>,
}

async fn api_sd_images_create(
    State(server): State<Arc<McpServer>>,
    body: Bytes,
) -> Response {
    let req: CreateSdImageRequest = match parse_optional_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let size_mb = req.size_mb.unwrap_or(sdcard::DEFAULT_SIZE_MB);
    let artifacts = Arc::clone(server.sessions().artifacts());
    let name = req.name;
    let res = tokio::task::spawn_blocking(move || {
        artifacts.create_sd_image(name.as_deref(), size_mb)
    })
    .await;

    match res {
        Ok(Ok(record)) => (StatusCode::OK, Json(record)).into_response(),
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

#[derive(Debug, Default, Deserialize)]
struct SdListQuery {
    path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool")]
    recursive: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct SdPathQuery {
    path: String,
}

#[derive(Debug, Deserialize)]
struct SdMkdirRequest {
    path: String,
}

async fn api_sd_image_files(
    State(server): State<Arc<McpServer>>,
    AxumPath(upload_id): AxumPath<String>,
    Query(query): Query<SdListQuery>,
) -> Response {
    let Some(record) = server.sessions().artifacts().get(&upload_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("SD image '{upload_id}' not found"),
        );
    };

    let dir_path = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_string();
    let recursive = query.recursive.unwrap_or(false);
    let img_path = record.path;
    let dir_clone = dir_path.clone();

    let res = tokio::task::spawn_blocking(move || {
        if recursive {
            sdcard::list_recursive(&img_path, &dir_clone)
        } else {
            sdcard::list_dir(&img_path, &dir_clone)
        }
    })
    .await;

    match res {
        Ok(Ok(entries)) => (
            StatusCode::OK,
            Json(json!({
                "path": dir_path,
                "entries": entries,
            })),
        )
            .into_response(),
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn api_sd_image_file_get(
    State(server): State<Arc<McpServer>>,
    AxumPath(upload_id): AxumPath<String>,
    Query(query): Query<SdPathQuery>,
) -> Response {
    let Some(record) = server.sessions().artifacts().get(&upload_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("SD image '{upload_id}' not found"),
        );
    };

    let img_path = record.path;
    let file_path = query.path.clone();
    let res = tokio::task::spawn_blocking(move || sdcard::read_file(&img_path, &file_path)).await;

    match res {
        Ok(Ok(bytes)) => binary_download_response(basename_of_sd_path(&query.path), bytes),
        Ok(Err(e)) => json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn api_sd_image_file_put(
    State(server): State<Arc<McpServer>>,
    AxumPath(upload_id): AxumPath<String>,
    Query(query): Query<SdPathQuery>,
    body: Bytes,
) -> Response {
    let Some(record) = server.sessions().artifacts().get(&upload_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("SD image '{upload_id}' not found"),
        );
    };

    let size = body.len();
    let data = body.to_vec();
    let img_path = record.path;
    let file_path = query.path.clone();
    let res =
        tokio::task::spawn_blocking(move || sdcard::write_file(&img_path, &file_path, &data)).await;

    match res {
        Ok(Ok(())) => {
            server.sessions().artifacts().refresh_size(&upload_id);
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "path": query.path,
                    "size": size,
                })),
            )
                .into_response()
        }
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn api_sd_image_mkdir(
    State(server): State<Arc<McpServer>>,
    AxumPath(upload_id): AxumPath<String>,
    Json(req): Json<SdMkdirRequest>,
) -> Response {
    let Some(record) = server.sessions().artifacts().get(&upload_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("SD image '{upload_id}' not found"),
        );
    };

    let img_path = record.path;
    let dir_path = req.path.clone();
    let res = tokio::task::spawn_blocking(move || sdcard::mkdir(&img_path, &dir_path)).await;

    match res {
        Ok(Ok(())) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "path": req.path })),
        )
            .into_response(),
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn api_sd_image_file_delete(
    State(server): State<Arc<McpServer>>,
    AxumPath(upload_id): AxumPath<String>,
    Query(query): Query<SdPathQuery>,
) -> Response {
    let Some(record) = server.sessions().artifacts().get(&upload_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("SD image '{upload_id}' not found"),
        );
    };

    let img_path = record.path;
    let target_path = query.path.clone();
    let res = tokio::task::spawn_blocking(move || sdcard::delete(&img_path, &target_path)).await;

    match res {
        Ok(Ok(())) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "path": query.path })),
        )
            .into_response(),
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

// =========================================================================
// Sessions
// =========================================================================

async fn api_sessions_list(State(server): State<Arc<McpServer>>) -> impl IntoResponse {
    let (active, sessions) = server.sessions().list_sessions().await;
    Json(json!({
        "active_session": active,
        "count": sessions.len(),
        "sessions": sessions,
    }))
}

async fn api_sessions_create(
    State(server): State<Arc<McpServer>>,
    Json(req): Json<StartMachineRequest>,
) -> Response {
    match server.sessions().start_session(req).await {
        Ok(summary) => (StatusCode::OK, Json(summary)).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

async fn api_session_delete(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    stop_session_impl(&server, &id).await
}

async fn api_session_stop(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    stop_session_impl(&server, &id).await
}

async fn stop_session_impl(server: &McpServer, id: &str) -> Response {
    match server.sessions().stop_session(Some(id)).await {
        Ok(stopped_id) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "stopped_session_id": stopped_id,
            })),
        )
            .into_response(),
        Err(e) => json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ResetRequest {
    soft: bool,
}

async fn api_session_reset(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let req: ResetRequest = match parse_optional_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };

    match ctx.handle.reset(req.soft).await {
        Ok(reply) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session_id": ctx.session_id,
                "soft": req.soft,
                "reply": reply,
            })),
        )
            .into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

#[derive(Debug, Deserialize)]
struct ControlRequest {
    command: String,
}

async fn api_session_control(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ControlRequest>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    let cmd = req.command.trim();
    if cmd.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "command must not be empty");
    }

    match ctx.handle.control_command(cmd).await {
        Ok(reply) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session_id": ctx.session_id,
                "command": cmd,
                "reply": reply,
            })),
        )
            .into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

async fn api_session_state(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    (StatusCode::OK, Json(ctx.handle.snapshot())).into_response()
}

// ---- Screenshots & Frame PNG & WebSocket ----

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
    fn from_screenshot(shot: &Screenshot, saved_path: Option<String>, include_base64: bool) -> Self {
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

fn png_screenshot_response(shot: Screenshot, download: bool) -> Response {
    let disposition_kind = if download { "attachment" } else { "inline" };
    let filename = format!(
        "{}-{}-gen{}.png",
        sanitize_filename(&shot.board_id),
        sanitize_filename(&shot.peripheral_id),
        shot.generation
    );

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_header(&mut headers, header::ETAG, &format!("\"{}\"", shot.generation));
    insert_header(
        &mut headers,
        header::CONTENT_DISPOSITION,
        &format!("{disposition_kind}; filename=\"{filename}\""),
    );
    insert_header(&mut headers, HeaderName::from_static("x-board-id"), &shot.board_id);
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

async fn api_session_screenshot_get(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ScreenshotQuery>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };

    let format = query.format.as_deref().unwrap_or("png").to_ascii_lowercase();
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

    match ctx.handle.capture_screenshot(opts).await {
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

async fn api_session_screenshot_post(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };

    let req: ScreenshotPostRequest =
        if body.is_empty() || body.iter().all(|b| b.is_ascii_whitespace()) {
            ScreenshotPostRequest::default()
        } else {
            let is_json_ct = headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                .is_some_and(|media_type| {
                    media_type.trim().eq_ignore_ascii_case("application/json")
                });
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

    let shot = match ctx.handle.capture_screenshot(opts).await {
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

async fn api_session_frame_png(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };

    match ctx.handle.primary_frame_png() {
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
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no display peripheral"),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_session_ws(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    let handle = ctx.handle;
    ws.on_upgrade(move |socket| microemu_ui::handle_ws(socket, handle))
}

// ---- Logs, Crash, Wait ----

#[derive(Debug, Default, Deserialize)]
struct LogsQuery {
    tail: Option<usize>,
    since_line: Option<u64>,
    filter: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool")]
    case_sensitive: Option<bool>,
}

async fn api_session_uart(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<LogsQuery>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    let val = query_logs_json(
        &ctx,
        false,
        query.tail,
        query.since_line,
        query.filter.as_deref(),
        query.case_sensitive.unwrap_or(false),
    );
    (StatusCode::OK, Json(val)).into_response()
}

async fn api_session_events(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<LogsQuery>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    let val = query_logs_json(
        &ctx,
        true,
        query.tail,
        query.since_line,
        query.filter.as_deref(),
        query.case_sensitive.unwrap_or(false),
    );
    (StatusCode::OK, Json(val)).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct CrashQuery {
    elf: Option<String>,
    elf_upload_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool")]
    include_logs: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CrashPostRequest {
    elf: Option<String>,
    elf_upload_id: Option<String>,
    include_logs: Option<bool>,
}

async fn api_session_crash_get(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<CrashQuery>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match crash_report_json(
        server.sessions(),
        &ctx,
        query.elf.as_deref(),
        query.elf_upload_id.as_deref(),
        query.include_logs.unwrap_or(true),
    ) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

async fn api_session_crash_post(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let req: CrashPostRequest = match parse_optional_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match crash_report_json(
        server.sessions(),
        &ctx,
        req.elf.as_deref(),
        req.elf_upload_id.as_deref(),
        req.include_logs.unwrap_or(true),
    ) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

#[derive(Debug, Deserialize)]
struct WaitUartRequest {
    pattern: String,
    #[serde(default)]
    since_line: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    case_sensitive: bool,
}

async fn api_session_wait_uart(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<WaitUartRequest>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match wait_for_uart_json(
        &ctx,
        &req.pattern,
        req.since_line,
        req.timeout_ms,
        req.case_sensitive,
    )
    .await
    {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WaitDisplayRequest {
    display_id: Option<String>,
    min_generation: Option<u64>,
    wait_change: bool,
    wait_idle: Option<bool>,
    timeout_ms: Option<u64>,
}

async fn api_session_wait_display(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let req: WaitDisplayRequest = match parse_optional_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match wait_for_display_json(
        &ctx,
        req.display_id.as_deref(),
        req.min_generation,
        req.wait_change,
        req.wait_idle.unwrap_or(true),
        req.timeout_ms,
    )
    .await
    {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

// ---- Touch, Button, Peripheral Command ----

async fn api_session_touch(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<TouchRequest>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match apply_touch_json(&ctx, req) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

async fn api_session_button(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ButtonRequest>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match apply_button_json(&ctx, req) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

#[derive(Debug, Deserialize)]
struct PeripheralCommandRequest {
    peripheral_id: String,
    command: HostCommand,
}

async fn api_session_command(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PeripheralCommandRequest>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    match ctx.send_peripheral_command(req.peripheral_id.clone(), req.command) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session_id": ctx.session_id,
                "peripheral_id": req.peripheral_id,
            })),
        )
            .into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

// ---- Session SD Card Management ----

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SessionSdAttachRequest {
    upload_id: Option<String>,
    create_size_mb: Option<u32>,
    remount: Option<bool>,
}

async fn api_session_sd_attach(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let req: SessionSdAttachRequest = match parse_optional_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let force_remount = req.remount.unwrap_or(true);

    match server
        .sessions()
        .attach_or_remount_sd(
            Some(&id),
            req.upload_id.as_deref(),
            req.create_size_mb,
            force_remount,
        )
        .await
    {
        Ok((sd_image, sd_upload_id)) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "sd_image": sd_image.display().to_string(),
                "sd_upload_id": sd_upload_id,
            })),
        )
            .into_response(),
        Err(e) => {
            let msg = format!("{e:#}");
            let status = if msg.contains("not found") && msg.contains("session") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            json_error(status, msg)
        }
    }
}

async fn api_session_sd_files(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<SdListQuery>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };

    let dir_path = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_string();

    let Some(img_path) = ctx.sd_image() else {
        return (
            StatusCode::OK,
            Json(json!({
                "attached": false,
                "sd_image": Value::Null,
                "sd_upload_id": Value::Null,
                "path": dir_path,
                "entries": [],
            })),
        )
            .into_response();
    };

    let recursive = query.recursive.unwrap_or(false);
    let img_clone = img_path.clone();
    let dir_clone = dir_path.clone();

    let res = tokio::task::spawn_blocking(move || {
        if recursive {
            sdcard::list_recursive(&img_clone, &dir_clone)
        } else {
            sdcard::list_dir(&img_clone, &dir_clone)
        }
    })
    .await;

    match res {
        Ok(Ok(entries)) => (
            StatusCode::OK,
            Json(json!({
                "attached": true,
                "sd_image": img_path.display().to_string(),
                "sd_upload_id": ctx.sd_upload_id(),
                "path": dir_path,
                "entries": entries,
            })),
        )
            .into_response(),
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn api_session_sd_file_get(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<SdPathQuery>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    let Some(img_path) = ctx.sd_image() else {
        return json_error(StatusCode::NOT_FOUND, "no SD card attached to session");
    };

    let file_path = query.path.clone();
    let res = tokio::task::spawn_blocking(move || sdcard::read_file(&img_path, &file_path)).await;

    match res {
        Ok(Ok(bytes)) => binary_download_response(basename_of_sd_path(&query.path), bytes),
        Ok(Err(e)) => json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

#[derive(Debug, Deserialize)]
struct SessionSdFileQuery {
    path: String,
    #[serde(default, deserialize_with = "deserialize_opt_bool")]
    remount: Option<bool>,
}

async fn api_session_sd_file_put(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<SessionSdFileQuery>,
    body: Bytes,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };

    let (img_path, sd_upload_id) = match ctx.sd_image() {
        Some(path) => (path, ctx.sd_upload_id()),
        None => match server
            .sessions()
            .attach_or_remount_sd(Some(&ctx.session_id), None, Some(64), false)
            .await
        {
            Ok(pair) => pair,
            Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        },
    };

    let size = body.len();
    let data = body.to_vec();
    let img_clone = img_path.clone();
    let file_path = query.path.clone();
    let res =
        tokio::task::spawn_blocking(move || sdcard::write_file(&img_clone, &file_path, &data)).await;

    match res {
        Ok(Ok(())) => {
            if let Some(ref uid) = sd_upload_id {
                server.sessions().artifacts().refresh_size(uid);
            }
            if query.remount.unwrap_or(true) {
                let _ = server
                    .sessions()
                    .remount_sd_if_live(Some(&ctx.session_id))
                    .await;
            }
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "path": query.path,
                    "size": size,
                    "sd_image": img_path.display().to_string(),
                    "sd_upload_id": sd_upload_id,
                })),
            )
                .into_response()
        }
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

#[derive(Debug, Deserialize)]
struct SessionSdMkdirRequest {
    path: String,
    #[serde(default)]
    remount: Option<bool>,
}

async fn api_session_sd_mkdir(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<SessionSdMkdirRequest>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };

    let img_path = match ctx.sd_image() {
        Some(path) => path,
        None => match server
            .sessions()
            .attach_or_remount_sd(Some(&ctx.session_id), None, Some(64), false)
            .await
        {
            Ok((path, _)) => path,
            Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        },
    };

    let dir_path = req.path.clone();
    let res = tokio::task::spawn_blocking(move || sdcard::mkdir(&img_path, &dir_path)).await;

    match res {
        Ok(Ok(())) => {
            if req.remount.unwrap_or(true) {
                let _ = server
                    .sessions()
                    .remount_sd_if_live(Some(&ctx.session_id))
                    .await;
            }
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "path": req.path })),
            )
                .into_response()
        }
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

async fn api_session_sd_file_delete(
    State(server): State<Arc<McpServer>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<SessionSdFileQuery>,
) -> Response {
    let ctx = match server.sessions().resolve_session_id(Some(&id)) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
    };
    let Some(img_path) = ctx.sd_image() else {
        return json_error(StatusCode::NOT_FOUND, "no SD card attached to session");
    };

    let target_path = query.path.clone();
    let res = tokio::task::spawn_blocking(move || sdcard::delete(&img_path, &target_path)).await;

    match res {
        Ok(Ok(())) => {
            if query.remount.unwrap_or(true) {
                let _ = server
                    .sessions()
                    .remount_sd_if_live(Some(&ctx.session_id))
                    .await;
            }
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "path": query.path })),
            )
                .into_response()
        }
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("task error: {e}")),
    }
}

// =========================================================================
// Standalone Crash Symbolizer (Web Serial Real Hardware)
// =========================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CrashAnalyzeRequest {
    uart_lines: Vec<String>,
    stderr_lines: Vec<String>,
    elf: Option<String>,
    elf_upload_id: Option<String>,
    exit_code: Option<i32>,
}

async fn api_crash_analyze(
    State(server): State<Arc<McpServer>>,
    Json(req): Json<CrashAnalyzeRequest>,
) -> Response {
    let elf_path: Option<PathBuf> = if let Some(uid) = req
        .elf_upload_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match server.sessions().artifacts().get(uid) {
            Some(rec) => Some(rec.path),
            None => {
                return json_error(
                    StatusCode::NOT_FOUND,
                    format!("elf_upload_id '{uid}' not found in artifact store"),
                );
            }
        }
    } else {
        req.elf
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| Path::new(p).to_path_buf())
    };

    let uart_lines = req.uart_lines;
    let stderr_lines = req.stderr_lines;
    let exit_code = req.exit_code;

    let res = tokio::task::spawn_blocking(move || {
        analyze_crash(&uart_lines, &stderr_lines, exit_code, 0, elf_path.as_deref())
    })
    .await;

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
