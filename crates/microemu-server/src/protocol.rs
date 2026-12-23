use crate::session::{McpServerConfig, SessionManager};
use crate::skill::{SERVER_INSTRUCTIONS, get_skill_section_for, render_skill};
use crate::tools::{ToolDispatchError, call_tool, tool_definitions};
use crate::uploads::create_server_temp_root;
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_machine::Machine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const PROTOCOL_VERSION_LATEST: &str = "2025-03-26";
pub const PROTOCOL_VERSION_LEGACY: &str = "2024-11-05";

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_RESOURCE_NOT_FOUND: i64 = -32002;
const ERR_INTERNAL: i64 = -32603;

/// RAII guard that removes the server-owned temporary root directory on drop.
#[derive(Debug)]
struct TempRootGuard {
    path: PathBuf,
}

impl Drop for TempRootGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Core transport-independent MCP JSON-RPC 2.0 server.
pub struct McpServer {
    server_temp_root: PathBuf,
    // Declare `sessions` before `temp_root_guard` so the child workspace drops before the root dir.
    sessions: SessionManager,
    temp_root_guard: Option<TempRootGuard>,
    active_ws_sessions: Arc<AtomicUsize>,
}

impl McpServer {
    pub fn new(config: McpServerConfig) -> Self {
        let server_temp_root = create_server_temp_root(config.temp_dir.as_deref())
            .unwrap_or_else(|e| panic!("failed to create server temp root directory: {e:#}"));
        let sessions = SessionManager::new_in_parent(config, &server_temp_root, "mcp");
        Self {
            temp_root_guard: Some(TempRootGuard {
                path: server_temp_root.clone(),
            }),
            server_temp_root,
            sessions,
            active_ws_sessions: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Create a child `McpServer` whose workspace lives strictly inside `server_temp_root`.
    /// Shutting down or dropping this child only removes its own subdirectory, never `server_temp_root`.
    pub fn new_child(config: McpServerConfig, server_temp_root: PathBuf, label: &str) -> Self {
        let sessions = SessionManager::new_in_parent(config, &server_temp_root, label);
        Self {
            server_temp_root,
            sessions,
            temp_root_guard: None,
            active_ws_sessions: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Returns the server-owned temporary root directory containing all ephemeral workspaces.
    pub fn temp_root(&self) -> &Path {
        &self.server_temp_root
    }

    pub fn sessions(&self) -> &SessionManager {
        &self.sessions
    }

    /// Shared counter tracking active connection-scoped WebSocket sessions.
    pub fn active_ws_sessions(&self) -> &Arc<AtomicUsize> {
        &self.active_ws_sessions
    }

    /// Current number of active connection-scoped WebSocket sessions.
    pub fn active_ws_session_count(&self) -> usize {
        self.active_ws_sessions.load(Ordering::Relaxed)
    }

    /// Attach an offline `Machine` as a managed session (useful for tests & offline inspection).
    pub async fn attach_offline_session(
        &self,
        session_id: Option<String>,
        machine: Machine,
    ) -> Result<String> {
        self.sessions
            .attach_offline_session(session_id, machine)
            .await
    }

    /// Stop all running emulator sessions cleanly and remove the server-owned temp root if owned.
    pub async fn shutdown(&self) {
        self.sessions.stop_all().await;
        if let Some(guard) = &self.temp_root_guard {
            let _ = std::fs::remove_dir_all(&guard.path);
        }
    }

    /// Parse and handle a raw JSON-RPC payload string (single object or batch array).
    /// Returns `None` if all messages were notifications requiring no reply.
    pub async fn handle_raw_json(&self, raw: &str) -> Option<Value> {
        let value: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                return Some(jsonrpc_error(
                    Value::Null,
                    ERR_PARSE,
                    format!("Parse error: {e}"),
                ));
            }
        };
        self.handle_value(value).await
    }

    /// Handle a parsed JSON-RPC 2.0 value (single request/notification or batch array).
    pub async fn handle_value(&self, value: Value) -> Option<Value> {
        match value {
            Value::Array(items) => {
                if items.is_empty() {
                    return Some(jsonrpc_error(
                        Value::Null,
                        ERR_INVALID_REQUEST,
                        "Invalid Request: empty JSON-RPC batch",
                    ));
                }
                let mut replies = Vec::new();
                for item in items {
                    if let Some(reply) = self.handle_single(item).await {
                        replies.push(reply);
                    }
                }
                if replies.is_empty() {
                    None
                } else {
                    Some(Value::Array(replies))
                }
            }
            other => self.handle_single(other).await,
        }
    }

    async fn handle_single(&self, value: Value) -> Option<Value> {
        let Some(obj) = value.as_object() else {
            return Some(jsonrpc_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "Invalid Request: expected JSON object",
            ));
        };

        let id = obj.get("id").cloned();
        let method = match obj.get("method").and_then(Value::as_str) {
            Some(m) => m,
            None => {
                // JSON-RPC 2.0 responses contain `result` or `error` without `method`: ignore them.
                if obj.contains_key("result") || obj.contains_key("error") {
                    return None;
                }
                return Some(jsonrpc_error(
                    id.unwrap_or(Value::Null),
                    ERR_INVALID_REQUEST,
                    "Invalid Request: missing 'method'",
                ));
            }
        };

        // Notifications never produce a response.
        if matches!(
            method,
            "notifications/initialized" | "notifications/cancelled" | "notifications/roots/list_changed"
        ) || id.is_none()
        {
            return None;
        }

        let req_id = id.unwrap();
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        let reply = match method {
            "initialize" => self.handle_initialize(req_id, &params),
            "ping" => jsonrpc_ok(req_id, json!({})),
            "tools/list" => jsonrpc_ok(
                req_id,
                json!({ "tools": tool_definitions(self.sessions.allow_uploads()) }),
            ),
            "tools/call" => self.handle_tools_call(req_id, params).await,
            "resources/list" => self.handle_resources_list(req_id),
            "resources/read" => self.handle_resources_read(req_id, &params).await,
            "prompts/list" => self.handle_prompts_list(req_id),
            "prompts/get" => self.handle_prompts_get(req_id, &params),
            unknown => jsonrpc_error(
                req_id,
                ERR_METHOD_NOT_FOUND,
                format!("Method not found: {unknown}"),
            ),
        };

        Some(reply)
    }

    fn handle_initialize(&self, id: Value, params: &Value) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION_LATEST);

