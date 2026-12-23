use crate::sdcard;
use crate::session::{SessionContext, SessionManager, SessionStatus, StartMachineRequest};
use crate::skill::get_skill_section_for;
use crate::uploads::ArtifactKind;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use microemu_config::{load_board_file, parse_board_toml, validate_board};
use microemu_core::{CpuBackendRegistry, HostCommand};
use microemu_machine::{Machine, ScreenshotOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, Instant};

const MAX_WAIT_TIMEOUT_MS: u64 = 60_000;
const MAX_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
const UPLOADS_DISABLED_MSG: &str =
    "artifact uploads are disabled in stdio MCP mode; pass local file paths directly";
const UPLOADS_DISABLED_PATH_MSG: &str = "artifact uploads are disabled in stdio MCP mode; pass local file paths ('firmware', 'elf', 'efuse', 'sd_image') directly";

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

/// Return the MCP `tools/list` definitions (24 core tools in stdio mode, 27 with uploads enabled).
pub fn tool_definitions(allow_uploads: bool) -> Vec<Value> {
    let mut tools = vec![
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
                        "description": "Board ID (e.g. 'm5-stopwatch', 'm5-papermono') or path to a .toml file."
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
                        "description": "Board ID (e.g. 'm5-stopwatch') or path to a .toml board file."
                    },
                    "board_toml": {
                        "type": "string",
                        "description": "Inline board TOML content (alternative to 'board')."
                    },
                    "firmware": {
                        "type": "string",
                        "description": "Path to merged flash firmware image (.bin or .hex)."
                    },
                    "firmware_upload_id": {
                        "type": "string",
                        "description": "Optional uploaded firmware artifact ID from the server artifact store (alternative to 'firmware')."
                    },
                    "elf": {
                        "type": "string",
                        "description": "Optional application .elf file for backtrace/GDB symbols."
                    },
                    "elf_upload_id": {
                        "type": "string",
                        "description": "Optional uploaded ELF artifact ID from the server artifact store (alternative to 'elf')."
                    },
                    "efuse": {
                        "type": "string",
                        "description": "Optional eFuse binary file."
                    },
                    "efuse_upload_id": {
                        "type": "string",
                        "description": "Optional uploaded eFuse artifact ID from the server artifact store (alternative to 'efuse')."
                    },
                    "sd_image": {
                        "type": "string",
                        "description": "Optional raw SD card image file."
                    },
                    "sd_upload_id": {
                        "type": "string",
                        "description": "Optional uploaded or generated SD image artifact ID from the server artifact store (alternative to 'sd_image')."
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
                    "elf_upload_id": {
                        "type": "string",
                        "description": "Optional uploaded ELF artifact ID to (re-)symbolize stack trace addresses on demand."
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
        json!({
            "name": "sd_list_files",
            "description": "List files and directories inside the session's virtual FAT32 SD card image.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory path inside the FAT32 volume (default: '/')."
                    },
                    "recursive": {
                        "type": "boolean",
                        "description": "List all nested directories and files recursively (default: false)."
                    }
                }
            }
        }),
        json!({
            "name": "sd_read_file",
            "description": "Read a file from the session's virtual FAT32 SD card image (auto UTF-8 or base64).",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Absolute or relative file path inside the FAT32 volume (e.g. '/config.json')."
                    },
                    "encoding": {
                        "type": "string",
                        "enum": ["utf8", "base64"],
                        "description": "Output encoding: 'utf8' or 'base64'. Defaults to 'utf8' if valid UTF-8, otherwise 'base64'."
                    }
                }
            }
        }),
        json!({
            "name": "sd_write_file",
            "description": "Write a file into the session's virtual FAT32 SD card image (auto-creates and attaches a 64 MiB FAT32 SD image if none is attached) and optionally remounts live esp-emu.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "content"],
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Target file path inside the FAT32 volume (e.g. '/data/test.txt'). Parent directories are created automatically."
                    },
                    "content": {
                        "type": "string",
                        "description": "File contents encoded according to 'encoding'."
                    },
                    "encoding": {
                        "type": "string",
                        "enum": ["utf8", "base64"],
                        "description": "Input content encoding: 'utf8' (default) or 'base64'."
                    },
                    "remount": {
                        "type": "boolean",
                        "description": "Eject and re-insert the SD card on live esp-emu after writing so firmware sees the updated volume (default: true)."
                    }
                }
            }
        }),
        json!({
            "name": "sd_delete_file",
            "description": "Delete a file or directory recursively from the session's virtual FAT32 SD card image and optionally remount live esp-emu.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID (defaults to active session)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Target file or directory path inside the FAT32 volume."
                    },
                    "remount": {
                        "type": "boolean",
                        "description": "Eject and re-insert the SD card on live esp-emu after deleting (default: true)."
                    }
                }
            }
        }),
    ];

    if !allow_uploads {
        for tool in &mut tools {
            let is_start = tool.get("name").and_then(Value::as_str) == Some("start_machine");
            let is_crash = tool.get("name").and_then(Value::as_str) == Some("get_crash_report");
            if (is_start || is_crash)
                && let Some(props) = tool
                    .get_mut("inputSchema")
                    .and_then(|s| s.get_mut("properties"))
                    .and_then(Value::as_object_mut)
            {
                if is_start {
                    props.remove("firmware_upload_id");
                    props.remove("elf_upload_id");
                    props.remove("efuse_upload_id");
                    props.remove("sd_upload_id");
                } else {
                    props.remove("elf_upload_id");
                }
            }
        }
        return tools;
    }

    tools.extend([
        json!({
            "name": "upload_artifact",
            "description": "Upload a binary artifact (firmware, ELF, eFuse, SD image, or other) into this HTTP MCP session's ephemeral workspace (max 128 MiB decoded). Returns an ArtifactRecord whose 'id' can be passed as firmware_upload_id, elf_upload_id, efuse_upload_id, or sd_upload_id.",
            "inputSchema": {
                "type": "object",
                "required": ["filename", "data_base64"],
                "properties": {
                    "filename": {
                        "type": "string",
                        "description": "Original filename (e.g. 'firmware.bin', 'app.elf', 'sd.img')."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["firmware", "elf", "efuse", "sd", "other"],
                        "description": "Optional artifact kind override (auto-inferred from filename extension if omitted)."
                    },
                    "data_base64": {
                        "type": "string",
                        "description": "Base64-encoded artifact contents (max 128 MiB decoded)."
                    }
                }
            }
        }),
        json!({
            "name": "list_uploads",
            "description": "List artifacts uploaded to this HTTP MCP session's ephemeral workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["firmware", "elf", "efuse", "sd", "other"],
                        "description": "Optional artifact kind filter."
                    }
                }
            }
        }),
        json!({
            "name": "delete_upload",
            "description": "Delete an uploaded artifact from this HTTP MCP session's ephemeral workspace.",
            "inputSchema": {
                "type": "object",
                "required": ["upload_id"],
                "properties": {
                    "upload_id": {
                        "type": "string",
                        "description": "Artifact ID returned by upload_artifact."
                    }
                }
            }
        }),
    ]);

    tools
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
        "get_skill" => tool_get_skill(sessions, args),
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
        "sd_list_files" => tool_sd_list_files(sessions, args).await,
        "sd_read_file" => tool_sd_read_file(sessions, args).await,
        "sd_write_file" => tool_sd_write_file(sessions, args).await,
        "sd_delete_file" => tool_sd_delete_file(sessions, args).await,
        "upload_artifact" => {
            if !sessions.allow_uploads() {
                return Ok(ToolCallOutcome::error(UPLOADS_DISABLED_MSG));
            }
            tool_upload_artifact(sessions, args)
        }
        "list_uploads" => {
            if !sessions.allow_uploads() {
                return Ok(ToolCallOutcome::error(UPLOADS_DISABLED_MSG));
            }
            tool_list_uploads(sessions, args)
        }
        "delete_upload" => {
            if !sessions.allow_uploads() {
                return Ok(ToolCallOutcome::error(UPLOADS_DISABLED_MSG));
            }
            tool_delete_upload(sessions, args)
        }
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

