//! Thread-safe artifact store for uploaded firmware, ELF symbols, eFuse images,
//! FAT32 SD card images, and custom board TOML definitions.

use crate::sdcard;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_WORKSPACE_SEQ: AtomicU64 = AtomicU64::new(1);

const MAX_FILENAME_LEN: usize = 128;

/// Backing storage medium for uploaded firmware, ELFs, eFuse images, and virtual FAT32 SD cards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStorageMode {
    /// Store files in RAM (`/dev/shm` tmpfs on Linux; falls back to OS temp dir if unavailable).
    #[default]
    Ram,
    /// Store files on disk (under configured `--uploads-dir` or OS temp dir).
    Disk,
}

impl UploadStorageMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ram => "ram",
            Self::Disk => "disk",
        }
    }
}

impl fmt::Display for UploadStorageMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UploadStorageMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ram" | "mem" | "memory" | "tmpfs" => Ok(Self::Ram),
            "disk" | "fs" | "file" => Ok(Self::Disk),
            other => bail!("invalid upload storage mode '{other}' (expected 'ram' or 'disk')"),
        }
    }
}

/// Resolve the base directory for `mode` and allocate a unique ephemeral workspace subdirectory.
pub fn allocate_workspace_dir(
    mode: UploadStorageMode,
    disk_base_dir: Option<&Path>,
    label: &str,
) -> Result<(PathBuf, UploadStorageMode)> {
    let seq = NEXT_WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let safe_label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let dir_name = format!("microemu-{safe_label}-{pid}-{seq}");

    let (base, effective_mode) = match mode {
        UploadStorageMode::Ram => {
            let shm = Path::new("/dev/shm");
            if shm.is_dir() {
                (shm.to_path_buf(), UploadStorageMode::Ram)
            } else {
                tracing::warn!(
                    "/dev/shm is unavailable; falling back to OS temp dir for RAM upload storage"
                );
                (std::env::temp_dir(), UploadStorageMode::Ram)
            }
        }
        UploadStorageMode::Disk => {
            let base = disk_base_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| std::env::temp_dir().join("microemu-uploads"));
            (base, UploadStorageMode::Disk)
        }
    };

    let dir = base.join(dir_name);
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create workspace directory {}", dir.display()))?;
    Ok((dir, effective_mode))
}

/// Category of an uploaded or generated artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Firmware,
    Elf,
    Efuse,
    Sd,
    Board,
    Other,
}

impl ArtifactKind {
    /// Infers the artifact kind from a filename's extension (case-insensitive).
    pub fn from_filename(filename: &str) -> Self {
        let ext = Path::new(filename)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());

        match ext.as_deref() {
            Some("bin" | "hex") => Self::Firmware,
            Some("elf") => Self::Elf,
            Some("efuse") => Self::Efuse,
            Some("img" | "fat" | "fat32" | "sd") => Self::Sd,
            Some("toml") => Self::Board,
            _ => Self::Other,
        }
    }

    /// Returns the canonical snake_case string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Firmware => "firmware",
            Self::Elf => "elf",
            Self::Efuse => "efuse",
            Self::Sd => "sd",
            Self::Board => "board",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for ArtifactKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ArtifactKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "firmware" | "fw" | "bin" | "hex" => Ok(Self::Firmware),
            "elf" => Ok(Self::Elf),
            "efuse" => Ok(Self::Efuse),
            "sd" | "sdcard" | "sd_card" | "img" | "fat32" => Ok(Self::Sd),
            "board" | "toml" => Ok(Self::Board),
            "other" => Ok(Self::Other),
            other => bail!("unknown artifact kind: '{other}'"),
        }
    }
}

/// Metadata describing a stored artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub id: String,
    pub filename: String,
    pub kind: ArtifactKind,
    pub size_bytes: u64,
    pub path: PathBuf,
    pub download_url: String,
    pub created_at: String,
}

#[derive(Debug)]
struct WorkspaceDirGuard {
    root_dir: PathBuf,
    cleanup_on_drop: bool,
}

