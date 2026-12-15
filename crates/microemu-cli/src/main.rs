use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use microemu_config::{BoardConfig, discover_boards, load_board_file, validate_board};
use microemu_core::CpuBackendRegistry;
use microemu_machine::{Machine, MachineLaunchOptions};
use microemu_ui::serve_ui;
use std::path::{Path, PathBuf};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "microemu",
    version,
    about = "Modular ESP32-S3 full-machine emulator powered by espressif/esp-emulator"
)]
struct Cli {
    /// Directory containing declarative `.toml` board configuration files.
    #[arg(long, default_value = "boards", global = true)]
    boards_dir: PathBuf,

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
        /// Board ID (e.g. `m5stopwatch`) or path to a `.toml` file.
        board: String,
        /// Emit machine-readable JSON instead of human summary.
        #[arg(long)]
        json: bool,
    },
    /// Validate all board TOML files in `--boards-dir`.
    ValidateAll,
    /// Run a full emulated machine with `esp-emu` and optional live Web UI.
    Run {
        /// Board ID (e.g. `m5papers3`, `m5papermono`, `m5papercolor`, `m5stack-chan`, `m5stopwatch`, `eegoread-a4`) or `.toml` path.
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
        && let Ok(home) = std::env::var("HOME") {
            let candidate = PathBuf::from(home).join(".local/bin/esp-emu");
            if candidate.exists() {
                return candidate;
            }
        }
    explicit.to_path_buf()
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let cpus = CpuBackendRegistry::with_builtins();

    match cli.command {
        Commands::ListBoards => {
            let boards = discover_boards(&cli.boards_dir)?;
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
            println!("{:<12} {:<12} {:<14} {:<6} MAX_GPIO", "ID", "NAME", "ARCH", "CORES");
            println!("{}", "-".repeat(60));
            for d in cpus.supported_chips() {
                println!(
                    "{:<12} {:<12} {:<14?} {:<6} {}",
                    d.id, d.display_name, d.arch, d.cores, d.capabilities.max_gpio
                );
            }
        }
        Commands::Inspect { board, json } => {
            let cfg = resolve_board(&cli.boards_dir, &board)?;
            let machine = Machine::build_offline(cfg.clone(), &cpus)?;
            let snap = machine.handle().snapshot();
            if json {
                println!("{}", serde_json::to_string_pretty(&snap)?);
            } else {
                println!("Board: {} ({})", cfg.board.name, cfg.board.id);
                println!("SoC:   {} ({}MB Flash, {}MB {:?} PSRAM)", cfg.soc.chip, cfg.soc.flash_mb, cfg.soc.psram_mb, cfg.soc.psram_mode);
                println!("Desc:  {}", cfg.board.description);
                println!("Storage: {} slot(s)", cfg.storage.len());
                println!("Peripherals ({}):", snap.peripherals.len());
                for p in &snap.peripherals {
                    println!("  - {:<16} [{:<10}] {}", p.id, p.category, p.kind);
                }
            }
        }
        Commands::ValidateAll => {
            let boards = discover_boards(&cli.boards_dir)?;
            if boards.is_empty() {
                return Err(anyhow!("no .toml boards found in '{}'", cli.boards_dir.display()));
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
            let cfg = resolve_board(&cli.boards_dir, &board)?;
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

            machine.run().await?;
            if let Some(t) = ui_task {
                t.abort();
            }
        }
    }

    Ok(())
}
