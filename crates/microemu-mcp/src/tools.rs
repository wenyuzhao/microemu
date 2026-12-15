use crate::session::{SessionManager, SessionStatus, StartMachineRequest};
use crate::skill::get_skill_section;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_config::{discover_boards, load_board_file, parse_board_toml, validate_board};
use microemu_core::{CpuBackendRegistry, HostCommand};
use microemu_machine::{Machine, ScreenshotOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_WAIT_TIMEOUT_MS: u64 = 60_000;

/// Successful or failed MCP `tools/call` payload.
#[derive(Debug)]
pub struct ToolCallOutcome {
    pub content: Vec<Value>,
    pub is_error: bool,
}

impl ToolCallOutcome {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![json!({
                "type": "text",
                "text": text.into(),
            })],
            is_error: false,
        }
    }

    pub fn json_pretty(val: &Value) -> Self {
        let text = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
        Self::text(text)
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            content: vec![json!({
                "type": "text",
                "text": msg.into(),
            })],
            is_error: true,
        }
    }

    pub fn to_mcp_value(&self) -> Value {
        let mut obj = json!({
            "content": self.content,
        });
        if self.is_error {
            obj["isError"] = json!(true);
        }
        obj
    }
}

/// Errors that distinguish protocol-level tool lookup errors from tool execution errors.
pub enum ToolDispatchError {
    UnknownTool(String),
}