impl Drop for WorkspaceDirGuard {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = fs::remove_dir_all(&self.root_dir);
        }
    }
}

/// Thread-safe store managing uploaded/generated artifacts in RAM (`tmpfs`) or on disk.
#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root_dir: Arc<PathBuf>,
    storage_mode: UploadStorageMode,
    guard: Arc<WorkspaceDirGuard>,
    index: Arc<Mutex<HashMap<String, ArtifactRecord>>>,
}

impl ArtifactStore {
    /// Creates a new `ArtifactStore` rooted at `root_dir`, creating the directory
    /// if necessary and scanning any previously stored `<id>-<filename>` files.
    pub fn new(root_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root_dir).with_context(|| {
            format!(
                "failed to create artifact store directory {}",
                root_dir.display()
            )
        })?;

        let mut records = HashMap::new();
        for entry in fs::read_dir(&root_dir)
            .with_context(|| format!("failed to scan artifact directory {}", root_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(m) if m.is_file() => m,
                _ => continue,
            };
            let Some(os_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if os_name.starts_with('.') {
                continue;
            }

            let (id, filename) = match os_name.split_once('-') {
                Some((prefix, rest))
                    if !prefix.is_empty()
                        && !rest.is_empty()
                        && prefix.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    (prefix.to_string(), rest.to_string())
                }
                _ => (generate_id(), sanitize_filename(os_name)),
            };

            let created_at = meta
                .modified()
                .ok()
                .map(format_rfc3339_utc)
                .unwrap_or_else(now_rfc3339_utc);
            let kind = ArtifactKind::from_filename(&filename);
            let download_url = format!("/api/uploads/{id}");

            records.insert(
                id.clone(),
                ArtifactRecord {
                    id,
                    filename,
                    kind,
                    size_bytes: meta.len(),
                    path,
                    download_url,
                    created_at,
                },
            );
        }

