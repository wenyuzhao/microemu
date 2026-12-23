use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

include!(concat!(env!("OUT_DIR"), "/embedded_esp_emu.rs"));

static EXTRACTED_PATH: OnceLock<PathBuf> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Returns `true` if a gzip-compressed `esp-emu` binary was embedded at build time.
pub fn has_embedded_esp_emu() -> bool {
    !EMBEDDED_ESP_EMU_GZ.is_empty()
}

/// Extracts the embedded `esp-emu` binary into the user cache directory (once per
/// hash and process) and returns the path to the executable.
pub fn embedded_esp_emu_path() -> Result<PathBuf> {
    if let Some(cached) = EXTRACTED_PATH.get() {
        return Ok(cached.clone());
    }
    if !has_embedded_esp_emu() {
        bail!("no esp-emu binary was embedded in this microemu build");
    }

    let cache_dir = cache_dir();
    let target_name = if cfg!(windows) {
        format!("esp-emu-{EMBEDDED_ESP_EMU_HASH}.exe")
    } else {
        format!("esp-emu-{EMBEDDED_ESP_EMU_HASH}")
    };
    let target = cache_dir.join(target_name);

    if is_non_empty_file(&target) {
        ensure_executable(&target);
        let _ = EXTRACTED_PATH.set(target.clone());
        return Ok(target);
    }

    fs::create_dir_all(&cache_dir).with_context(|| {
        format!(
            "failed to create microemu cache directory '{}'",
            cache_dir.display()
        )
    })?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!(
        "esp-emu-{EMBEDDED_ESP_EMU_HASH}.tmp.{}.{seq}",
        std::process::id()
    ));
    let mut guard = TempFileGuard {
        path: Some(tmp_path.clone()),
    };

    {
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| {
                format!(
                    "failed to create temporary esp-emu extraction file '{}'",
                    tmp_path.display()
                )
            })?;
        let mut decoder = GzDecoder::new(EMBEDDED_ESP_EMU_GZ);
        io::copy(&mut decoder, &mut tmp_file).with_context(|| {
            format!(
                "failed to decompress embedded esp-emu binary into '{}'",
                tmp_path.display()
            )
        })?;
        tmp_file.flush().with_context(|| {
            format!("failed to flush extracted esp-emu '{}'", tmp_path.display())
        })?;
        tmp_file.sync_all().with_context(|| {
            format!("failed to sync extracted esp-emu '{}'", tmp_path.display())
        })?;
    }

    set_executable(&tmp_path)?;

    match fs::rename(&tmp_path, &target) {
        Ok(()) => {
            guard.path = None;
        }
        Err(e) => {
            if is_non_empty_file(&target) {
                // Another process raced and placed the target binary first.
                drop(guard);
                ensure_executable(&target);
            } else {
                return Err(e).with_context(|| {
                    format!(
                        "failed to move extracted esp-emu from '{}' to '{}'",
                        tmp_path.display(),
                        target.display()
                    )
                });
            }
        }
    }

    let _ = EXTRACTED_PATH.set(target.clone());
    Ok(target)
}

/// Resolves the `esp-emu` binary path using:
/// 1. Explicit override path (when non-empty and not the default `"esp-emu"` placeholder)
/// 2. Embedded `esp-emu` binary extracted into the user cache directory
/// 3. `~/.local/bin/esp-emu`, else `"esp-emu"`
pub fn resolve_esp_emu_bin(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit
        && p != Path::new("esp-emu")
        && !p.as_os_str().is_empty()
    {
        return Ok(p.to_path_buf());
    }
    if has_embedded_esp_emu() {
        return embedded_esp_emu_path();
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(home).join(".local/bin/esp-emu");
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Ok(PathBuf::from("esp-emu"))
}

fn cache_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("microemu");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache").join("microemu");
    }
    std::env::temp_dir().join("microemu-cache")
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .with_context(|| format!("failed to stat '{}'", path.display()))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).with_context(|| {
        format!(
            "failed to set executable permissions on '{}'",
            path.display()
        )
    })
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn ensure_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.mode() & 0o111 == 0 {
            perms.set_mode(0o755);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

#[cfg(not(unix))]
fn ensure_executable(_path: &Path) {}