/// Return the MCP `tools/list` definitions for all 20 tools.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "get_skill",
            "description": "Return the shipped microemu Agent Skill documentation (SKILL.md), covering quick workflow, board TOML configuration, running firmware, and debugging.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "section": {
                        "type": "string",
                        "enum": ["all", "overview", "configure", "run", "debug"],
                        "description": "Optional section to retrieve (default: 'all')."
                    }
                }
            }
        }),
        json!({
            "name": "list_boards",
            "description": "List all discovered declarative TOML board configurations available to microemu.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "list_cpus",
            "description": "List all registered CPU / SoC backends and their hardware capabilities.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "inspect_board",
            "description": "Validate a board configuration by ID or .toml file path and return its complete bus, storage, display, and peripheral layout.",
            "inputSchema": {
                "type": "object",
                "required": ["board"],
                "properties": {
                    "board": {
                        "type": "string",
                        "description": "Board ID (e.g. 'm5stopwatch', 'm5papermono') or path to a .toml file."
                    }
                }
            }
        }),
        json!({
            "name": "validate_board_config",
            "description": "Parse and validate a board TOML configuration from a file path or inline TOML content, optionally saving it to disk if valid.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to an existing board .toml file to validate."
                    },
                    "toml_content": {
                        "type": "string",
                        "description": "Inline board TOML string to validate."
                    },
                    "save_path": {
                        "type": "string",
                        "description": "Optional file path to write the validated TOML configuration to."
                    }
                }
            }
        }),
        json!({
            "name": "start_machine",
            "description": "Launch a full emulated ESP32 machine session with esp-emu and virtual peripherals. Auto-allocates free local TCP ports when omitted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "board": {
                        "type": "string",
                        "description": "Board ID (e.g. 'm5stopwatch') or path to a .toml board file."
                    },
                    "board_toml": {
                        "type": "string",
                        "description": "Inline board TOML content (alternative to 'board')."
                    },
                    "firmware": {
                        "type": "string",
                        "description": "Path to merged flash firmware image (.bin or .hex)."
                    },
                    "elf": {
                        "type": "string",
                        "description": "Optional application .elf file for backtrace/GDB symbols."
                    },
                    "efuse": {
                        "type": "string",
                        "description": "Optional eFuse binary file."
                    },
                    "sd_image": {
                        "type": "string",
                        "description": "Optional raw SD card image file."
                    },
                    "esp_emu": {
                        "type": "string",
                        "description": "Optional path to esp-emu binary (defaults to configured esp-emu / ~/.local/bin/esp-emu)."
                    },
                    "cosim_tcp": {
                        "type": "string",
                        "description": "Optional TCP address for esp-emu --cosim-tcp (auto-allocated if omitted)."
                    },
                    "connect_cosim": {
                        "type": "boolean",
                        "description": "If true, connect to an already-running esp-emu --cosim-tcp instead of spawning one."
                    },
                    "control_tcp": {
                        "type": "string",
                        "description": "Optional TCP address for esp-emu --control-tcp (auto-allocated if omitted when spawning)."
                    },
                    "ui_addr": {
                        "type": "string",
                        "description": "Optional Web UI bind address (e.g. '127.0.0.1:0' or '127.0.0.1:8080'; 'none' disables)."
                    },
                    "gdb_port": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 65535,
                        "description": "Optional GDB server port (0 auto-allocates a free port)."
                    },
                    "gdb_halt": {
                        "type": "boolean",
                        "description": "Halt CPU on reset until GDB connects."
                    },
                    "net": {
                        "type": "string",
                        "description": "Optional network backend passed to esp-emu --net (e.g. 'user')."
                    },
                    "wifi_ssid": {
                        "type": "string",
                        "description": "Optional Wi-Fi AP SSID."
                    },
                    "wifi_password": {
                        "type": "string",
                        "description": "Optional Wi-Fi AP password."
                    },
                    "extra_args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Extra CLI arguments forwarded verbatim to esp-emu."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional custom session identifier."
                    }
                }
            }
        }),
        json!({
            "name": "list_sessions",
            "description": "List all active and managed emulator sessions along with ports, Web UI URLs, and status.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "stop_machine",
            "description": "Stop an emulator session (defaults to the active session) and clean up its tasks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    }
                }
            }
        }),
        json!({
            "name": "reset_machine",
            "description": "Reset the emulated ESP32 chip (hard reset by default, or soft reset with soft=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "soft": {
                        "type": "boolean",
                        "description": "Perform a soft reset if true (default: false)."
                    }
                }
            }
        }),
        json!({
            "name": "control_command",
            "description": "Send a raw command over esp-emu --control-tcp (e.g. 'ping', 'en low', 'en high', 'sd eject', 'sd insert ...').",
            "inputSchema": {
                "type": "object",
                "required": ["command"],
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "command": {
                        "type": "string",
                        "description": "Control command string."
                    }
                }
            }
        }),
        json!({
            "name": "screenshot",
            "description": "Capture a PNG screenshot of a board display, returning JSON metadata and (by default) an MCP native PNG image content block.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "display_id": {
                        "type": "string",
                        "description": "Optional display peripheral ID (defaults to primary display)."
                    },
                    "wait_idle": {
                        "type": "boolean",
                        "description": "Wait for e-paper/display refresh to become idle before capturing."
                    },
                    "min_generation": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Wait until the display frame generation is at least this value."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 60000,
                        "description": "Wait timeout in milliseconds when wait_idle or min_generation is set (default: 5000)."
                    },
                    "save_path": {
                        "type": "string",
                        "description": "Optional filesystem path where the PNG screenshot will also be saved."
                    },
                    "include_image": {
                        "type": "boolean",
                        "description": "Include base64 PNG image content block in the MCP response (default: true)."
                    }
                }
            }
        }),
        json!({
            "name": "get_state",
            "description": "Inspect the current machine snapshot (display metadata, peripheral states, simulation time, and optional UART/event logs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "peripheral_id": {
                        "type": "string",
                        "description": "Optional peripheral ID to filter to a single peripheral."
                    },
                    "include_uart": {
                        "type": "boolean",
                        "description": "Include recent UART log lines (default: false)."
                    },
                    "include_events": {
                        "type": "boolean",
                        "description": "Include recent peripheral event log lines (default: false)."
                    },
                    "uart_tail": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Number of recent UART lines to include when include_uart=true (default: 50)."
                    },
                    "event_tail": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Number of recent event lines to include when include_events=true (default: 50)."
                    },
                    "include_stderr": {
                        "type": "boolean",
                        "description": "Include recent esp-emu stderr lines (default: false)."
                    },
                    "stderr_tail": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Number of recent stderr lines to include when include_stderr=true (default: 50)."
                    }
                }
            }
        }),
        json!({
            "name": "get_crash_report",
            "description": "Inspect the latest detected ESP32 firmware crash report (Guru Meditation Error, abort, assert, watchdog, stack canary, or unexpected esp-emu exit), including registers and ELF/DWARF-symbolized stack trace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "elf": {
                        "type": "string",
                        "description": "Optional path to an application ELF binary to (re-)symbolize stack trace addresses on demand."
                    },
                    "include_logs": {
                        "type": "boolean",
                        "description": "Include recent UART and stderr tail lines in the crash report (default: true)."
                    }
                }
            }
        }),
        json!({
            "name": "get_uart_logs",
            "description": "Read UART console output from the emulated firmware with incremental cursor (`since_line`), substring filtering, and tail truncation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "tail": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Return only the last N matched lines."
                    },
                    "since_line": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Zero-based line cursor from previous call's next_line."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Optional substring filter (e.g. 'Guru Meditation', 'E (', 'Backtrace')."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Whether filter matching is case-sensitive (default: false)."
                    }
                }
            }
        }),
        json!({
            "name": "get_event_logs",
            "description": "Read virtual peripheral event logs with incremental cursor (`since_line`), substring filtering, and tail truncation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "tail": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Return only the last N matched lines."
                    },
                    "since_line": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Zero-based line cursor from previous call's next_line."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Optional substring filter."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Whether filter matching is case-sensitive (default: false)."
                    }
                }
            }
        }),
        json!({
            "name": "wait_for_uart",
            "description": "Wait until a UART output line matching `pattern` appears (or timeout expires).",
            "inputSchema": {
                "type": "object",
                "required": ["pattern"],
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "pattern": {
                        "type": "string",
                        "description": "Substring pattern to wait for in UART output."
                    },
                    "since_line": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Only consider lines at or after this zero-based index (default: 0)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 60000,
                        "description": "Maximum wait duration in milliseconds (default: 10000)."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Whether pattern matching is case-sensitive (default: false)."
                    }
                }
            }
        }),
        json!({
            "name": "wait_for_display",
            "description": "Wait for a display to reach a target frame generation, change from its current frame, and/or become idle.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "display_id": {
                        "type": "string",
                        "description": "Optional display peripheral ID (defaults to primary display)."
                    },
                    "min_generation": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Minimum display generation to wait for."
                    },
                    "wait_change": {
                        "type": "boolean",
                        "description": "If true, wait for generation to increment beyond its current value."
                    },
                    "wait_idle": {
                        "type": "boolean",
                        "description": "If true, wait until display busy == false (default: true)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 60000,
                        "description": "Maximum wait duration in milliseconds (default: 10000)."
                    }
                }
            }
        }),
        json!({
            "name": "touch",
            "description": "Inject touch input (tap, down, move, up, or capacitive zone) into the board's touch controller.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "peripheral_id": {
                        "type": "string",
                        "description": "Touch peripheral ID (auto-resolves primary touch controller if omitted)."
                    },
                    "action": {
                        "type": "string",
                        "enum": ["tap", "down", "move", "up", "zone"],
                        "description": "Touch action to inject (default: 'tap')."
                    },
                    "x": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 65535,
                        "description": "X coordinate in pixels (required for tap/down/move)."
                    },
                    "y": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 65535,
                        "description": "Y coordinate in pixels (required for tap/down/move)."
                    },
                    "id": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 255,
                        "description": "Touch finger/slot ID for down/move/up (default: 0)."
                    },
                    "duration_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Tap hold duration in milliseconds for 'tap' (default: 60)."
                    },
                    "zone": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 255,
                        "description": "Capacitive touch zone index for 'zone' (e.g. Si12T 0..2)."
                    },
                    "intensity": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 255,
                        "description": "Touch intensity for 'zone' (default: 255)."
                    }
                }
            }
        }),
        json!({
            "name": "button",
            "description": "Press, release, or click a physical push button peripheral on the board.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "peripheral_id": {
                        "type": "string",
                        "description": "Button peripheral ID (auto-resolves first button peripheral if omitted)."
                    },
                    "action": {
                        "type": "string",
                        "enum": ["click", "press", "release"],
                        "description": "Button action (default: 'click')."
                    },
                    "duration_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Click hold duration in milliseconds for 'click' (default: 80)."
                    }
                }
            }
        }),
        json!({
            "name": "send_peripheral_command",
            "description": "Send any HostCommand JSON object (sensors, battery, LoRa RX, NFC tag, IR NEC, audio tone, camera pattern, touch, button, custom) to a peripheral.",
            "inputSchema": {
                "type": "object",
                "required": ["peripheral_id", "command"],
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "peripheral_id": {
                        "type": "string",
                        "description": "Target peripheral ID on the board."
                    },
                    "command": {
                        "type": "object",
                        "description": "Tagged HostCommand JSON object (must contain 'cmd', e.g. {\"cmd\":\"set_imu\",\"ax\":0,\"ay\":0,\"az\":1,\"gx\":0,\"gy\":0,\"gz\":0})."
                    }
                }
            }
        }),
    ]
}