        let root_arc = Arc::new(root_dir.clone());
        Ok(Self {
            root_dir: root_arc,
            storage_mode: UploadStorageMode::Disk,
            guard: Arc::new(WorkspaceDirGuard {
                root_dir,
                cleanup_on_drop: false,
            }),
            index: Arc::new(Mutex::new(records)),
        })
    }

    /// Creates a fresh ephemeral `ArtifactStore` in RAM (`/dev/shm`) or on disk.
    ///
    /// Its directory and all files inside it are deleted both when `cleanup_all()`
    /// is called and unconditionally when the last clone is dropped.
    pub fn new_ephemeral(
        mode: UploadStorageMode,
        disk_base_dir: Option<&Path>,
        label: &str,
    ) -> Result<Self> {
        let (root_dir, effective_mode) = allocate_workspace_dir(mode, disk_base_dir, label)?;
        let root_arc = Arc::new(root_dir.clone());
        Ok(Self {
            root_dir: root_arc,
            storage_mode: effective_mode,
            guard: Arc::new(WorkspaceDirGuard {
                root_dir,
                cleanup_on_drop: true,
            }),
            index: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Returns the root directory where artifacts are saved.
    pub fn root_dir(&self) -> &Path {
        self.root_dir.as_path()
    }

    /// Returns the configured backing storage mode (`ram` or `disk`).
    pub fn storage_mode(&self) -> UploadStorageMode {
        self.storage_mode
    }

    /// Deletes all tracked artifacts and removes the entire workspace directory
    /// (whether backed by RAM or disk).
    pub fn cleanup_all(&self) {
        if let Ok(mut guard) = self.index.lock() {
            guard.clear();
        }
        let _ = fs::remove_dir_all(&self.guard.root_dir);
    }

    /// Pre-allocates a destination path for streaming chunked uploads.
    pub fn allocate_stream_target(
        &self,
        filename: &str,
        kind: Option<ArtifactKind>,
    ) -> Result<(String, String, ArtifactKind, PathBuf)> {
        fs::create_dir_all(self.root_dir.as_path()).with_context(|| {
            format!(
                "failed to ensure artifact directory {}",
                self.root_dir.display()
            )
        })?;
        let safe_filename = sanitize_filename(filename);
        let resolved_kind = kind.unwrap_or_else(|| ArtifactKind::from_filename(&safe_filename));
        let id = generate_id();
        let dest_path = self.root_dir.join(format!("{id}-{safe_filename}"));
        Ok((id, safe_filename, resolved_kind, dest_path))
    }

    /// Finalizes a streamed file written to `dest_path` and inserts it into the index.
    pub fn commit_stream_target(
        &self,
        id: String,
        safe_filename: String,
        kind: ArtifactKind,
        dest_path: PathBuf,
        size_bytes: u64,
    ) -> Result<ArtifactRecord> {
        let record = ArtifactRecord {
            download_url: format!("/api/uploads/{id}"),
            id: id.clone(),
            filename: safe_filename,
            kind,
            size_bytes,
            path: dest_path,
            created_at: now_rfc3339_utc(),
        };
        let mut guard = self
            .index
            .lock()
            .map_err(|_| anyhow!("artifact store lock poisoned"))?;
        guard.insert(id, record.clone());
        Ok(record)
    }

    /// Saves raw bytes to `<root_dir>/<id>-<safe_filename>` and indexes the artifact.
    pub fn store_bytes(
        &self,
        filename: &str,
        kind: Option<ArtifactKind>,
        data: &[u8],
    ) -> Result<ArtifactRecord> {
        let safe_filename = sanitize_filename(filename);
        let resolved_kind = kind.unwrap_or_else(|| ArtifactKind::from_filename(&safe_filename));
        let id = generate_id();
        let dest_path = self.root_dir.join(format!("{id}-{safe_filename}"));

        fs::write(&dest_path, data)
            .with_context(|| format!("failed to write artifact to {}", dest_path.display()))?;

        let record = ArtifactRecord {
            download_url: format!("/api/uploads/{id}"),
            id: id.clone(),
            filename: safe_filename,
            kind: resolved_kind,
            size_bytes: data.len() as u64,
            path: dest_path,
            created_at: now_rfc3339_utc(),
        };

        let mut guard = self
            .index
            .lock()
            .map_err(|_| anyhow!("artifact store lock poisoned"))?;
        guard.insert(id, record.clone());
        Ok(record)
    }

    /// Creates a newly formatted FAT32 SD card image and registers it as `ArtifactKind::Sd`.
    pub fn create_sd_image(&self, name: Option<&str>, size_mb: u32) -> Result<ArtifactRecord> {
        let raw_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("sdcard.img");
        let mut safe_filename = sanitize_filename(raw_name);
        if ArtifactKind::from_filename(&safe_filename) != ArtifactKind::Sd {
            safe_filename.push_str(".img");
        }

        let id = generate_id();
        let dest_path = self.root_dir.join(format!("{id}-{safe_filename}"));
        let size_bytes = sdcard::create_formatted_fat32(&dest_path, size_mb)?;

        let record = ArtifactRecord {
            download_url: format!("/api/uploads/{id}"),
            id: id.clone(),
            filename: safe_filename,
            kind: ArtifactKind::Sd,
            size_bytes,
            path: dest_path,
            created_at: now_rfc3339_utc(),
        };

        let mut guard = self
            .index
            .lock()
            .map_err(|_| anyhow!("artifact store lock poisoned"))?;
        guard.insert(id, record.clone());
        Ok(record)
    }

    /// Registers an already-existing file on disk in the store index without copying it.
    pub fn register_existing_file(
        &self,
        filename: &str,
        kind: ArtifactKind,
        path: PathBuf,
    ) -> Result<ArtifactRecord> {
        let meta = fs::metadata(&path)
            .with_context(|| format!("failed to stat existing artifact {}", path.display()))?;
        if !meta.is_file() {
            bail!("artifact path is not a regular file: {}", path.display());
        }

        let safe_filename = sanitize_filename(filename);
        let id = generate_id();
        let record = ArtifactRecord {
            download_url: format!("/api/uploads/{id}"),
            id: id.clone(),
            filename: safe_filename,
            kind,
            size_bytes: meta.len(),
            path,
            created_at: now_rfc3339_utc(),
        };

        let mut guard = self
            .index
            .lock()
            .map_err(|_| anyhow!("artifact store lock poisoned"))?;
        guard.insert(id, record.clone());
        Ok(record)
    }

    /// Lists stored artifacts, optionally filtered by `kind_filter`.
    pub fn list(&self, kind_filter: Option<ArtifactKind>) -> Vec<ArtifactRecord> {
        let Ok(guard) = self.index.lock() else {
            return Vec::new();
        };
        let mut items: Vec<ArtifactRecord> = guard
            .values()
            .filter(|rec| kind_filter.is_none_or(|k| rec.kind == k))
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        items
    }

    /// Returns metadata for the artifact with `id`, if present.
    pub fn get(&self, id: &str) -> Option<ArtifactRecord> {
        let guard = self.index.lock().ok()?;
        guard.get(id).cloned()
    }

    /// Refreshes `size_bytes` for artifact `id` from disk metadata and returns the updated record.
    pub fn refresh_size(&self, id: &str) -> Option<ArtifactRecord> {
        let mut guard = self.index.lock().ok()?;
        let rec = guard.get_mut(id)?;
        if let Ok(meta) = fs::metadata(&rec.path) {
            rec.size_bytes = meta.len();
        }
        Some(rec.clone())
    }

    /// Removes artifact `id` from the store and deletes its backing file from disk.
    ///
    /// Returns `Ok(true)` if the artifact existed, or `Ok(false)` if `id` was unknown.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let removed = {
            let mut guard = self
                .index
                .lock()
                .map_err(|_| anyhow!("artifact store lock poisoned"))?;
            guard.remove(id)
        };

        let Some(rec) = removed else {
            return Ok(false);
        };

        match fs::remove_file(&rec.path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(true),
            Err(err) => Err(err).with_context(|| {
                format!("failed to delete artifact file {}", rec.path.display())
            }),
        }
    }
}