fn tool_get_skill(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: GetSkillArgs = parse_args(args)?;
    Ok(ToolCallOutcome::text(get_skill_section_for(
        parsed.section.as_deref(),
        sessions.allow_uploads(),
    )))
}

pub(crate) fn list_boards_json(sessions: &SessionManager) -> Result<Value> {
    let boards_dir = sessions.resolve_boards_dir();
    let discovered = sessions.discover_all_boards()?;
    let boards: Vec<Value> = discovered
        .into_iter()
        .map(|(path, cfg)| {
            json!({
                "id": cfg.board.id,
                "name": cfg.board.name,
                "manufacturer": cfg.board.manufacturer,
                "model": cfg.board.model,
                "url": cfg.board.url,
                "description": cfg.board.description,
                "chip": cfg.soc.chip,
                "flash_mb": cfg.soc.flash_mb,
                "psram_mb": cfg.soc.psram_mb,
                "primary_display": cfg.ui.primary_display,
                "primary_touch": cfg.ui.primary_touch,
                "peripheral_count": cfg.peripherals.len(),
                "peripherals_count": cfg.peripherals.len(),
                "storage_count": cfg.storage.len(),
                "path": path.display().to_string(),
            })
        })
        .collect();

    Ok(json!({
        "boards_dir": boards_dir.display().to_string(),
        "count": boards.len(),
        "boards": boards,
    }))
}

