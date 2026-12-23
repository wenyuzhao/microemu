use crate::protocol::McpServer;
use crate::sdcard;
use crate::session::{SessionManager, SessionStatus, StartMachineRequest};
use crate::tools::{
    ButtonRequest, TouchRequest, apply_button_json, apply_touch_json, crash_report_json,
    query_logs_json, wait_for_display_json, wait_for_uart_json,
};
use crate::uploads::ArtifactKind;
use anyhow::{Context, Result, anyhow, bail};
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_core::HostCommand;
use microemu_machine::ScreenshotOptions;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

const MAX_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
/// Allow single-shot base64-encoded payloads up to 128 MiB raw (~171 MiB base64 + JSON envelope).
const MAX_WS_MESSAGE_BYTES: usize = 192 * 1024 * 1024;
const MAX_SCREENSHOT_TIMEOUT_MS: u64 = 60_000;

static NEXT_WS_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_ws_session_id() -> String {
    let seq = NEXT_WS_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("ws-{seq}-{ts:x}")
}

struct ActiveWsGuard(Arc<AtomicUsize>);

impl ActiveWsGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for ActiveWsGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ActiveStreamUpload {
    upload_id: String,
    safe_filename: String,
    kind: ArtifactKind,
    dest_path: PathBuf,
    file: tokio::fs::File,
    bytes_written: u64,
}

impl ActiveStreamUpload {
    async fn abort_and_remove(mut self) {
        let _ = self.file.shutdown().await;
        drop(self.file);
        let _ = tokio::fs::remove_file(&self.dest_path).await;
    }
}

struct SessionStreamState {
    last_session_id: Option<String>,
    last_generation: Option<u64>,
    exited_notified: bool,
    active_stream: Option<ActiveStreamUpload>,
}

impl SessionStreamState {
    fn new() -> Self {
        Self {
            last_session_id: None,
            last_generation: None,
            exited_notified: false,
            active_stream: None,
        }
    }

    fn reset_machine_tracking(&mut self, session_id: Option<String>) {
        self.last_session_id = session_id;
        self.last_generation = None;
        self.exited_notified = false;
    }
}

/// WebSocket upgrade handler mounted at `GET /api/session/ws`.
///
/// Each connection receives its own isolated `SessionManager` and ephemeral
/// workspace subdirectory under the server's temp root. Closing the WebSocket
/// stops any active emulator process and deletes all uploaded/generated files.
pub async fn ws_session_upgrade(
    ws: WebSocketUpgrade,
    State(server): State<Arc<McpServer>>,
) -> impl IntoResponse {
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_ws_session(socket, server))
}