/// Strictly sanitizes a user-supplied filename to prevent path traversal and
/// invalid filesystem characters.
pub fn sanitize_filename(raw: &str) -> String {
    // Take only the final path component across both POSIX and Windows separators.
    let last_segment = raw
        .split(['/', '\\'])
        .rfind(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .unwrap_or("");

    let mut cleaned = String::with_capacity(last_segment.len());
    for ch in last_segment.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            cleaned.push(ch);
        } else if !ch.is_control() {
            cleaned.push('_');
        }
    }

    // Eliminate any embedded `..` sequences.
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }

    // Strip leading dots (avoid hidden dotfiles or `.` / `..`) and trailing dots/underscores.
    let trimmed = cleaned.trim_start_matches('.').trim_end_matches('.');
    if trimmed.is_empty() {
        return "artifact.bin".to_string();
    }

    if trimmed.len() <= MAX_FILENAME_LEN {
        trimmed.to_string()
    } else {
        // Preserve extension when truncating long filenames.
        match trimmed.rsplit_once('.') {
            Some((stem, ext)) if !ext.is_empty() && ext.len() <= 16 => {
                let keep = MAX_FILENAME_LEN.saturating_sub(ext.len() + 1);
                format!("{}.{}", &stem[..keep.min(stem.len())], ext)
            }
            _ => trimmed[..MAX_FILENAME_LEN].to_string(),
        }
    }
}

fn generate_id() -> String {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{ts_ms:012x}{seq:06x}")
}

fn now_rfc3339_utc() -> String {
    format_rfc3339_utc(SystemTime::now())
}

fn format_rfc3339_utc(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let sod = (secs % 86_400) as u32;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_unix_epoch: i64) -> (i32, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m as u32, d as u32)
}