        let negotiated = match requested {
            PROTOCOL_VERSION_LEGACY => PROTOCOL_VERSION_LEGACY,
            _ => PROTOCOL_VERSION_LATEST,
        };

        jsonrpc_ok(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {},
                    "resources": {},
                    "prompts": {}
                },
                "serverInfo": {
                    "name": "microemu",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": SERVER_INSTRUCTIONS
            }),
        )
    }

    async fn handle_tools_call(&self, id: Value, params: Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: tools/call requires string 'name'",
            );
        };
        let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

        match call_tool(&self.sessions, name, arguments).await {
            Ok(outcome) => jsonrpc_ok(id, outcome.to_mcp_value()),
            Err(ToolDispatchError::UnknownTool(tool_name)) => jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                format!("Unknown tool: '{tool_name}'"),
            ),
        }
    }

    fn handle_resources_list(&self, id: Value) -> Value {
        jsonrpc_ok(
            id,
            json!({
                "resources": [
                    {
                        "uri": "skill://microemu/SKILL.md",
                        "name": "microemu Agent Skill",
                        "description": "Complete guide for configuring board TOMLs, running ESP32 firmware, inspecting displays/peripherals, and debugging via microemu MCP tools.",
                        "mimeType": "text/markdown"
                    },
                    {
                        "uri": "microemu://boards",
                        "name": "Available Boards",
                        "description": "JSON list of all discovered declarative board TOML definitions.",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "microemu://sessions",
                        "name": "Emulator Sessions",
                        "description": "JSON summary of all active and managed emulator sessions.",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "microemu://session/active/state",
                        "name": "Active Session State",
                        "description": "JSON MachineSnapshot of the currently active emulator session.",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "microemu://session/active/screenshot.png",
                        "name": "Active Session Screenshot",
                        "description": "PNG screenshot of the primary display in the currently active emulator session.",
                        "mimeType": "image/png"
                    }
                ]
            }),
        )
    }

    async fn handle_resources_read(&self, id: Value, params: &Value) -> Value {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: resources/read requires string 'uri'",
            );
        };

        match uri {
            "skill://microemu/SKILL.md" => jsonrpc_ok(
                id,
                json!({
                    "contents": [
                        {
                            "uri": uri,
                            "mimeType": "text/markdown",
                            "text": render_skill(self.sessions.allow_uploads())
                        }
                    ]
                }),
            ),
            "microemu://boards" => {
                let boards_dir = self.sessions.resolve_boards_dir();
                match self.sessions.discover_all_boards() {
                    Ok(discovered) => {
                        let boards: Vec<Value> = discovered
                            .into_iter()
                            .map(|(path, cfg)| {
                                json!({
                                    "id": cfg.board.id,
                                    "name": cfg.board.name,
                                    "manufacturer": cfg.board.manufacturer,
                                    "chip": cfg.soc.chip,
                                    "peripherals_count": cfg.peripherals.len(),
                                    "path": path.display().to_string(),
                                })
                            })
                            .collect();
                        let text = serde_json::to_string_pretty(&json!({
                            "boards_dir": boards_dir.display().to_string(),
                            "boards": boards,
                        }))
                        .unwrap_or_else(|_| "{}".to_string());
                        jsonrpc_ok(
                            id,
                            json!({
                                "contents": [
                                    {
                                        "uri": uri,
                                        "mimeType": "application/json",
                                        "text": text
                                    }
                                ]
                            }),
                        )
                    }
                    Err(e) => jsonrpc_error(
                        id,
                        ERR_INTERNAL,
                        format!("Failed to list boards: {e:#}"),
                    ),
                }
            }
            "microemu://sessions" => {
                let (active, sessions) = self.sessions.list_sessions().await;
                let text = serde_json::to_string_pretty(&json!({
                    "active_session": active,
                    "count": sessions.len(),
                    "sessions": sessions,
                }))
                .unwrap_or_else(|_| "{}".to_string());
                jsonrpc_ok(
                    id,
                    json!({
                        "contents": [
                            {
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": text
                            }
                        ]
                    }),
                )
            }
            "microemu://session/active/state" => match self.sessions.get_session(None).await {
                Ok(ctx) => {
                    let snap = ctx.handle.snapshot();
                    let text = serde_json::to_string_pretty(&snap)
                        .unwrap_or_else(|_| "{}".to_string());
                    jsonrpc_ok(
                        id,
                        json!({
                            "contents": [
                                {
                                    "uri": uri,
                                    "mimeType": "application/json",
                                    "text": text
                                }
                            ]
                        }),
                    )
                }
                Err(e) => jsonrpc_error(id, ERR_RESOURCE_NOT_FOUND, format!("{e:#}")),
            },
            "microemu://session/active/screenshot.png" => {
                match self.sessions.get_session(None).await {
                    Ok(ctx) => match ctx.handle.screenshot(None) {
                        Ok(Some(shot)) => jsonrpc_ok(
                            id,
                            json!({
                                "contents": [
                                    {
                                        "uri": uri,
                                        "mimeType": "image/png",
                                        "blob": BASE64_STANDARD.encode(&shot.png)
                                    }
                                ]
                            }),
                        ),
                        Ok(None) => jsonrpc_error(
                            id,
                            ERR_RESOURCE_NOT_FOUND,
                            format!(
                                "No primary display available in active session '{}'",
                                ctx.session_id
                            ),
                        ),
                        Err(e) => jsonrpc_error(
                            id,
                            ERR_INTERNAL,
                            format!("Failed to encode screenshot: {e:#}"),
                        ),
                    },
                    Err(e) => jsonrpc_error(id, ERR_RESOURCE_NOT_FOUND, format!("{e:#}")),
                }
            }
            other => jsonrpc_error(
                id,
                ERR_RESOURCE_NOT_FOUND,
                format!("Resource not found: '{other}'"),
            ),
        }
    }

    fn handle_prompts_list(&self, id: Value) -> Value {
        jsonrpc_ok(
            id,
            json!({
                "prompts": [
                    {
                        "name": "microemu-skill",
                        "description": "Load the microemu Agent Skill instructions for configuring boards, running ESP32 firmware, and debugging.",
                        "arguments": [
                            {
                                "name": "topic",
                                "description": "Optional topic filter: 'all', 'overview', 'configure', 'run', or 'debug'.",
                                "required": false
                            }
                        ]
                    }
                ]
            }),
        )
    }

    fn handle_prompts_get(&self, id: Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: prompts/get requires string 'name'",
            );
        };
        if name != "microemu-skill" {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                format!("Unknown prompt: '{name}'"),
            );
        }

        let topic = params
            .get("arguments")
            .and_then(|a| a.get("topic"))
            .and_then(Value::as_str);
        let text = get_skill_section_for(topic, self.sessions.allow_uploads());

        jsonrpc_ok(
            id,
            json!({
                "description": "microemu Agent Skill guide",
                "messages": [
                    {
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": text
                        }
                    }
                ]
            }),
        )
    }
}

/// Returns true if a parsed JSON-RPC payload contains an `initialize` request.
pub fn contains_initialize_request(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.get("method").and_then(Value::as_str) == Some("initialize"),
        Value::Array(items) => items.iter().any(contains_initialize_request),
        _ => false,
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}