/// Dispatch an MCP `tools/call` invocation by tool name.
pub async fn call_tool(
    sessions: &SessionManager,
    name: &str,
    arguments: Value,
) -> std::result::Result<ToolCallOutcome, ToolDispatchError> {
    let args = if arguments.is_null() {
        json!({})
    } else {
        arguments
    };

    let result = match name {
        "get_skill" => tool_get_skill(args),
        "list_boards" => tool_list_boards(sessions),
        "list_cpus" => tool_list_cpus(),
        "inspect_board" => tool_inspect_board(sessions, args),
        "validate_board_config" => tool_validate_board_config(args),
        "start_machine" => tool_start_machine(sessions, args).await,
        "list_sessions" => tool_list_sessions(sessions).await,
        "stop_machine" => tool_stop_machine(sessions, args).await,
        "reset_machine" => tool_reset_machine(sessions, args).await,
        "control_command" => tool_control_command(sessions, args).await,
        "screenshot" => tool_screenshot(sessions, args).await,
        "get_state" => tool_get_state(sessions, args).await,
        "get_crash_report" => tool_get_crash_report(sessions, args).await,
        "get_uart_logs" => tool_get_logs(sessions, args, LogKind::Uart).await,
        "get_event_logs" => tool_get_logs(sessions, args, LogKind::Event).await,
        "wait_for_uart" => tool_wait_for_uart(sessions, args).await,
        "wait_for_display" => tool_wait_for_display(sessions, args).await,
        "touch" => tool_touch(sessions, args).await,
        "button" => tool_button(sessions, args).await,
        "send_peripheral_command" => tool_send_peripheral_command(sessions, args).await,
        other => return Err(ToolDispatchError::UnknownTool(other.to_string())),
    };

    Ok(match result {
        Ok(outcome) => outcome,
        Err(err) => ToolCallOutcome::error(format!("{err:#}")),
    })
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T> {
    serde_json::from_value(args).context("invalid tool arguments")
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GetSkillArgs {
    section: Option<String>,
}

fn tool_get_skill(args: Value) -> Result<ToolCallOutcome> {
    let parsed: GetSkillArgs = parse_args(args)?;
    Ok(ToolCallOutcome::text(get_skill_section(
        parsed.section.as_deref(),
    )))
}

fn tool_list_boards(sessions: &SessionManager) -> Result<ToolCallOutcome> {
    let boards_dir = sessions.resolve_boards_dir();
    let discovered = discover_boards(&boards_dir)?;
    let boards: Vec<Value> = discovered
        .into_iter()
        .map(|(path, cfg)| {
            json!({
                "id": cfg.board.id,
                "name": cfg.board.name,
                "manufacturer": cfg.board.manufacturer,
                "model": cfg.board.model,
                "description": cfg.board.description,
                "chip": cfg.soc.chip,
                "flash_mb": cfg.soc.flash_mb,
                "psram_mb": cfg.soc.psram_mb,
                "primary_display": cfg.ui.primary_display,
                "primary_touch": cfg.ui.primary_touch,
                "peripherals_count": cfg.peripherals.len(),
                "storage_count": cfg.storage.len(),
                "path": path.display().to_string(),
            })
        })
        .collect();

    Ok(ToolCallOutcome::json_pretty(&json!({
        "boards_dir": boards_dir.display().to_string(),
        "count": boards.len(),
        "boards": boards,
    })))
}

fn tool_list_cpus() -> Result<ToolCallOutcome> {
    let cpus = CpuBackendRegistry::with_builtins();
    let mut chips: Vec<Value> = cpus
        .supported_chips()
        .into_iter()
        .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
        .collect();
    chips.sort_by(|a, b| {
        a.get("id")
            .and_then(Value::as_str)
            .cmp(&b.get("id").and_then(Value::as_str))
    });

    Ok(ToolCallOutcome::json_pretty(&json!({
        "count": chips.len(),
        "cpus": chips,
    })))
}

#[derive(Debug, Deserialize)]
struct InspectBoardArgs {
    board: String,
}

fn tool_inspect_board(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: InspectBoardArgs = parse_args(args)?;
    let cfg = sessions.resolve_board(&parsed.board)?;
    let cpus = CpuBackendRegistry::with_builtins();
    let machine = Machine::build_offline(cfg.clone(), &cpus)?;
    let snap = machine.handle().snapshot();

    Ok(ToolCallOutcome::json_pretty(&json!({
        "board": cfg.board,
        "soc": cfg.soc,
        "ui": cfg.ui,
        "buses": cfg.buses,
        "storage": cfg.storage,
        "network": cfg.network,
        "display": snap.display,
        "peripherals": snap.peripherals,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ValidateBoardArgs {
    path: Option<String>,
    toml_content: Option<String>,
    save_path: Option<String>,
}

fn tool_validate_board_config(args: Value) -> Result<ToolCallOutcome> {
    let parsed: ValidateBoardArgs = parse_args(args)?;
    let (raw_toml, cfg) = match (&parsed.toml_content, &parsed.path) {
        (Some(content), _) if !content.trim().is_empty() => {
            let cfg = parse_board_toml(content)?;
            (content.clone(), cfg)
        }
        (_, Some(path_str)) if !path_str.trim().is_empty() => {
            let path = PathBuf::from(path_str);
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading board config '{}'", path.display()))?;
            let cfg = load_board_file(&path)?;
            (raw, cfg)
        }
        _ => bail!("validate_board_config requires either 'path' or 'toml_content'"),
    };

    let cpus = CpuBackendRegistry::with_builtins();
    let backend = cpus.get(&cfg.soc.chip)?;
    validate_board(&cfg, backend)?;
    // Also instantiate all peripherals offline to catch any construction issues.
    let machine = Machine::build_offline(cfg.clone(), &cpus)?;
    let snap = machine.handle().snapshot();

    let saved_path = if let Some(ref dest) = parsed.save_path {
        let dest_path = PathBuf::from(dest);
        if let Some(parent) = dest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating parent directory '{}'", parent.display()))?;
        }
        std::fs::write(&dest_path, &raw_toml)
            .with_context(|| format!("writing validated board TOML to '{}'", dest_path.display()))?;
        Some(dest.clone())
    } else {
        None
    };

    Ok(ToolCallOutcome::json_pretty(&json!({
        "valid": true,
        "board_id": cfg.board.id,
        "board_name": cfg.board.name,
        "chip": cfg.soc.chip,
        "peripherals_count": snap.peripherals.len(),
        "storage_count": cfg.storage.len(),
        "display": snap.display,
        "saved_path": saved_path,
    })))
}

async fn tool_start_machine(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let req: StartMachineRequest = parse_args(args)?;
    let summary = sessions.start_session(req).await?;
    Ok(ToolCallOutcome::json_pretty(&serde_json::to_value(
        summary,
    )?))
}

async fn tool_list_sessions(sessions: &SessionManager) -> Result<ToolCallOutcome> {
    let (active, list) = sessions.list_sessions().await;
    Ok(ToolCallOutcome::json_pretty(&json!({
        "active_session": active,
        "count": list.len(),
        "sessions": list,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SessionOnlyArgs {
    session_id: Option<String>,
}

async fn tool_stop_machine(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: SessionOnlyArgs = parse_args(args)?;
    let stopped_id = sessions.stop_session(parsed.session_id.as_deref()).await?;
    Ok(ToolCallOutcome::json_pretty(&json!({
        "stopped": true,
        "session_id": stopped_id,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ResetMachineArgs {
    session_id: Option<String>,
    soft: bool,
}

async fn tool_reset_machine(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: ResetMachineArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let reply = ctx.handle.reset(parsed.soft).await?;
    Ok(ToolCallOutcome::json_pretty(&json!({
        "ok": true,
        "session_id": ctx.session_id,
        "soft": parsed.soft,
        "reply": reply,
    })))
}

#[derive(Debug, Deserialize)]
struct ControlCommandArgs {
    #[serde(default)]
    session_id: Option<String>,
    command: String,
}

async fn tool_control_command(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: ControlCommandArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let reply = ctx.handle.control_command(&parsed.command).await?;
    Ok(ToolCallOutcome::json_pretty(&json!({
        "ok": true,
        "session_id": ctx.session_id,
        "command": parsed.command,
        "reply": reply,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ScreenshotArgs {
    session_id: Option<String>,
    display_id: Option<String>,
    wait_idle: bool,
    min_generation: Option<u64>,
    timeout_ms: Option<u64>,
    save_path: Option<String>,
    include_image: Option<bool>,
}

async fn tool_screenshot(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: ScreenshotArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;

    let opts = ScreenshotOptions {
        display_id: parsed.display_id.clone(),
        wait_idle: parsed.wait_idle,
        min_generation: parsed.min_generation,
        timeout_ms: parsed.timeout_ms.unwrap_or(5000).min(MAX_WAIT_TIMEOUT_MS),
    };

    let Some(shot) = ctx.handle.capture_screenshot(opts).await? else {
        let available = ctx.handle.display_ids();
        bail!(
            "display '{}' not found in session '{}' (available displays: {:?})",
            parsed.display_id.as_deref().unwrap_or("<primary>"),
            ctx.session_id,
            available
        );
    };

    let saved_path = if let Some(ref dest) = parsed.save_path {
        let dest_path = PathBuf::from(dest);
        if let Some(parent) = dest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("creating parent directory '{}'", parent.display()))?;
        }
        tokio::fs::write(&dest_path, &shot.png)
            .await
            .with_context(|| format!("writing screenshot to '{}'", dest_path.display()))?;
        Some(dest.clone())
    } else {
        None
    };

    let meta = json!({
        "session_id": ctx.session_id,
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
        "size_bytes": shot.png.len(),
        "saved_path": saved_path,
    });

    let mut content = vec![json!({
        "type": "text",
        "text": serde_json::to_string_pretty(&meta)?,
    })];

    if parsed.include_image.unwrap_or(true) {
        content.push(json!({
            "type": "image",
            "data": BASE64_STANDARD.encode(&shot.png),
            "mimeType": "image/png",
        }));
    }

    Ok(ToolCallOutcome {
        content,
        is_error: false,
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GetStateArgs {
    session_id: Option<String>,
    peripheral_id: Option<String>,
    include_uart: bool,
    include_events: bool,
    include_stderr: bool,
    uart_tail: Option<usize>,
    event_tail: Option<usize>,
    stderr_tail: Option<usize>,
}

async fn tool_get_state(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: GetStateArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let snap = ctx.handle.snapshot();

    let peripherals = if let Some(ref pid) = parsed.peripheral_id {
        let matched: Vec<_> = snap
            .peripherals
            .into_iter()
            .filter(|p| p.id == *pid)
            .collect();
        if matched.is_empty() {
            bail!(
                "peripheral '{pid}' not found in session '{}'",
                ctx.session_id
            );
        }
        matched
    } else {
        snap.peripherals
    };

    let uart_len = snap.uart_lines.len();
    let event_len = snap.event_log.len();
    let stderr_len = snap.stderr_lines.len();
    let last_crash = snap.last_crash.or_else(|| ctx.last_crash());

    let mut out = json!({
        "session_id": ctx.session_id,
        "board": snap.board,
        "chip": snap.chip,
        "sim_time_ns": snap.sim_time_ns,
        "realtime_ratio": snap.realtime_ratio,
        "running": snap.running,
        "display": snap.display,
        "peripherals": peripherals,
        "uart_total_lines": snap.uart_total_lines,
        "event_total_lines": snap.event_total_count,
        "stderr_total_lines": snap.stderr_total_lines,
        "last_crash": last_crash,
    });

    if parsed.include_uart {
        let tail = parsed.uart_tail.unwrap_or(50);
        let start = uart_len.saturating_sub(tail);
        out["uart_lines"] = json!(&snap.uart_lines[start..]);
    }
    if parsed.include_events {
        let tail = parsed.event_tail.unwrap_or(50);
        let start = event_len.saturating_sub(tail);
        out["event_log"] = json!(&snap.event_log[start..]);
    }
    if parsed.include_stderr {
        let tail = parsed.stderr_tail.unwrap_or(50);
        let start = stderr_len.saturating_sub(tail);
        out["stderr_lines"] = json!(&snap.stderr_lines[start..]);
    }

    Ok(ToolCallOutcome::json_pretty(&out))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GetCrashReportArgs {
    session_id: Option<String>,
    elf: Option<String>,
    include_logs: Option<bool>,
}

async fn tool_get_crash_report(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: GetCrashReportArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;

    let elf_override = parsed
        .elf
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut crash = match elf_override {
        Some(elf) => ctx
            .handle
            .analyze_crash_with_elf(Some(Path::new(elf)))
            .or_else(|| ctx.last_crash()),
        None => ctx.last_crash(),
    };

    if !parsed.include_logs.unwrap_or(true)
        && let Some(ref mut report) = crash
    {
        report.uart_tail.clear();
        report.stderr_tail.clear();
    }

    Ok(ToolCallOutcome::json_pretty(&json!({
        "crashed": crash.is_some(),
        "session_id": ctx.session_id,
        "status": ctx.status(),
        "crash": crash,
    })))
}

#[derive(Clone, Copy)]
enum LogKind {
    Uart,
    Event,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GetLogsArgs {
    session_id: Option<String>,
    tail: Option<usize>,
    since_line: Option<u64>,
    filter: Option<String>,
    case_sensitive: bool,
}

async fn tool_get_logs(
    sessions: &SessionManager,
    args: Value,
    kind: LogKind,
) -> Result<ToolCallOutcome> {
    let parsed: GetLogsArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let (total_pushed, all) = match kind {
        LogKind::Uart => ctx.handle.uart_lines_window(),
        LogKind::Event => ctx.handle.event_log_window(),
    };

    let base_index = total_pushed.saturating_sub(all.len() as u64);
    let since = parsed.since_line.unwrap_or(0);
    let start = since
        .saturating_sub(base_index)
        .min(all.len() as u64) as usize;

    let filter_needle = parsed
        .filter
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| {
            if parsed.case_sensitive {
                s.to_string()
            } else {
                s.to_ascii_lowercase()
            }
        });

    let mut matched: Vec<String> = all[start..]
        .iter()
        .filter(|line| match &filter_needle {
            None => true,
            Some(needle) if parsed.case_sensitive => line.contains(needle.as_str()),
            Some(needle) => line.to_ascii_lowercase().contains(needle.as_str()),
        })
        .cloned()
        .collect();

    let matched_count = matched.len();
    if let Some(tail) = parsed.tail
        && matched.len() > tail
    {
        let drop_n = matched.len() - tail;
        matched.drain(0..drop_n);
    }

    Ok(ToolCallOutcome::json_pretty(&json!({
        "session_id": ctx.session_id,
        "lines": matched,
        "total_lines": total_pushed,
        "dropped_lines": base_index,
        "next_line": total_pushed,
        "matched_count": matched_count,
    })))
}

#[derive(Debug, Deserialize)]
struct WaitForUartArgs {
    #[serde(default)]
    session_id: Option<String>,
    pattern: String,
    #[serde(default)]
    since_line: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    case_sensitive: bool,
}

async fn tool_wait_for_uart(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: WaitForUartArgs = parse_args(args)?;
    if parsed.pattern.is_empty() {
        bail!("pattern must not be empty");
    }
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let timeout_ms = parsed.timeout_ms.unwrap_or(10_000).min(MAX_WAIT_TIMEOUT_MS);
    let start_idx = parsed.since_line.unwrap_or(0);
    let needle = if parsed.case_sensitive {
        parsed.pattern.clone()
    } else {
        parsed.pattern.to_ascii_lowercase()
    };

    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);

    loop {
        let (total_pushed, lines) = ctx.handle.uart_lines_window();
        let base_index = total_pushed.saturating_sub(lines.len() as u64);
        let start_offset = start_idx
            .saturating_sub(base_index)
            .min(lines.len() as u64) as usize;

        if start_offset < lines.len() {
            for (offset, line) in lines[start_offset..].iter().enumerate() {
                let is_match = if parsed.case_sensitive {
                    line.contains(&needle)
                } else {
                    line.to_ascii_lowercase().contains(&needle)
                };
                if is_match {
                    let buf_idx = start_offset + offset;
                    let matched_line_index = base_index + buf_idx as u64;
                    let next_line = matched_line_index.saturating_add(1);
                    return Ok(ToolCallOutcome::json_pretty(&json!({
                        "matched": true,
                        "session_id": ctx.session_id,
                        "pattern": parsed.pattern,
                        "matched_line": line,
                        "matched_line_index": matched_line_index,
                        "matched_index": matched_line_index,
                        "total_lines": total_pushed,
                        "dropped_lines": base_index,
                        "next_line": next_line,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    })));
                }
            }
        }

        let status = ctx.status();
        if matches!(status, SessionStatus::Exited | SessionStatus::Failed { .. }) {
            let tail_start = lines.len().saturating_sub(20);
            let crash = ctx.last_crash();
            return Ok(ToolCallOutcome::json_pretty(&json!({
                "matched": false,
                "session_exited": true,
                "session_status": status,
                "session_id": ctx.session_id,
                "pattern": parsed.pattern,
                "matched_line": Value::Null,
                "matched_line_index": Value::Null,
                "matched_index": Value::Null,
                "total_lines": total_pushed,
                "dropped_lines": base_index,
                "next_line": total_pushed,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "recent_lines": &lines[tail_start..],
                "crash": crash,
            })));
        }

        let now = Instant::now();
        if now >= deadline {
            let tail_start = lines.len().saturating_sub(20);
            return Ok(ToolCallOutcome::json_pretty(&json!({
                "matched": false,
                "session_exited": false,
                "session_id": ctx.session_id,
                "pattern": parsed.pattern,
                "matched_line": Value::Null,
                "matched_line_index": Value::Null,
                "matched_index": Value::Null,
                "total_lines": total_pushed,
                "dropped_lines": base_index,
                "next_line": total_pushed,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "recent_lines": &lines[tail_start..],
            })));
        }

        let sleep_for = Duration::from_millis(25).min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WaitForDisplayArgs {
    session_id: Option<String>,
    display_id: Option<String>,
    min_generation: Option<u64>,
    wait_change: bool,
    wait_idle: Option<bool>,
    timeout_ms: Option<u64>,
}

async fn tool_wait_for_display(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: WaitForDisplayArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let wait_idle = parsed.wait_idle.unwrap_or(true);
    let timeout_ms = parsed.timeout_ms.unwrap_or(10_000).min(MAX_WAIT_TIMEOUT_MS);

    let read_display_status = |display_id: Option<&str>| -> Result<(String, u64, u64, bool, u64)> {
        ctx.handle.display_status(display_id).ok_or_else(|| {
            anyhow!(
                "display '{}' not found in session '{}' (available: {:?})",
                display_id.unwrap_or("<primary>"),
                ctx.session_id,
                ctx.handle.display_ids()
            )
        })
    };

    let (_, initial_gen, _, _, _) = read_display_status(parsed.display_id.as_deref())?;
    let target_gen = match (parsed.wait_change, parsed.min_generation) {
        (true, Some(mg)) => Some(mg.max(initial_gen.saturating_add(1))),
        (true, None) => Some(initial_gen.saturating_add(1)),
        (false, mg) => mg,
    };

    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);

    loop {
        let (pid, generation, refresh_count, busy, sim_time_ns) =
            read_display_status(parsed.display_id.as_deref())?;
        let idle_ok = !wait_idle || !busy;
        let gen_ok = target_gen.is_none_or(|g| generation >= g);
        if idle_ok && gen_ok {
            return Ok(ToolCallOutcome::json_pretty(&json!({
                "satisfied": true,
                "session_id": ctx.session_id,
                "peripheral_id": pid,
                "generation": generation,
                "refresh_count": refresh_count,
                "busy": busy,
                "sim_time_ns": sim_time_ns,
                "elapsed_ms": started.elapsed().as_millis() as u64,
            })));
        }

        let status = ctx.status();
        if matches!(status, SessionStatus::Exited | SessionStatus::Failed { .. }) {
            let crash = ctx.last_crash();
            return Ok(ToolCallOutcome::json_pretty(&json!({
                "satisfied": false,
                "session_exited": true,
                "session_status": status,
                "session_id": ctx.session_id,
                "peripheral_id": pid,
                "generation": generation,
                "refresh_count": refresh_count,
                "busy": busy,
                "sim_time_ns": sim_time_ns,
                "target_generation": target_gen,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "crash": crash,
            })));
        }

        let now = Instant::now();
        if now >= deadline {
            return Ok(ToolCallOutcome::json_pretty(&json!({
                "satisfied": false,
                "session_exited": false,
                "session_id": ctx.session_id,
                "peripheral_id": pid,
                "generation": generation,
                "refresh_count": refresh_count,
                "busy": busy,
                "sim_time_ns": sim_time_ns,
                "target_generation": target_gen,
                "elapsed_ms": started.elapsed().as_millis() as u64,
            })));
        }

        let sleep_for = Duration::from_millis(25).min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TouchArgs {
    session_id: Option<String>,
    peripheral_id: Option<String>,
    action: Option<String>,
    x: Option<u16>,
    y: Option<u16>,
    id: Option<u8>,
    duration_ms: Option<u32>,
    zone: Option<u8>,
    intensity: Option<u8>,
}

async fn tool_touch(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: TouchArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;

    let peripheral_id = match parsed.peripheral_id.filter(|s| !s.trim().is_empty()) {
        Some(id) => id,
        None => ctx.handle.primary_touch_id().ok_or_else(|| {
            anyhow!(
                "no touch peripheral found on board in session '{}'; pass 'peripheral_id' explicitly",
                ctx.session_id
            )
        })?,
    };

    let action = parsed
        .action
        .as_deref()
        .unwrap_or("tap")
        .trim()
        .to_ascii_lowercase();

    let cmd = match action.as_str() {
        "tap" => {
            let x = parsed.x.ok_or_else(|| anyhow!("touch 'tap' requires 'x'"))?;
            let y = parsed.y.ok_or_else(|| anyhow!("touch 'tap' requires 'y'"))?;
            HostCommand::TouchTap {
                x,
                y,
                duration_ms: parsed.duration_ms.unwrap_or(60),
            }
        }
        "down" => {
            let x = parsed
                .x
                .ok_or_else(|| anyhow!("touch 'down' requires 'x'"))?;
            let y = parsed
                .y
                .ok_or_else(|| anyhow!("touch 'down' requires 'y'"))?;
            HostCommand::TouchDown {
                x,
                y,
                id: parsed.id.unwrap_or(0),
            }
        }
        "move" => {
            let x = parsed
                .x
                .ok_or_else(|| anyhow!("touch 'move' requires 'x'"))?;
            let y = parsed
                .y
                .ok_or_else(|| anyhow!("touch 'move' requires 'y'"))?;
            HostCommand::TouchMove {
                x,
                y,
                id: parsed.id.unwrap_or(0),
            }
        }
        "up" => HostCommand::TouchUp {
            id: parsed.id.unwrap_or(0),
        },
        "zone" => {
            let zone = parsed
                .zone
                .ok_or_else(|| anyhow!("touch 'zone' requires 'zone'"))?;
            HostCommand::TouchZone {
                zone,
                intensity: parsed.intensity.unwrap_or(255),
            }
        }
        other => bail!("unsupported touch action '{other}'; expected tap|down|move|up|zone"),
    };

    ctx.send_peripheral_command(peripheral_id.clone(), cmd)?;
    Ok(ToolCallOutcome::json_pretty(&json!({
        "ok": true,
        "session_id": ctx.session_id,
        "peripheral_id": peripheral_id,
        "action": action,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ButtonArgs {
    session_id: Option<String>,
    peripheral_id: Option<String>,
    action: Option<String>,
    duration_ms: Option<u32>,
}

async fn tool_button(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: ButtonArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;

    let peripheral_id = match parsed.peripheral_id.filter(|s| !s.trim().is_empty()) {
        Some(id) => id,
        None => {
            let snap = ctx.handle.snapshot();
            snap.peripherals
                .into_iter()
                .find(|p| p.category == "button" || p.kind == "button")
                .map(|p| p.id)
                .ok_or_else(|| {
                    anyhow!(
                        "no button peripheral found on board in session '{}'; pass 'peripheral_id' explicitly",
                        ctx.session_id
                    )
                })?
        }
    };

    let action = parsed
        .action
        .as_deref()
        .unwrap_or("click")
        .trim()
        .to_ascii_lowercase();

    let cmd = match action.as_str() {
        "click" => HostCommand::ButtonClick {
            duration_ms: parsed.duration_ms.unwrap_or(80),
        },
        "press" => HostCommand::ButtonPress,
        "release" => HostCommand::ButtonRelease,
        other => bail!("unsupported button action '{other}'; expected click|press|release"),
    };

    ctx.send_peripheral_command(peripheral_id.clone(), cmd)?;
    Ok(ToolCallOutcome::json_pretty(&json!({
        "ok": true,
        "session_id": ctx.session_id,
        "peripheral_id": peripheral_id,
        "action": action,
    })))
}

#[derive(Debug, Deserialize)]
struct SendPeripheralCommandArgs {
    #[serde(default)]
    session_id: Option<String>,
    peripheral_id: String,
    command: Value,
}

async fn tool_send_peripheral_command(
    sessions: &SessionManager,
    args: Value,
) -> Result<ToolCallOutcome> {
    let parsed: SendPeripheralCommandArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let host_cmd: HostCommand = serde_json::from_value(parsed.command).context(
        "invalid HostCommand JSON (expected tagged object with 'cmd', e.g. {\"cmd\":\"set_imu\",...})",
    )?;
    ctx.send_peripheral_command(parsed.peripheral_id.clone(), host_cmd)?;
    Ok(ToolCallOutcome::json_pretty(&json!({
        "ok": true,
        "session_id": ctx.session_id,
        "peripheral_id": parsed.peripheral_id,
    })))
}
