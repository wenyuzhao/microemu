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

const SKILL_UPLOAD_ROW: &str =
    "| **Artifact Uploads** *(when available)* | `upload_artifact`, `list_uploads`, `delete_upload` |\n";
const SKILL_UPLOAD_ROW_ENABLED: &str =
    "| **Artifact Uploads** | `upload_artifact`, `list_uploads`, `delete_upload` |\n";
const SKILL_UPLOAD_NOTE: &str = "Pass file paths directly for `firmware`, `elf`, `efuse`, and `sd_image`. If `upload_artifact` is available in your tool list, you can also upload files first and pass `firmware_upload_id`, `elf_upload_id`, `efuse_upload_id`, or `sd_upload_id`.";
const SKILL_UPLOAD_NOTE_ENABLED: &str = "Upload files via `upload_artifact` and pass `firmware_upload_id`, `elf_upload_id`, `efuse_upload_id`, or `sd_upload_id`, or pass server-accessible file paths directly for `firmware`, `elf`, `efuse`, and `sd_image`.";
const SKILL_UPLOAD_NOTE_DISABLED: &str =
    "Pass local file paths directly for `firmware`, `elf`, `efuse`, and `sd_image`.";

/// Render `SKILL_MD` tailored to whether artifact uploads are enabled on this MCP session.
pub fn render_skill(allow_uploads: bool) -> String {
    if allow_uploads {
        SKILL_MD
            .replace(SKILL_UPLOAD_ROW, SKILL_UPLOAD_ROW_ENABLED)
            .replace(SKILL_UPLOAD_NOTE, SKILL_UPLOAD_NOTE_ENABLED)
    } else {
        SKILL_MD
            .replace(SKILL_UPLOAD_ROW, "")
            .replace(SKILL_UPLOAD_NOTE, SKILL_UPLOAD_NOTE_DISABLED)
    }
}

/// Extract the full skill document or a specific topic section (`overview`, `configure`, `run`, `debug`, `all`).
pub fn get_skill_section(section: Option<&str>) -> String {
    get_skill_section_for(section, true)
}

/// Extract a skill section tailored to whether artifact uploads are enabled on this MCP session.
pub fn get_skill_section_for(section: Option<&str>, allow_uploads: bool) -> String {
    let full = render_skill(allow_uploads);
    let normalized = section
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();

    let heading = match normalized.as_str() {
        "" | "all" | "full" => return full,
        "overview" | "quickstart" | "workflow" | "tools" => {
            "## 1. Quick Workflow & MCP Tool Overview"
        }
        "configure" | "config" | "board" | "boards" | "toml" => {
            "## 2. How to Configure a Device (Board TOML)"
        }
        "run" | "firmware" | "flash" => "## 3. How to Run ESP32 Firmware",
        "debug" | "debugging" | "gdb" | "uart" => "## 4. How to Debug ESP32 Programs",
        _ => return full,
    };

    if let Some(start) = full.find(heading) {
        let rest = &full[start..];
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
        full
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