fn tool_list_boards(sessions: &SessionManager) -> Result<ToolCallOutcome> {
    Ok(ToolCallOutcome::json_pretty(&list_boards_json(sessions)?))
}

pub(crate) fn list_cpus_json() -> Value {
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

    json!({
        "count": chips.len(),
        "cpus": chips,
    })
}

fn tool_list_cpus() -> Result<ToolCallOutcome> {
    Ok(ToolCallOutcome::json_pretty(&list_cpus_json()))
}

#[derive(Debug, Deserialize)]
struct InspectBoardArgs {
    board: String,
}

fn tool_inspect_board(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: InspectBoardArgs = parse_args(args)?;
    let inspected = sessions.inspect_board_with_toml(&parsed.board)?;
    Ok(ToolCallOutcome::json_pretty(&inspected))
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
        std::fs::write(&dest_path, &raw_toml).with_context(|| {
            format!("writing validated board TOML to '{}'", dest_path.display())
        })?;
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

fn has_non_empty(opt: Option<&str>) -> bool {
    opt.is_some_and(|s| !s.trim().is_empty())
}

async fn tool_start_machine(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let req: StartMachineRequest = parse_args(args)?;
    if !sessions.allow_uploads()
        && (has_non_empty(req.firmware_upload_id.as_deref())
            || has_non_empty(req.elf_upload_id.as_deref())
            || has_non_empty(req.efuse_upload_id.as_deref())
            || has_non_empty(req.sd_upload_id.as_deref()))
    {
        bail!("{UPLOADS_DISABLED_PATH_MSG}");
    }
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
    elf_upload_id: Option<String>,
    include_logs: Option<bool>,
}

pub(crate) fn crash_report_json(
    sessions: &SessionManager,
    ctx: &SessionContext,
    elf: Option<&str>,
    elf_upload_id: Option<&str>,
    include_logs: bool,
) -> Result<Value> {
    let elf_override: Option<PathBuf> =
        if let Some(uid) = elf_upload_id.map(str::trim).filter(|s| !s.is_empty()) {
            if !sessions.allow_uploads() {
                bail!("{UPLOADS_DISABLED_PATH_MSG}");
            }
            let rec = sessions
                .artifacts()
                .get(uid)
                .ok_or_else(|| anyhow!("elf_upload_id '{uid}' not found in artifact store"))?;
            Some(rec.path)
        } else {
            elf.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };

    let mut crash = match elf_override.as_deref() {
        Some(elf_path) => ctx
            .handle
            .analyze_crash_with_elf(Some(elf_path))
            .or_else(|| ctx.last_crash()),
        None => ctx.last_crash(),
    };

    if !include_logs && let Some(ref mut report) = crash {
        report.uart_tail.clear();
        report.stderr_tail.clear();
    }

    Ok(json!({
        "crashed": crash.is_some(),
        "session_id": ctx.session_id,
        "status": ctx.status(),
        "crash": crash,
    }))
}

async fn tool_get_crash_report(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: GetCrashReportArgs = parse_args(args)?;
    if !sessions.allow_uploads() && has_non_empty(parsed.elf_upload_id.as_deref()) {
        bail!("{UPLOADS_DISABLED_PATH_MSG}");
    }
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let val = crash_report_json(
        sessions,
        &ctx,
        parsed.elf.as_deref(),
        parsed.elf_upload_id.as_deref(),
        parsed.include_logs.unwrap_or(true),
    )?;
    Ok(ToolCallOutcome::json_pretty(&val))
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

pub(crate) fn query_logs_json(
    ctx: &SessionContext,
    is_event: bool,
    tail: Option<usize>,
    since_line: Option<u64>,
    filter: Option<&str>,
    case_sensitive: bool,
) -> Value {
    let (total_pushed, all) = if is_event {
        ctx.handle.event_log_window()
    } else {
        ctx.handle.uart_lines_window()
    };

    let base_index = total_pushed.saturating_sub(all.len() as u64);
    let since = since_line.unwrap_or(0);
    let start = since.saturating_sub(base_index).min(all.len() as u64) as usize;

    let filter_needle = filter.filter(|s| !s.is_empty()).map(|s| {
        if case_sensitive {
            s.to_string()
        } else {
            s.to_ascii_lowercase()
        }
    });

    let mut matched: Vec<String> = all[start..]
        .iter()
        .filter(|line| match &filter_needle {
            None => true,
            Some(needle) if case_sensitive => line.contains(needle.as_str()),
            Some(needle) => line.to_ascii_lowercase().contains(needle.as_str()),
        })
        .cloned()
        .collect();

    let matched_count = matched.len();
    if let Some(tail) = tail
        && matched.len() > tail
    {
        let drop_n = matched.len() - tail;
        matched.drain(0..drop_n);
    }

    json!({
        "session_id": ctx.session_id,
        "lines": matched,
        "total_lines": total_pushed,
        "dropped_lines": base_index,
        "next_line": total_pushed,
        "matched_count": matched_count,
    })
}

async fn tool_get_logs(
    sessions: &SessionManager,
    args: Value,
    kind: LogKind,
) -> Result<ToolCallOutcome> {
    let parsed: GetLogsArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let val = query_logs_json(
        &ctx,
        matches!(kind, LogKind::Event),
        parsed.tail,
        parsed.since_line,
        parsed.filter.as_deref(),
        parsed.case_sensitive,
    );
    Ok(ToolCallOutcome::json_pretty(&val))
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

pub(crate) async fn wait_for_uart_json(
    ctx: &SessionContext,
    pattern: &str,
    since_line: Option<u64>,
    timeout_ms: Option<u64>,
    case_sensitive: bool,
) -> Result<Value> {
    if pattern.is_empty() {
        bail!("pattern must not be empty");
    }
    let timeout_ms = timeout_ms.unwrap_or(10_000).min(MAX_WAIT_TIMEOUT_MS);
    let start_idx = since_line.unwrap_or(0);
    let needle = if case_sensitive {
        pattern.to_string()
    } else {
        pattern.to_ascii_lowercase()
    };

    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);

    loop {
        let (total_pushed, lines) = ctx.handle.uart_lines_window();
        let base_index = total_pushed.saturating_sub(lines.len() as u64);
        let start_offset = start_idx.saturating_sub(base_index).min(lines.len() as u64) as usize;

        if start_offset < lines.len() {
            for (offset, line) in lines[start_offset..].iter().enumerate() {
                let is_match = if case_sensitive {
                    line.contains(&needle)
                } else {
                    line.to_ascii_lowercase().contains(&needle)
                };
                if is_match {
                    let buf_idx = start_offset + offset;
                    let matched_line_index = base_index + buf_idx as u64;
                    let next_line = matched_line_index.saturating_add(1);
                    return Ok(json!({
                        "matched": true,
                        "session_id": ctx.session_id,
                        "pattern": pattern,
                        "matched_line": line,
                        "matched_line_index": matched_line_index,
                        "matched_index": matched_line_index,
                        "total_lines": total_pushed,
                        "dropped_lines": base_index,
                        "next_line": next_line,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }));
                }
            }
        }

        let status = ctx.status();
        if matches!(status, SessionStatus::Exited | SessionStatus::Failed { .. }) {
            let tail_start = lines.len().saturating_sub(20);
            let crash = ctx.last_crash();
            return Ok(json!({
                "matched": false,
                "session_exited": true,
                "session_status": status,
                "session_id": ctx.session_id,
                "pattern": pattern,
                "matched_line": Value::Null,
                "matched_line_index": Value::Null,
                "matched_index": Value::Null,
                "total_lines": total_pushed,
                "dropped_lines": base_index,
                "next_line": total_pushed,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "recent_lines": &lines[tail_start..],
                "crash": crash,
            }));
        }

        let now = Instant::now();
        if now >= deadline {
            let tail_start = lines.len().saturating_sub(20);
            return Ok(json!({
                "matched": false,
                "session_exited": false,
                "session_id": ctx.session_id,
                "pattern": pattern,
                "matched_line": Value::Null,
                "matched_line_index": Value::Null,
                "matched_index": Value::Null,
                "total_lines": total_pushed,
                "dropped_lines": base_index,
                "next_line": total_pushed,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "recent_lines": &lines[tail_start..],
            }));
        }

        let sleep_for = Duration::from_millis(25).min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
    }
}

async fn tool_wait_for_uart(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: WaitForUartArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let val = wait_for_uart_json(
        &ctx,
        &parsed.pattern,
        parsed.since_line,
        parsed.timeout_ms,
        parsed.case_sensitive,
    )
    .await?;
    Ok(ToolCallOutcome::json_pretty(&val))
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

pub(crate) async fn wait_for_display_json(
    ctx: &SessionContext,
    display_id: Option<&str>,
    min_generation: Option<u64>,
    wait_change: bool,
    wait_idle: bool,
    timeout_ms: Option<u64>,
) -> Result<Value> {
    let timeout_ms = timeout_ms.unwrap_or(10_000).min(MAX_WAIT_TIMEOUT_MS);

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

    let (_, initial_gen, _, _, _) = read_display_status(display_id)?;
    let target_gen = match (wait_change, min_generation) {
        (true, Some(mg)) => Some(mg.max(initial_gen.saturating_add(1))),
        (true, None) => Some(initial_gen.saturating_add(1)),
        (false, mg) => mg,
    };

    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);

    loop {
        let (pid, generation, refresh_count, busy, sim_time_ns) = read_display_status(display_id)?;
        let idle_ok = !wait_idle || !busy;
        let gen_ok = target_gen.is_none_or(|g| generation >= g);
        if idle_ok && gen_ok {
            return Ok(json!({
                "satisfied": true,
                "session_id": ctx.session_id,
                "peripheral_id": pid,
                "generation": generation,
                "refresh_count": refresh_count,
                "busy": busy,
                "sim_time_ns": sim_time_ns,
                "elapsed_ms": started.elapsed().as_millis() as u64,
            }));
        }

        let status = ctx.status();
        if matches!(status, SessionStatus::Exited | SessionStatus::Failed { .. }) {
            let crash = ctx.last_crash();
            return Ok(json!({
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
            }));
        }

        let now = Instant::now();
        if now >= deadline {
            return Ok(json!({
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
            }));
        }

        let sleep_for = Duration::from_millis(25).min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
    }
}

async fn tool_wait_for_display(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: WaitForDisplayArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let val = wait_for_display_json(
        &ctx,
        parsed.display_id.as_deref(),
        parsed.min_generation,
        parsed.wait_change,
        parsed.wait_idle.unwrap_or(true),
        parsed.timeout_ms,
    )
    .await?;
    Ok(ToolCallOutcome::json_pretty(&val))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TouchRequest {
    pub session_id: Option<String>,
    pub peripheral_id: Option<String>,
    pub action: Option<String>,
    pub x: Option<u16>,
    pub y: Option<u16>,
    pub id: Option<u8>,
    pub duration_ms: Option<u32>,
    pub zone: Option<u8>,
    pub intensity: Option<u8>,
}

pub(crate) fn apply_touch_json(ctx: &SessionContext, req: TouchRequest) -> Result<Value> {
    let peripheral_id = match req.peripheral_id.filter(|s| !s.trim().is_empty()) {
        Some(id) => id,
        None => ctx.handle.primary_touch_id().ok_or_else(|| {
            anyhow!(
                "no touch peripheral found on board in session '{}'; pass 'peripheral_id' explicitly",
                ctx.session_id
            )
        })?,
    };

    let action = req
        .action
        .as_deref()
        .unwrap_or("tap")
        .trim()
        .to_ascii_lowercase();

    let cmd = match action.as_str() {
        "tap" => {
            let x = req.x.ok_or_else(|| anyhow!("touch 'tap' requires 'x'"))?;
            let y = req.y.ok_or_else(|| anyhow!("touch 'tap' requires 'y'"))?;
            HostCommand::TouchTap {
                x,
                y,
                duration_ms: req.duration_ms.unwrap_or(60),
            }
        }
        "down" => {
            let x = req.x.ok_or_else(|| anyhow!("touch 'down' requires 'x'"))?;
            let y = req.y.ok_or_else(|| anyhow!("touch 'down' requires 'y'"))?;
            HostCommand::TouchDown {
                x,
                y,
                id: req.id.unwrap_or(0),
            }
        }
        "move" => {
            let x = req.x.ok_or_else(|| anyhow!("touch 'move' requires 'x'"))?;
            let y = req.y.ok_or_else(|| anyhow!("touch 'move' requires 'y'"))?;
            HostCommand::TouchMove {
                x,
                y,
                id: req.id.unwrap_or(0),
            }
        }
        "up" => HostCommand::TouchUp {
            id: req.id.unwrap_or(0),
        },
        "zone" => {
            let zone = req
                .zone
                .ok_or_else(|| anyhow!("touch 'zone' requires 'zone'"))?;
            HostCommand::TouchZone {
                zone,
                intensity: req.intensity.unwrap_or(255),
            }
        }
        other => bail!("unsupported touch action '{other}'; expected tap|down|move|up|zone"),
    };

    ctx.send_peripheral_command(peripheral_id.clone(), cmd)?;
    Ok(json!({
        "ok": true,
        "session_id": ctx.session_id,
        "peripheral_id": peripheral_id,
        "action": action,
    }))
}

async fn tool_touch(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: TouchRequest = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let val = apply_touch_json(&ctx, parsed)?;
    Ok(ToolCallOutcome::json_pretty(&val))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ButtonRequest {
    pub session_id: Option<String>,
    pub peripheral_id: Option<String>,
    pub action: Option<String>,
    pub duration_ms: Option<u32>,
}

pub(crate) fn apply_button_json(ctx: &SessionContext, req: ButtonRequest) -> Result<Value> {
    let peripheral_id = match req.peripheral_id.filter(|s| !s.trim().is_empty()) {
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

    let action = req
        .action
        .as_deref()
        .unwrap_or("click")
        .trim()
        .to_ascii_lowercase();

    let cmd = match action.as_str() {
        "click" => HostCommand::ButtonClick {
            duration_ms: req.duration_ms.unwrap_or(80),
        },
        "press" => HostCommand::ButtonPress,
        "release" => HostCommand::ButtonRelease,
        other => bail!("unsupported button action '{other}'; expected click|press|release"),
    };

    ctx.send_peripheral_command(peripheral_id.clone(), cmd)?;
    Ok(json!({
        "ok": true,
        "session_id": ctx.session_id,
        "peripheral_id": peripheral_id,
        "action": action,
    }))
}

async fn tool_button(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: ButtonRequest = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let val = apply_button_json(&ctx, parsed)?;
    Ok(ToolCallOutcome::json_pretty(&val))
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

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SdListFilesArgs {
    session_id: Option<String>,
    path: Option<String>,
    recursive: bool,
}

async fn tool_sd_list_files(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: SdListFilesArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let dir_path = parsed
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_string();

    let Some(img_path) = ctx.sd_image() else {
        return Ok(ToolCallOutcome::json_pretty(&json!({
            "attached": false,
            "session_id": ctx.session_id,
            "sd_image": Value::Null,
            "sd_upload_id": Value::Null,
            "path": dir_path,
            "entries": [],
        })));
    };

    let recursive = parsed.recursive;
    let img_clone = img_path.clone();
    let dir_clone = dir_path.clone();
    let entries = tokio::task::spawn_blocking(move || {
        if recursive {
            sdcard::list_recursive(&img_clone, &dir_clone)
        } else {
            sdcard::list_dir(&img_clone, &dir_clone)
        }
    })
    .await
    .context("SD list task panicked")??;

    Ok(ToolCallOutcome::json_pretty(&json!({
        "attached": true,
        "session_id": ctx.session_id,
        "sd_image": img_path.display().to_string(),
        "sd_upload_id": ctx.sd_upload_id(),
        "path": dir_path,
        "entries": entries,
    })))
}

#[derive(Debug, Deserialize)]
struct SdReadFileArgs {
    #[serde(default)]
    session_id: Option<String>,
    path: String,
    #[serde(default)]
    encoding: Option<String>,
}

async fn tool_sd_read_file(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: SdReadFileArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let img_path = ctx
        .sd_image()
        .ok_or_else(|| anyhow!("no SD card image attached to session '{}'", ctx.session_id))?;

    let file_path = parsed.path.clone();
    let bytes = tokio::task::spawn_blocking(move || sdcard::read_file(&img_path, &file_path))
        .await
        .context("SD read task panicked")??;

    let size = bytes.len();
    let requested_encoding = parsed
        .encoding
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());

    let (encoding, content) = match requested_encoding.as_deref() {
        Some("utf8") => {
            let text = String::from_utf8(bytes)
                .context("file is not valid UTF-8 (pass encoding='base64' for binary files)")?;
            ("utf8", text)
        }
        Some("base64") => ("base64", BASE64_STANDARD.encode(&bytes)),
        None => match String::from_utf8(bytes) {
            Ok(text) => ("utf8", text),
            Err(err) => ("base64", BASE64_STANDARD.encode(err.into_bytes())),
        },
        Some(other) => bail!("invalid encoding '{other}'; expected 'utf8' or 'base64'"),
    };

    Ok(ToolCallOutcome::json_pretty(&json!({
        "session_id": ctx.session_id,
        "path": parsed.path,
        "size": size,
        "encoding": encoding,
        "content": content,
    })))
}

#[derive(Debug, Deserialize)]
struct SdWriteFileArgs {
    #[serde(default)]
    session_id: Option<String>,
    path: String,
    content: String,
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    remount: Option<bool>,
}

async fn tool_sd_write_file(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: SdWriteFileArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;

    let encoding = parsed
        .encoding
        .as_deref()
        .unwrap_or("utf8")
        .trim()
        .to_ascii_lowercase();
    let data = match encoding.as_str() {
        "utf8" => parsed.content.into_bytes(),
        "base64" => BASE64_STANDARD
            .decode(parsed.content.trim())
            .context("invalid base64 content")?,
        other => bail!("invalid encoding '{other}'; expected 'utf8' or 'base64'"),
    };

    let (img_path, sd_upload_id) = match ctx.sd_image() {
        Some(path) => (path, ctx.sd_upload_id()),
        None => {
            sessions
                .attach_or_remount_sd(Some(&ctx.session_id), None, Some(64), false)
                .await?
        }
    };

    let size = data.len();
    let img_clone = img_path.clone();
    let file_path = parsed.path.clone();
    tokio::task::spawn_blocking(move || sdcard::write_file(&img_clone, &file_path, &data))
        .await
        .context("SD write task panicked")??;

    if let Some(ref uid) = sd_upload_id {
        sessions.artifacts().refresh_size(uid);
    }

    if parsed.remount.unwrap_or(true) {
        sessions.remount_sd_if_live(Some(&ctx.session_id)).await?;
    }

    Ok(ToolCallOutcome::json_pretty(&json!({
        "ok": true,
        "session_id": ctx.session_id,
        "path": parsed.path,
        "size": size,
        "sd_image": img_path.display().to_string(),
        "sd_upload_id": sd_upload_id,
    })))
}

#[derive(Debug, Deserialize)]
struct SdDeleteFileArgs {
    #[serde(default)]
    session_id: Option<String>,
    path: String,
    #[serde(default)]
    remount: Option<bool>,
}

async fn tool_sd_delete_file(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: SdDeleteFileArgs = parse_args(args)?;
    let ctx = sessions.get_session(parsed.session_id.as_deref()).await?;
    let img_path = ctx
        .sd_image()
        .ok_or_else(|| anyhow!("no SD card image attached to session '{}'", ctx.session_id))?;

    let file_path = parsed.path.clone();
    tokio::task::spawn_blocking(move || sdcard::delete(&img_path, &file_path))
        .await
        .context("SD delete task panicked")??;

    if parsed.remount.unwrap_or(true) {
        sessions.remount_sd_if_live(Some(&ctx.session_id)).await?;
    }

    Ok(ToolCallOutcome::json_pretty(&json!({
        "ok": true,
        "session_id": ctx.session_id,
        "path": parsed.path,
    })))
}

#[derive(Debug, Deserialize)]
struct UploadArtifactArgs {
    filename: String,
    #[serde(default)]
    kind: Option<String>,
    data_base64: String,
}

fn tool_upload_artifact(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: UploadArtifactArgs = parse_args(args)?;
    let filename = parsed.filename.trim();
    if filename.is_empty() {
        bail!("filename must not be empty");
    }
    let kind = match parsed
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(ArtifactKind::from_str(raw)?),
        None => None,
    };
    let bytes = BASE64_STANDARD
        .decode(parsed.data_base64.trim())
        .context("invalid base64 in 'data_base64'")?;
    if bytes.len() > MAX_UPLOAD_BYTES {
        bail!(
            "'data_base64' decoded size ({} bytes) exceeds limit of {} bytes",
            bytes.len(),
            MAX_UPLOAD_BYTES
        );
    }
    let rec = sessions.artifacts().store_bytes(filename, kind, &bytes)?;
    Ok(ToolCallOutcome::json_pretty(&serde_json::to_value(rec)?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListUploadsArgs {
    kind: Option<String>,
}

fn tool_list_uploads(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: ListUploadsArgs = parse_args(args)?;
    let kind = match parsed
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(ArtifactKind::from_str(raw)?),
        None => None,
    };
    let uploads = sessions.artifacts().list(kind);
    Ok(ToolCallOutcome::json_pretty(&json!({ "uploads": uploads })))
}

#[derive(Debug, Deserialize)]
struct DeleteUploadArgs {
    upload_id: String,
}

fn tool_delete_upload(sessions: &SessionManager, args: Value) -> Result<ToolCallOutcome> {
    let parsed: DeleteUploadArgs = parse_args(args)?;
    let upload_id = parsed.upload_id.trim();
    if upload_id.is_empty() {
        bail!("upload_id must not be empty");
    }
    sessions.artifacts().delete(upload_id)?;
    Ok(ToolCallOutcome::json_pretty(&json!({ "ok": true })))
}
