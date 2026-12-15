use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Complete embedded Agent Skill document (`SKILL.md`).
pub const SKILL_MD: &str = include_str!("../skill/SKILL.md");

/// Short MCP server instructions delivered in the `initialize` response.
pub const SERVER_INSTRUCTIONS: &str = "\
microemu MCP server for declarative ESP32 board configuration, firmware execution, \
display screenshot inspection, peripheral simulation, and UART/GDB debugging.\n\
Read the complete Agent Skill via resource `skill://microemu/SKILL.md`, prompt `microemu-skill`, \
or tool `get_skill` (sections: all, overview, configure, run, debug) before configuring custom boards \
or running firmware.";

/// Extract the full skill document or a specific topic section (`overview`, `configure`, `run`, `debug`, `all`).
pub fn get_skill_section(section: Option<&str>) -> String {
    let normalized = section
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();

    let heading = match normalized.as_str() {
        "" | "all" | "full" => return SKILL_MD.to_string(),
        "overview" | "quickstart" | "workflow" | "tools" => {
            "## 1. Quick Workflow & MCP Tool Overview"
        }
        "configure" | "config" | "board" | "boards" | "toml" => {
            "## 2. How to Configure a Device (Board TOML)"
        }
        "run" | "firmware" | "flash" => "## 3. How to Run ESP32 Firmware",
        "debug" | "debugging" | "gdb" | "uart" => "## 4. How to Debug ESP32 Programs",
        _ => return SKILL_MD.to_string(),
    };

    if let Some(start) = SKILL_MD.find(heading) {
        let rest = &SKILL_MD[start..];
        let end = rest
            .find('\n')
            .and_then(|nl| rest[nl + 1..].find("\n## ").map(|idx| nl + 1 + idx))
            .unwrap_or(rest.len());
        rest[..end]
            .trim_end()
            .trim_end_matches("---")
            .trim_end()
            .to_string()
    } else {
        SKILL_MD.to_string()
    }
}

/// Write `SKILL.md` into `dir` (creating parent directories if needed) and return the written path.
pub fn export_skill(dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating skill export directory '{}'", dir.display()))?;
    let dest = dir.join("SKILL.md");
    std::fs::write(&dest, SKILL_MD)
        .with_context(|| format!("writing skill file '{}'", dest.display()))?;
    Ok(dest)
}
