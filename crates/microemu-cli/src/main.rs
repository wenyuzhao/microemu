use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use microemu_config::{BoardConfig, discover_boards, load_board_file, validate_board};
use microemu_core::CpuBackendRegistry;
use microemu_machine::{Machine, MachineLaunchOptions};
use microemu_server::{
    McpServer, McpServerConfig, SKILL_MD, UploadStorageMode, export_skill,
    serve_http_with_shutdown, serve_mcp_http_with_shutdown, serve_stdio,
};
use microemu_ui::serve_ui;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum McpTransport {
    Stdio,
    Http,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum UploadStorageArg {
    Ram,
    Disk,
}

impl From<UploadStorageArg> for UploadStorageMode {
    fn from(arg: UploadStorageArg) -> Self {
        match arg {
            UploadStorageArg::Ram => Self::Ram,
            UploadStorageArg::Disk => Self::Disk,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "microemu",
    version,
    about = "Modular ESP32-S3 full-machine emulator powered by espressif/esp-emulator"
)]
struct Cli {
    /// Directory containing declarative `.toml` board configuration files
    /// (defaults to `$MICROEMU_BOARDS_DIR` or `boards`).
    #[arg(long, global = true)]
    boards_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// List all discovered TOML board definitions.
    ListBoards,
    /// List all registered CPU / SoC backends.
    ListCpus,
    /// Validate and print the full peripheral & bus layout of a board TOML.
    Inspect {
        /// Board ID (e.g. `m5-stopwatch`) or path to a `.toml` file.
        board: String,
        /// Emit machine-readable JSON instead of human summary.
        #[arg(long)]
        json: bool,
    },
    /// Validate all board TOML files in `--boards-dir`.
    ValidateAll,
    /// Run a full emulated machine with `esp-emu` and optional live Web UI.
    Run {
        /// Board ID (e.g. `m5-papers3`, `m5-papermono`, `m5-papercolor`, `m5-stackchan`, `m5-stopwatch`, `eegoread-a4`) or `.toml` path.
        #[arg(short, long)]
        board: String,
        /// Path to merged flash firmware image (`.bin` or `.hex`).
        #[arg(short, long)]
        firmware: Option<PathBuf>,
        /// Optional application ELF for BLE / panic backtraces.
        #[arg(long)]
        elf: Option<PathBuf>,
        /// Optional eFuse binary file.
        #[arg(long)]
        efuse: Option<PathBuf>,
        /// Optional raw SD card image file.
        #[arg(long)]
        sd: Option<PathBuf>,
        /// Path to the `esp-emu` binary.
        #[arg(long, default_value = "esp-emu")]
        esp_emu: PathBuf,
        /// TCP address for `esp-emu --cosim-tcp`.
        #[arg(long, default_value = "127.0.0.1:5590")]
        cosim_tcp: String,
        /// Connect to an already-running `esp-emu --cosim-tcp` instead of spawning one.
        #[arg(long)]
        connect_cosim: bool,
        /// TCP address for `esp-emu --control-tcp`.
        #[arg(long, default_value = "127.0.0.1:5591")]
        control_tcp: String,
        /// Bind address for the interactive Web UI & REST API (omit or pass `none` to disable).
        #[arg(long, default_value = "127.0.0.1:8080")]
        ui: String,
        /// Optional GDB server port.
        #[arg(long)]
        gdb: Option<u16>,
        /// Halt CPU on reset until GDB connects.
        #[arg(long)]
        gdb_halt: bool,
        /// Network backend passed to `esp-emu --net` (e.g. `user`).
        #[arg(long)]
        net: Option<String>,
        /// Wi-Fi AP SSID.
        #[arg(long)]
        wifi_ssid: Option<String>,
        /// Wi-Fi AP password.
        #[arg(long)]
        wifi_password: Option<String>,
        /// Extra arguments forwarded verbatim to `esp-emu`.
        #[arg(last = true)]
        extra_args: Vec<String>,
    },
    /// Start the unified HTTP server (Web UI workbench, REST API, and Streamable HTTP MCP at `/mcp`).
    Serve {
        /// HTTP bind address for Web UI (`/`), REST API (`/api`), and HTTP MCP (`/mcp`).
        #[arg(long, default_value = "127.0.0.1:8090")]
        bind: String,
        /// Backing storage for ephemeral uploads and virtual FAT32 SD images (`ram` uses `/dev/shm`).
        #[arg(long, value_enum, default_value_t = UploadStorageArg::Ram)]
        upload_storage: UploadStorageArg,
        /// Optional base directory for disk-backed ephemeral workspaces (used with `--upload-storage disk`).
        #[arg(long, value_name = "PATH")]
        uploads_dir: Option<PathBuf>,
        /// Default path to the `esp-emu` binary.
        #[arg(long, default_value = "esp-emu")]
        esp_emu: PathBuf,
        /// Default per-session standalone Web UI bind address (`none` to disable).
        #[arg(long, default_value = "none")]
        ui: String,
    },
    /// Start an MCP-only server (`stdio` or `http` at `/mcp`, without Web UI or REST API), or export the shipped Agent Skill.
    Mcp {
        /// MCP transport mode (`stdio` for local MCP clients, `http` for MCP-only Streamable HTTP at `/mcp`).
        #[arg(short, long, value_enum, default_value_t = McpTransport::Stdio)]
        transport: McpTransport,
        /// HTTP bind address when `--transport http` is selected.
        #[arg(long, default_value = "127.0.0.1:8090")]
        bind: String,
        /// Backing storage for ephemeral uploads and virtual FAT32 SD images (`ram` uses `/dev/shm`).
        #[arg(long, value_enum, default_value_t = UploadStorageArg::Ram)]
        upload_storage: UploadStorageArg,
        /// Optional base directory for disk-backed ephemeral workspaces (used with `--upload-storage disk`).
        #[arg(long, value_name = "PATH")]
        uploads_dir: Option<PathBuf>,
        /// Default path to the `esp-emu` binary.
        #[arg(long, default_value = "esp-emu")]
        esp_emu: PathBuf,
        /// Default per-session standalone Web UI bind address (`none` to disable).
        #[arg(long, default_value = "none")]
        ui: String,
        /// Print the shipped Agent Skill (`SKILL.md`) to stdout and exit.
        #[arg(long)]
        print_skill: bool,
        /// Write the shipped Agent Skill to `<DIR>/SKILL.md` and exit.
        #[arg(long, value_name = "DIR")]
        export_skill: Option<PathBuf>,
    },
}

fn resolve_board(boards_dir: &Path, spec: &str) -> Result<BoardConfig> {
    let direct = Path::new(spec);
    if direct.exists() {
        return load_board_file(direct);
    }
    let by_name = boards_dir.join(format!("{spec}.toml"));
    if by_name.exists() {
        return load_board_file(&by_name);
    }
    for (_path, cfg) in discover_boards(boards_dir)? {
        if cfg.board.id.eq_ignore_ascii_case(spec) || cfg.board.name.eq_ignore_ascii_case(spec) {
            return Ok(cfg);
        }
    }
    Err(anyhow!(
        "board '{}' not found in '{}' (pass a board id or path to a .toml file)",
        spec,
        boards_dir.display()
    ))
}

fn resolve_esp_emu_bin(explicit: &Path) -> PathBuf {
    if explicit.exists() {
        return explicit.to_path_buf();
    }
    if explicit == Path::new("esp-emu")
        && let Ok(home) = std::env::var("HOME")
    {
        let candidate = PathBuf::from(home).join(".local/bin/esp-emu");
        if candidate.exists() {
            return candidate;
        }
    }
    explicit.to_path_buf()
}

fn init_tracing(stderr_only: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if stderr_only {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Parse CLI arguments BEFORE initializing tracing so `mcp --transport stdio`
    // and `--print-skill` never emit log lines onto stdout.
    let cli = Cli::parse();

    match &cli.command {
        Commands::Serve { .. } => init_tracing(true),
        Commands::Mcp {
            print_skill,
            export_skill: export_dir,
            ..
        } => {
            if !*print_skill && export_dir.is_none() {
                init_tracing(true);
            }
        }
        _ => init_tracing(false),
    }

    let cpus = CpuBackendRegistry::with_builtins();
    let boards_dir = cli
        .boards_dir
        .or_else(|| {
            std::env::var_os("MICROEMU_BOARDS_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("boards"));

    match cli.command {
        Commands::ListBoards => {
            let boards = discover_boards(&boards_dir)?;
            println!("{:<16} {:<24} {:<10} PERIPHERALS", "ID", "NAME", "SOC");
            println!("{}", "-".repeat(72));
            for (_path, cfg) in boards {
                println!(
                    "{:<16} {:<24} {:<10} {}",
                    cfg.board.id,
                    cfg.board.name,
                    cfg.soc.chip,
                    cfg.peripherals.len()
                );
            }
        }
        Commands::ListCpus => {
            println!(
                "{:<12} {:<12} {:<14} {:<6} MAX_GPIO",
                "ID", "NAME", "ARCH", "CORES"
            );
            println!("{}", "-".repeat(60));
            for d in cpus.supported_chips() {
                println!(
                    "{:<12} {:<12} {:<14?} {:<6} {}",
                    d.id, d.display_name, d.arch, d.cores, d.capabilities.max_gpio
                );
            }
        }
        Commands::Inspect { board, json } => {
            let cfg = resolve_board(&boards_dir, &board)?;
            let machine = Machine::build_offline(cfg.clone(), &cpus)?;
            let snap = machine.handle().snapshot();
            if json {
                println!("{}", serde_json::to_string_pretty(&snap)?);
            } else {
                println!("Board: {} ({})", cfg.board.name, cfg.board.id);
                println!(
                    "SoC:   {} ({}MB Flash, {}MB {:?} PSRAM)",
                    cfg.soc.chip, cfg.soc.flash_mb, cfg.soc.psram_mb, cfg.soc.psram_mode
                );
                if let Some(ref url) = cfg.board.url {
                    println!("Docs:  {url}");
                }
                println!("Desc:  {}", cfg.board.description);
                println!("Storage: {} slot(s)", cfg.storage.len());
                println!("Peripherals ({}):", snap.peripherals.len());
                for p in &snap.peripherals {
                    println!("  - {:<16} [{:<10}] {}", p.id, p.category, p.kind);
                }
            }
        }
        Commands::ValidateAll => {
            let boards = discover_boards(&boards_dir)?;
            if boards.is_empty() {
                return Err(anyhow!(
                    "no .toml boards found in '{}'",
                    boards_dir.display()
                ));
            }
            for (path, cfg) in boards {
                let backend = cpus.get(&cfg.soc.chip)?;
                validate_board(&cfg, backend)
                    .with_context(|| format!("validating '{}'", path.display()))?;
                let _machine = Machine::build_offline(cfg.clone(), &cpus)?;
                println!(
                    "OK  {:<16} ({:<22}) — {} peripherals, {} storage",
                    cfg.board.id,
                    cfg.board.name,
                    cfg.peripherals.len(),
                    cfg.storage.len()
                );
            }
        }
        Commands::Run {
            board,
            firmware,
            elf,
            efuse,
            sd,
            esp_emu,
            cosim_tcp,
            connect_cosim,
            control_tcp,
            ui,
            gdb,
            gdb_halt,
            net,
            wifi_ssid,
            wifi_password,
            extra_args,
        } => {
            let cfg = resolve_board(&boards_dir, &board)?;
            let esp_emu_bin = resolve_esp_emu_bin(&esp_emu);
            let opts = MachineLaunchOptions {
                esp_emu_bin,
                firmware,
                elf,
                efuse,
                sd_image: sd,
                cosim_tcp_addr: cosim_tcp,
                control_tcp_addr: if connect_cosim {
                    None
                } else {
                    Some(control_tcp)
                },
                external_cosim_only: connect_cosim,
                gdb_port: gdb,
                gdb_halt,
                net_backend: net,
                wifi_ssid,
                wifi_password,
                extra_args,
            };

            info!(board = %cfg.board.id, "launching microemu machine");
            let machine = Machine::launch(cfg, opts, &cpus).await?;
            let handle = machine.handle();

            let ui_task = if !ui.eq_ignore_ascii_case("none") && !ui.is_empty() {
                let ui_handle = handle.clone();
                let bind = ui.clone();
                Some(tokio::spawn(async move {
                    if let Err(e) = serve_ui(&bind, ui_handle).await {
                        tracing::error!("Web UI error: {e}");
                    }
                }))
            } else {
                None
            };

            let ctrl_c_handle = handle.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    info!("received Ctrl-C, stopping emulator...");
                    ctrl_c_handle.stop();
                }
            });

            let run_result = machine.run().await;
            if let Some(t) = ui_task {
                t.abort();
            }
            if let Some(report) = handle.last_crash() {
                eprintln!("\n{}", report.formatted);
            }
            run_result?;
        }
        Commands::Serve {
            bind,
            upload_storage,
            uploads_dir,
            esp_emu,
            ui,
        } => {
            let default_ui_addr = if ui.eq_ignore_ascii_case("none") || ui.trim().is_empty() {
                None
            } else {
                Some(ui)
            };

            let server = Arc::new(McpServer::new(McpServerConfig {
                boards_dir,
                esp_emu_bin: resolve_esp_emu_bin(&esp_emu),
                default_ui_addr,
                upload_storage: upload_storage.into(),
                uploads_dir,
            }));

            serve_http_with_shutdown(&bind, server, "/mcp", async {
                let _ = tokio::signal::ctrl_c().await;
                info!("received Ctrl-C, shutting down microemu HTTP server and active sessions...");
            })
            .await?;
        }
        Commands::Mcp {
            transport,
            bind,
            upload_storage,
            uploads_dir,
            esp_emu,
            ui,
            print_skill,
            export_skill: export_dir,
        } => {
            if print_skill {
                print!("{SKILL_MD}");
                return Ok(());
            }
            if let Some(dir) = export_dir {
                let written = export_skill(&dir)?;
                println!("Exported microemu Agent Skill to {}", written.display());
                return Ok(());
            }

            let default_ui_addr = if ui.eq_ignore_ascii_case("none") || ui.trim().is_empty() {
                None
            } else {
                Some(ui)
            };

            let server = Arc::new(McpServer::new(McpServerConfig {
                boards_dir,
                esp_emu_bin: resolve_esp_emu_bin(&esp_emu),
                default_ui_addr,
                upload_storage: upload_storage.into(),
                uploads_dir,
            }));

            match transport {
                McpTransport::Stdio => {
                    let mcp_server = Arc::clone(&server);
                    tokio::select! {
                        res = serve_stdio(mcp_server) => {
                            server.shutdown().await;
                            res?;
                        }
                        _ = tokio::signal::ctrl_c() => {
                            info!("received Ctrl-C, shutting down MCP stdio server and active sessions...");
                            server.shutdown().await;
                        }
                    }
                }
                McpTransport::Http => {
                    serve_mcp_http_with_shutdown(&bind, server, "/mcp", async {
                        let _ = tokio::signal::ctrl_c().await;
                        info!("received Ctrl-C, shutting down MCP HTTP server and active sessions...");
                    })
                    .await?;
                }
            }
        }
    }

    Ok(())
}