async fn send_json(socket: &mut WebSocket, val: &Value) -> std::result::Result<(), ()> {
    let text = serde_json::to_string(val).map_err(|_| ())?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

async fn send_reply_ok(
    socket: &mut WebSocket,
    id: Value,
    result: Value,
) -> std::result::Result<(), ()> {
    send_json(
        socket,
        &json!({
            "type": "reply",
            "id": id,
            "ok": true,
            "result": result,
        }),
    )
    .await
}

async fn send_reply_err(
    socket: &mut WebSocket,
    id: Value,
    err: impl Into<String>,
) -> std::result::Result<(), ()> {
    send_json(
        socket,
        &json!({
            "type": "reply",
            "id": id,
            "ok": false,
            "error": err.into(),
        }),
    )
    .await
}

async fn push_active_state_and_frame(
    socket: &mut WebSocket,
    ws_manager: &SessionManager,
    stream_state: &mut SessionStreamState,
) -> std::result::Result<(), ()> {
    let Ok(ctx) = ws_manager.resolve_session_id(None) else {
        return Ok(());
    };
    let snapshot = ctx.handle.snapshot();
    send_json(
        socket,
        &json!({
            "type": "state",
            "snapshot": snapshot,
        }),
    )
    .await?;

    if let Ok(Some(shot)) = ctx.handle.screenshot(None) {
        stream_state.last_generation = Some(shot.generation);
        socket
            .send(Message::Binary(shot.png.into()))
            .await
            .map_err(|_| ())?;
    }
    Ok(())
}

async fn handle_ws_session(mut socket: WebSocket, server: Arc<McpServer>) {
    let _active_guard = ActiveWsGuard::new(Arc::clone(server.active_ws_sessions()));
    let ws_session_id = next_ws_session_id();
    let ws_config = server.sessions().config().clone();
    let ws_manager = Arc::new(SessionManager::new_in_parent(
        ws_config,
        server.temp_root(),
        "ws",
    ));
    let mut stream_state = SessionStreamState::new();

    let welcome = json!({
        "type": "welcome",
        "ws_session_id": ws_session_id,
        "workspace_dir": ws_manager.workspace_dir().display().to_string(),
    });
    if send_json(&mut socket, &welcome).await.is_err() {
        ws_manager.stop_all().await;
        return;
    }

    let mut frame_tick = tokio::time::interval(Duration::from_millis(16));
    frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut state_tick = tokio::time::interval(Duration::from_millis(100));
    state_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = frame_tick.tick() => {
                if let Ok(ctx) = ws_manager.resolve_session_id(None) {
                    if stream_state.last_session_id.as_deref() != Some(ctx.session_id.as_str()) {
                        stream_state.reset_machine_tracking(Some(ctx.session_id.clone()));
                    }
                    if let Some(disp) = ctx.handle.snapshot().display
                        && stream_state.last_generation != Some(disp.generation)
                        && let Ok(Some(shot)) = ctx.handle.screenshot(None)
                    {
                        stream_state.last_generation = Some(shot.generation);
                        if socket.send(Message::Binary(shot.png.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            _ = state_tick.tick() => {
                if let Ok(ctx) = ws_manager.resolve_session_id(None) {
                    if stream_state.last_session_id.as_deref() != Some(ctx.session_id.as_str()) {
                        stream_state.reset_machine_tracking(Some(ctx.session_id.clone()));
                    }
                    let snapshot = ctx.handle.snapshot();
                    let state_msg = json!({
                        "type": "state",
                        "snapshot": snapshot,
                    });
                    if send_json(&mut socket, &state_msg).await.is_err() {
                        break;
                    }
                    let status = ctx.status();
                    if matches!(status, SessionStatus::Exited | SessionStatus::Failed { .. })
                        && !stream_state.exited_notified
                    {
                        stream_state.exited_notified = true;
                        let crash = ctx.last_crash();
                        let exit_msg = json!({
                            "type": "session_exited",
                            "status": status,
                            "crash": crash,
                        });
                        if send_json(&mut socket, &exit_msg).await.is_err() {
                            break;
                        }
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        let Some(ref mut stream) = stream_state.active_stream else {
                            if send_reply_err(
                                &mut socket,
                                Value::Null,
                                "unexpected binary frame without upload_begin",
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                            continue;
                        };
                        let next_total = stream.bytes_written.saturating_add(bytes.len() as u64);
                        if next_total > MAX_UPLOAD_BYTES as u64 {
                            if let Some(aborted) = stream_state.active_stream.take() {
                                aborted.abort_and_remove().await;
                            }
                            if send_reply_err(
                                &mut socket,
                                Value::Null,
                                format!(
                                    "streaming upload exceeds maximum size of {} bytes",
                                    MAX_UPLOAD_BYTES
                                ),
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        if let Err(e) = stream.file.write_all(&bytes).await {
                            if let Some(aborted) = stream_state.active_stream.take() {
                                aborted.abort_and_remove().await;
                            }
                            if send_reply_err(
                                &mut socket,
                                Value::Null,
                                format!("failed to write upload chunk: {e}"),
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        stream.bytes_written = next_total;
                    }
                    Some(Ok(Message::Text(text))) => {
                        let parsed: Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(e) => {
                                if send_reply_err(
                                    &mut socket,
                                    Value::Null,
                                    format!("invalid JSON message: {e}"),
                                )
                                .await
                                .is_err()
                                {
                                    break;
                                }
                                continue;
                            }
                        };
                        let id = parsed.get("id").cloned().unwrap_or(Value::Null);
                        let op = parsed
                            .get("op")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if op.is_empty() {
                            if send_reply_err(&mut socket, id, "missing 'op' field").await.is_err() {
                                break;
                            }
                            continue;
                        }

                        let is_start = op == "start";
                        match dispatch_op(&ws_manager, &mut stream_state, &op, &parsed).await {
                            Ok(result) => {
                                if send_reply_ok(&mut socket, id, result).await.is_err() {
                                    break;
                                }
                                if is_start
                                    && push_active_state_and_frame(
                                        &mut socket,
                                        &ws_manager,
                                        &mut stream_state,
                                    )
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(e) => {
                                if send_reply_err(&mut socket, id, format!("{e:#}")).await.is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
        }
    }

    if let Some(aborted) = stream_state.active_stream.take() {
        aborted.abort_and_remove().await;
    }
    ws_manager.stop_all().await;
}

fn opt_str<'a>(val: &'a Value, key: &str) -> Option<&'a str> {
    val.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn req_str<'a>(val: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(val, key).ok_or_else(|| anyhow!("missing required string field '{key}'"))
}

fn decode_base64_capped(b64: &str, field: &str) -> Result<Vec<u8>> {
    let bytes = BASE64_STANDARD
        .decode(b64.trim())
        .with_context(|| format!("invalid base64 in '{field}'"))?;
    if bytes.len() > MAX_UPLOAD_BYTES {
        bail!(
            "'{field}' decoded size ({} bytes) exceeds limit of {} bytes",
            bytes.len(),
            MAX_UPLOAD_BYTES
        );
    }
    Ok(bytes)
}

fn parse_artifact_kind(val: &Value) -> Result<Option<ArtifactKind>> {
    match opt_str(val, "kind") {
        Some(s) => Ok(Some(ArtifactKind::from_str(s)?)),
        None => Ok(None),
    }
}

fn resolve_sd_target(
    ws_manager: &SessionManager,
    upload_id: Option<&str>,
) -> Result<Option<(PathBuf, Option<String>)>> {
    if let Some(uid) = upload_id {
        let rec = ws_manager
            .artifacts()
            .get(uid)
            .ok_or_else(|| anyhow!("SD artifact '{uid}' not found"))?;
        return Ok(Some((rec.path, Some(rec.id))));
    }
    if let Ok(ctx) = ws_manager.resolve_session_id(None)
        && let Some(path) = ctx.sd_image()
    {
        return Ok(Some((path, ctx.sd_upload_id())));
    }
    Ok(None)
}

async fn dispatch_op(
    ws_manager: &Arc<SessionManager>,
    stream_state: &mut SessionStreamState,
    op: &str,
    msg: &Value,
) -> Result<Value> {
    match op {
        "ping" => Ok(json!({ "pong": true })),

        "upload" => {
            let filename = req_str(msg, "filename")?;
            let kind = parse_artifact_kind(msg)?;
            let data_b64 = msg
                .get("data_base64")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing required string field 'data_base64'"))?;
            let bytes = decode_base64_capped(data_b64, "data_base64")?;
            let rec = ws_manager.artifacts().store_bytes(filename, kind, &bytes)?;
            serde_json::to_value(rec).context("serialize ArtifactRecord")
        }

        "upload_begin" => {
            let filename = req_str(msg, "filename")?;
            let kind = parse_artifact_kind(msg)?;
            if let Some(prev) = stream_state.active_stream.take() {
                prev.abort_and_remove().await;
            }
            let (upload_id, safe_filename, resolved_kind, dest_path) = ws_manager
                .artifacts()
                .allocate_stream_target(filename, kind)?;
            let file = tokio::fs::File::create(&dest_path)
                .await
                .with_context(|| format!("failed to create upload file {}", dest_path.display()))?;
            let reply = json!({
                "upload_id": upload_id,
                "filename": safe_filename,
                "kind": resolved_kind,
            });
            stream_state.active_stream = Some(ActiveStreamUpload {
                upload_id,
                safe_filename,
                kind: resolved_kind,
                dest_path,
                file,
                bytes_written: 0,
            });
            Ok(reply)
        }

        "upload_finish" => {
            let upload_id = req_str(msg, "upload_id")?;
            let Some(stream) = stream_state.active_stream.as_ref() else {
                bail!("no active streaming upload to finish");
            };
            if stream.upload_id != upload_id {
                bail!(
                    "upload_id mismatch: active stream is '{}', got '{upload_id}'",
                    stream.upload_id
                );
            }
            let mut stream = stream_state.active_stream.take().unwrap();
            if let Err(e) = stream.file.flush().await {
                stream.abort_and_remove().await;
                return Err(e).context("failed to flush streaming upload");
            }
            if let Err(e) = stream.file.shutdown().await {
                stream.abort_and_remove().await;
                return Err(e).context("failed to close streaming upload");
            }
            drop(stream.file);
            let rec = ws_manager.artifacts().commit_stream_target(
                stream.upload_id,
                stream.safe_filename,
                stream.kind,
                stream.dest_path,
                stream.bytes_written,
            )?;
            serde_json::to_value(rec).context("serialize ArtifactRecord")
        }

        "list_uploads" => {
            let kind = parse_artifact_kind(msg)?;
            let uploads = ws_manager.artifacts().list(kind);
            Ok(json!({ "uploads": uploads }))
        }

        "delete_upload" => {
            let upload_id = req_str(msg, "upload_id")?;
            if stream_state
                .active_stream
                .as_ref()
                .is_some_and(|s| s.upload_id == upload_id)
                && let Some(aborted) = stream_state.active_stream.take()
            {
                aborted.abort_and_remove().await;
            }
            ws_manager.artifacts().delete(upload_id)?;
            Ok(json!({ "ok": true }))
        }

        "sd_create" => {
            let name = opt_str(msg, "name").map(ToOwned::to_owned);
            let size_mb = msg
                .get("size_mb")
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .unwrap_or(sdcard::DEFAULT_SIZE_MB);
            let artifacts = Arc::clone(ws_manager.artifacts());
            let rec = tokio::task::spawn_blocking(move || {
                artifacts.create_sd_image(name.as_deref(), size_mb)
            })
            .await
            .context("sd_create task panicked")??;
            serde_json::to_value(rec).context("serialize ArtifactRecord")
        }

        "sd_attach" => {
            let upload_id = opt_str(msg, "upload_id");
            let create_size_mb = msg
                .get("create_size_mb")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            let remount = msg.get("remount").and_then(Value::as_bool).unwrap_or(true);
            let (path, resolved_uid) = ws_manager
                .attach_or_remount_sd(None, upload_id, create_size_mb, remount)
                .await?;
            Ok(json!({
                "ok": true,
                "sd_upload_id": resolved_uid,
                "sd_image": path.display().to_string(),
            }))
        }

        "sd_list" => {
            let upload_id = opt_str(msg, "upload_id");
            let path = opt_str(msg, "path").unwrap_or("/").to_string();
            let recursive = msg
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some((img_path, resolved_uid)) = resolve_sd_target(ws_manager, upload_id)? else {
                return Ok(json!({
                    "attached": false,
                    "sd_upload_id": Value::Null,
                    "path": path,
                    "entries": [],
                }));
            };
            let path_clone = path.clone();
            let entries = tokio::task::spawn_blocking(move || {
                if recursive {
                    sdcard::list_recursive(&img_path, &path_clone)
                } else {
                    sdcard::list_dir(&img_path, &path_clone)
                }
            })
            .await
            .context("sd_list task panicked")??;
            Ok(json!({
                "attached": true,
                "sd_upload_id": resolved_uid,
                "path": path,
                "entries": entries,
            }))
        }

        "sd_read" => {
            let upload_id = opt_str(msg, "upload_id");
            let path = req_str(msg, "path")?.to_string();
            let (img_path, _uid) = resolve_sd_target(ws_manager, upload_id)?
                .ok_or_else(|| anyhow!("no SD card image attached and no upload_id provided"))?;
            let bytes = tokio::task::spawn_blocking(move || sdcard::read_file(&img_path, &path))
                .await
                .context("sd_read task panicked")??;
            let size = bytes.len();
            Ok(json!({
                "path": req_str(msg, "path")?,
                "size": size,
                "data_base64": BASE64_STANDARD.encode(&bytes),
            }))
        }

        "sd_write" => {
            let upload_id = opt_str(msg, "upload_id");
            let path = req_str(msg, "path")?.to_string();
            let data_b64 = msg
                .get("data_base64")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing required string field 'data_base64'"))?;
            let bytes = decode_base64_capped(data_b64, "data_base64")?;
            let remount = msg.get("remount").and_then(Value::as_bool).unwrap_or(true);

            let (img_path, resolved_uid, attached_to_session) =
                if let Some((p, uid)) = resolve_sd_target(ws_manager, upload_id)? {
                    let is_active_sd = ws_manager
                        .resolve_session_id(None)
                        .ok()
                        .and_then(|ctx| ctx.sd_image())
                        .is_some_and(|sp| sp == p);
                    (p, uid, is_active_sd)
                } else if ws_manager.resolve_session_id(None).is_ok() {
                    let (p, uid) = ws_manager
                        .attach_or_remount_sd(None, None, Some(sdcard::DEFAULT_SIZE_MB), false)
                        .await?;
                    (p, uid, true)
                } else {
                    bail!("no SD card image attached and no upload_id provided");
                };

            let size = bytes.len();
            let path_for_task = path.clone();
            tokio::task::spawn_blocking(move || {
                sdcard::write_file(&img_path, &path_for_task, &bytes)
            })
            .await
            .context("sd_write task panicked")??;
            if let Some(ref uid) = resolved_uid {
                ws_manager.artifacts().refresh_size(uid);
            }
            if remount && attached_to_session {
                let _ = ws_manager.remount_sd_if_live(None).await;
            }
            Ok(json!({
                "ok": true,
                "path": path,
                "size": size,
                "sd_upload_id": resolved_uid,
            }))
        }

        "sd_mkdir" => {
            let upload_id = opt_str(msg, "upload_id");
            let path = req_str(msg, "path")?.to_string();
            let remount = msg.get("remount").and_then(Value::as_bool).unwrap_or(true);
            let (img_path, resolved_uid) = resolve_sd_target(ws_manager, upload_id)?
                .ok_or_else(|| anyhow!("no SD card image attached and no upload_id provided"))?;
            let is_active_sd = ws_manager
                .resolve_session_id(None)
                .ok()
                .and_then(|ctx| ctx.sd_image())
                .is_some_and(|sp| sp == img_path);
            let path_for_task = path.clone();
            tokio::task::spawn_blocking(move || sdcard::mkdir(&img_path, &path_for_task))
                .await
                .context("sd_mkdir task panicked")??;
            if let Some(ref uid) = resolved_uid {
                ws_manager.artifacts().refresh_size(uid);
            }
            if remount && is_active_sd {
                let _ = ws_manager.remount_sd_if_live(None).await;
            }
            Ok(json!({
                "ok": true,
                "path": path,
            }))
        }

        "sd_delete" => {
            let upload_id = opt_str(msg, "upload_id");
            let path = req_str(msg, "path")?.to_string();
            let remount = msg.get("remount").and_then(Value::as_bool).unwrap_or(true);
            let (img_path, resolved_uid) = resolve_sd_target(ws_manager, upload_id)?
                .ok_or_else(|| anyhow!("no SD card image attached and no upload_id provided"))?;
            let is_active_sd = ws_manager
                .resolve_session_id(None)
                .ok()
                .and_then(|ctx| ctx.sd_image())
                .is_some_and(|sp| sp == img_path);
            let path_for_task = path.clone();
            tokio::task::spawn_blocking(move || sdcard::delete(&img_path, &path_for_task))
                .await
                .context("sd_delete task panicked")??;
            if let Some(ref uid) = resolved_uid {
                ws_manager.artifacts().refresh_size(uid);
            }
            if remount && is_active_sd {
                let _ = ws_manager.remount_sd_if_live(None).await;
            }
            Ok(json!({
                "ok": true,
                "path": path,
            }))
        }

        "start" => {
            // Stop any prior running machine on this WS first while preserving uploads.
            let _ = ws_manager.stop_session_preserve_uploads(None).await;
            stream_state.reset_machine_tracking(None);

            let extra_args = msg
                .get("extra_args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();

            let req = StartMachineRequest {
                board: opt_str(msg, "board").map(ToOwned::to_owned),
                board_toml: opt_str(msg, "board_toml").map(ToOwned::to_owned),
                firmware_upload_id: opt_str(msg, "firmware_upload_id").map(ToOwned::to_owned),
                elf_upload_id: opt_str(msg, "elf_upload_id").map(ToOwned::to_owned),
                efuse_upload_id: opt_str(msg, "efuse_upload_id").map(ToOwned::to_owned),
                sd_upload_id: opt_str(msg, "sd_upload_id").map(ToOwned::to_owned),
                gdb_port: msg
                    .get("gdb_port")
                    .and_then(Value::as_u64)
                    .map(|v| v as u16),
                gdb_halt: msg
                    .get("gdb_halt")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                net: opt_str(msg, "net").map(ToOwned::to_owned),
                wifi_ssid: opt_str(msg, "wifi_ssid").map(ToOwned::to_owned),
                wifi_password: opt_str(msg, "wifi_password").map(ToOwned::to_owned),
                connect_cosim: msg
                    .get("connect_cosim")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                cosim_tcp: opt_str(msg, "cosim_tcp").map(ToOwned::to_owned),
                control_tcp: opt_str(msg, "control_tcp").map(ToOwned::to_owned),
                extra_args,
                ..Default::default()
            };

            let summary = ws_manager.start_session(req).await?;
            stream_state.reset_machine_tracking(Some(summary.session_id.clone()));
            Ok(json!({
                "ok": true,
                "session_id": summary.session_id,
                "board": summary.board_id,
                "chip": summary.chip,
                "cosim_tcp": summary.cosim_tcp,
                "control_tcp": summary.control_tcp,
                "gdb_port": summary.gdb_port,
                "sd_upload_id": summary.sd_upload_id,
            }))
        }

        "stop" => {
            let _ = ws_manager.stop_session_preserve_uploads(None).await;
            stream_state.reset_machine_tracking(None);
            Ok(json!({ "ok": true }))
        }

        "reset" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let soft = msg.get("soft").and_then(Value::as_bool).unwrap_or(false);
            let cmd = if soft { "reset soft" } else { "reset" };
            let reply = ctx.handle.control_command(cmd).await?;
            Ok(json!({ "ok": true, "reply": reply }))
        }

        "control" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let command = req_str(msg, "command")?;
            let reply = ctx.handle.control_command(command).await?;
            Ok(json!({ "ok": true, "reply": reply }))
        }

        "get_state" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let snapshot = ctx.handle.snapshot();
            serde_json::to_value(snapshot).context("serialize MachineSnapshot")
        }

        "screenshot" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let display_id = opt_str(msg, "display_id");
            let wait_idle = msg
                .get("wait_idle")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let min_generation = msg.get("min_generation").and_then(Value::as_u64);
            let timeout_ms = msg
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(5_000)
                .min(MAX_SCREENSHOT_TIMEOUT_MS);

            let opts = ScreenshotOptions {
                display_id: display_id.map(ToOwned::to_owned),
                wait_idle,
                min_generation,
                timeout_ms,
            };
            let shot = ctx
                .handle
                .capture_screenshot(opts)
                .await?
                .ok_or_else(|| anyhow!("no display available in active session"))?;
            let size_bytes = shot.png.len();
            Ok(json!({
                "board_id": shot.board_id,
                "peripheral_id": shot.peripheral_id,
                "width": shot.width,
                "height": shot.height,
                "kind": shot.kind,
                "shape": shot.shape,
                "rotation": shot.rotation,
                "generation": shot.generation,
                "refresh_count": shot.refresh_count,
                "busy": shot.busy,
                "sim_time_ns": shot.sim_time_ns,
                "mime_type": "image/png",
                "size_bytes": size_bytes,
                "data_base64": BASE64_STANDARD.encode(&shot.png),
            }))
        }

        "get_uart" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let tail = msg.get("tail").and_then(Value::as_u64).map(|v| v as usize);
            let since_line = msg.get("since_line").and_then(Value::as_u64);
            let filter = opt_str(msg, "filter");
            let case_sensitive = msg
                .get("case_sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(query_logs_json(
                &ctx,
                false,
                tail,
                since_line,
                filter,
                case_sensitive,
            ))
        }

        "get_events" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let tail = msg.get("tail").and_then(Value::as_u64).map(|v| v as usize);
            let since_line = msg.get("since_line").and_then(Value::as_u64);
            let filter = opt_str(msg, "filter");
            let case_sensitive = msg
                .get("case_sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(query_logs_json(
                &ctx,
                true,
                tail,
                since_line,
                filter,
                case_sensitive,
            ))
        }

        "get_crash" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let elf_upload_id = opt_str(msg, "elf_upload_id");
            let include_logs = msg
                .get("include_logs")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let full = crash_report_json(ws_manager, &ctx, None, elf_upload_id, include_logs)?;
            Ok(json!({
                "crashed": full["crashed"],
                "crash": full["crash"],
            }))
        }

        "wait_uart" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let pattern = req_str(msg, "pattern")?;
            let since_line = msg.get("since_line").and_then(Value::as_u64);
            let timeout_ms = msg.get("timeout_ms").and_then(Value::as_u64);
            let case_sensitive = msg
                .get("case_sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            wait_for_uart_json(&ctx, pattern, since_line, timeout_ms, case_sensitive).await
        }

        "wait_display" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let display_id = opt_str(msg, "display_id");
            let min_generation = msg.get("min_generation").and_then(Value::as_u64);
            let wait_change = msg
                .get("wait_change")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let wait_idle = msg
                .get("wait_idle")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let timeout_ms = msg.get("timeout_ms").and_then(Value::as_u64);
            wait_for_display_json(
                &ctx,
                display_id,
                min_generation,
                wait_change,
                wait_idle,
                timeout_ms,
            )
            .await
        }

        "touch" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let req = TouchRequest {
                session_id: None,
                peripheral_id: opt_str(msg, "peripheral_id").map(ToOwned::to_owned),
                action: opt_str(msg, "action").map(ToOwned::to_owned),
                x: msg.get("x").and_then(Value::as_u64).map(|v| v as u16),
                y: msg.get("y").and_then(Value::as_u64).map(|v| v as u16),
                id: msg
                    .get("pointer_id")
                    .and_then(Value::as_u64)
                    .map(|v| v as u8),
                duration_ms: msg
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                zone: msg.get("zone").and_then(Value::as_u64).map(|v| v as u8),
                intensity: msg
                    .get("intensity")
                    .and_then(Value::as_u64)
                    .map(|v| v as u8),
            };
            apply_touch_json(&ctx, req)?;
            Ok(json!({ "ok": true }))
        }

        "button" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let req = ButtonRequest {
                session_id: None,
                peripheral_id: Some(req_str(msg, "peripheral_id")?.to_string()),
                action: opt_str(msg, "action").map(ToOwned::to_owned),
                duration_ms: msg
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
            };
            apply_button_json(&ctx, req)?;
            Ok(json!({ "ok": true }))
        }

        "command" => {
            let ctx = ws_manager.resolve_session_id(None)?;
            let peripheral_id = req_str(msg, "peripheral_id")?.to_string();
            let command_val = msg
                .get("command")
                .cloned()
                .ok_or_else(|| anyhow!("missing required field 'command'"))?;
            let command: HostCommand =
                serde_json::from_value(command_val).context("invalid HostCommand")?;
            ctx.send_peripheral_command(peripheral_id, command)?;
            Ok(json!({ "ok": true }))
        }

        other => bail!("unknown operation '{other}'"),
    }
}
