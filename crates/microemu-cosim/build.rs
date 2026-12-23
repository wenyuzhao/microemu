use flate2::Compression;
use flate2::write::GzEncoder;
use std::env;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_ESP_EMU_VERSION: &str = "1.5.0";
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn main() {
    let proto_dir = "../../proto";
    let files = protox::compile(["esp_cosim.proto"], [proto_dir])
        .expect("failed to compile proto/esp_cosim.proto with protox");
    prost_build::Config::new()
        .btree_map(["."])
        .compile_fds(files)
        .expect("failed to generate Rust protobuf bindings for esp_cosim.proto");
    println!("cargo:rerun-if-changed={proto_dir}/esp_cosim.proto");

    bundle_esp_emu();
}

fn bundle_esp_emu() {
    for var in [
        "MICROEMU_ESP_EMU_BIN",
        "MICROEMU_ESP_EMU_VERSION",
        "MICROEMU_ESP_EMU_SKIP_EMBED",
        "MICROEMU_ESP_EMU_FORCE_DOWNLOAD",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let gz_path = out_dir.join("esp-emu.bin.gz");
    let meta_path = out_dir.join("esp-emu.meta");
    let rs_path = out_dir.join("embedded_esp_emu.rs");

    if env::var("MICROEMU_ESP_EMU_SKIP_EMBED").as_deref() == Ok("1") {
        write_embedded_rs(&rs_path, None);
        return;
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let platform = target_platform(&target_os, &target_arch);

    let host = env::var("HOST").unwrap_or_default();
    let target = env::var("TARGET").unwrap_or_default();
    let force_download = env::var("MICROEMU_ESP_EMU_FORCE_DOWNLOAD").as_deref() == Ok("1");
    let custom_version = env::var("MICROEMU_ESP_EMU_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let version = custom_version
        .clone()
        .unwrap_or_else(|| DEFAULT_ESP_EMU_VERSION.to_string());

    // 1. Explicit MICROEMU_ESP_EMU_BIN override
    if let Some(explicit_bin) = env::var_os("MICROEMU_ESP_EMU_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        if explicit_bin.exists() {
            println!("cargo:rerun-if-changed={}", explicit_bin.display());
            let (len, mtime_ns) = file_stat_key(&explicit_bin);
            let source_desc = format!("env:{}:{len}:{mtime_ns}", explicit_bin.display());
            let hash =
                if let Some(cached_hash) = read_matching_meta(&meta_path, &gz_path, &source_desc) {
                    cached_hash
                } else {
                    compress_and_write_meta(&explicit_bin, &gz_path, &meta_path, &source_desc)
                };
            let version_label = format!("custom:{}", explicit_bin.display());
            write_embedded_rs(&rs_path, Some((&hash, &version_label)));
            return;
        }
        println!(
            "cargo:warning=MICROEMU_ESP_EMU_BIN={} does not exist; falling back to default resolution",
            explicit_bin.display()
        );
    }

    let Some(platform) = platform else {
        println!(
            "cargo:warning=no prebuilt esp-emu binary available for {target_os}/{target_arch}; building without embedded esp-emu"
        );
        write_embedded_rs(&rs_path, None);
        return;
    };

    // 2. Reuse existing OUT_DIR cache for matching target/version
    if !force_download
        && let Some((cached_desc, cached_hash)) = read_meta(&meta_path, &gz_path)
        && cache_matches_target_version(&cached_desc, platform, &version, custom_version.is_some())
    {
        let label = version_label_from_desc(&cached_desc, &version);
        write_embedded_rs(&rs_path, Some((&cached_hash, &label)));
        return;
    }

    // 3. On native builds without an explicit version pin or force-download, reuse local esp-emu
    if host == target
        && !force_download
        && custom_version.is_none()
        && let Some(local_bin) = find_local_esp_emu()
    {
        let source_desc = format!("target={platform};version={version};source=local");
        let hash = compress_and_write_meta(&local_bin, &gz_path, &meta_path, &source_desc);
        let label = version_label_from_desc(&source_desc, &version);
        write_embedded_rs(&rs_path, Some((&hash, &label)));
        return;
    }

    // 4. Download automatically from GitHub Releases
    let source_desc = format!("target={platform};version={version};source=release");
    let hash = download_and_compress(
        &out_dir,
        &version,
        platform,
        &gz_path,
        &meta_path,
        &source_desc,
    );
    write_embedded_rs(&rs_path, Some((&hash, &version)));
}

fn target_platform(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        _ => None,
    }
}

fn file_stat_key(path: &Path) -> (u64, u128) {
    let meta = fs::metadata(path).unwrap_or_else(|e| {
        panic!("failed to stat {}: {e}", path.display());
    });
    let len = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (len, mtime_ns)
}

fn read_meta(meta_path: &Path, gz_path: &Path) -> Option<(String, String)> {
    let gz_meta = fs::metadata(gz_path).ok()?;
    if !gz_meta.is_file() || gz_meta.len() == 0 {
        return None;
    }
    let content = fs::read_to_string(meta_path).ok()?;
    let (desc, hash) = content.trim().rsplit_once('|')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((desc.to_string(), hash.to_string()))
}

fn read_matching_meta(meta_path: &Path, gz_path: &Path, expected_desc: &str) -> Option<String> {
    let (desc, hash) = read_meta(meta_path, gz_path)?;
    if desc == expected_desc {
        Some(hash)
    } else {
        None
    }
}

fn cache_matches_target_version(
    desc: &str,
    platform: &str,
    version: &str,
    require_release: bool,
) -> bool {
    let release_key = format!("target={platform};version={version};source=release");
    if desc == release_key {
        return true;
    }
    if !require_release {
        let local_key = format!("target={platform};version={version};source=local");
        if desc == local_key {
            return true;
        }
    }
    false
}

fn version_label_from_desc(desc: &str, version: &str) -> String {
    if desc.ends_with(";source=local") {
        "local".to_string()
    } else {
        version.to_string()
    }
}

fn compress_and_write_meta(
    src_bin: &Path,
    gz_path: &Path,
    meta_path: &Path,
    source_desc: &str,
) -> String {
    // Remove stale metadata before writing the new archive.
    let _ = fs::remove_file(meta_path);

    let tmp_gz = gz_path.with_extension(format!("gz.tmp.{}", std::process::id()));
    let mut reader = BufReader::new(
        File::open(src_bin).unwrap_or_else(|e| panic!("failed to open {}: {e}", src_bin.display())),
    );
    let out_file = File::create(&tmp_gz)
        .unwrap_or_else(|e| panic!("failed to create {}: {e}", tmp_gz.display()));
    let mut encoder = GzEncoder::new(BufWriter::new(out_file), Compression::fast());

    let mut hash = FNV1A_OFFSET_BASIS;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", src_bin.display()));
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV1A_PRIME);
        }
        encoder.write_all(&buf[..n]).unwrap_or_else(|e| {
            panic!("failed to compress esp-emu into {}: {e}", tmp_gz.display())
        });
    }

    let mut buf_writer = encoder
        .finish()
        .unwrap_or_else(|e| panic!("failed to finalize gzip {}: {e}", tmp_gz.display()));
    buf_writer
        .flush()
        .unwrap_or_else(|e| panic!("failed to flush gzip {}: {e}", tmp_gz.display()));
    drop(buf_writer);

    fs::rename(&tmp_gz, gz_path).unwrap_or_else(|e| {
        panic!(
            "failed to rename {} to {}: {e}",
            tmp_gz.display(),
            gz_path.display()
        )
    });

    let hash_hex = format!("{hash:016x}");
    fs::write(meta_path, format!("{source_desc}|{hash_hex}\n"))
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", meta_path.display()));
    hash_hex
}

fn find_local_esp_emu() -> Option<PathBuf> {
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(home).join(".local/bin/esp-emu");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        let bin_name = if cfg!(windows) {
            "esp-emu.exe"
        } else {
            "esp-emu"
        };
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn download_and_compress(
    out_dir: &Path,
    version: &str,
    platform: &str,
    gz_path: &Path,
    meta_path: &Path,
    source_desc: &str,
) -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = out_dir.join(format!("esp-emu-dl-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&tmp_dir)
        .unwrap_or_else(|e| panic!("failed to create temp dir {}: {e}", tmp_dir.display()));
    let _guard = TempDirGuard(tmp_dir.clone());

    let archive_name = format!("esp-emu-{version}-{platform}.tar.gz");
    let release_base =
        format!("https://github.com/espressif/esp-emulator/releases/download/v{version}");
    let archive_url = format!("{release_base}/{archive_name}");
    let archive_path = tmp_dir.join(&archive_name);

    let status = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&archive_path)
        .arg(&archive_url)
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke curl to download {archive_url}: {e}"));
    if !status.success() {
        panic!("curl failed ({status}) downloading {archive_url}");
    }

    verify_sha256_best_effort(&tmp_dir, &release_base, &archive_name, &archive_path);

    let extract_dir = tmp_dir.join("extract");
    fs::create_dir_all(&extract_dir)
        .unwrap_or_else(|e| panic!("failed to create {}: {e}", extract_dir.display()));
    let tar_status = Command::new("tar")
        .args(["-xzf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&extract_dir)
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke tar on {}: {e}", archive_path.display()));
    if !tar_status.success() {
        panic!(
            "tar failed ({tar_status}) extracting {}",
            archive_path.display()
        );
    }

    let bin_path = locate_extracted_binary(&extract_dir, version, platform).unwrap_or_else(|| {
        panic!("could not locate esp-emu binary inside extracted archive {archive_name}")
    });

    compress_and_write_meta(&bin_path, gz_path, meta_path, source_desc)
}

fn verify_sha256_best_effort(
    tmp_dir: &Path,
    release_base: &str,
    archive_name: &str,
    archive_path: &Path,
) {
    let sums_url = format!("{release_base}/SHA256SUMS");
    let sums_path = tmp_dir.join("SHA256SUMS");
    let Ok(status) = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&sums_path)
        .arg(&sums_url)
        .status()
    else {
        println!(
            "cargo:warning=curl failed while fetching {sums_url}; skipping SHA256 verification"
        );
        return;
    };
    if !status.success() {
        println!("cargo:warning=could not download {sums_url}; skipping SHA256 verification");
        return;
    }

    let Ok(sums_content) = fs::read_to_string(&sums_path) else {
        return;
    };
    let expected = sums_content.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let digest = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name == archive_name || name.ends_with(&format!("/{archive_name}")) {
            Some(digest.to_ascii_lowercase())
        } else {
            None
        }
    });
    let Some(expected) = expected else {
        println!(
            "cargo:warning={archive_name} not listed in SHA256SUMS; skipping SHA256 verification"
        );
        return;
    };

    let actual = compute_sha256(archive_path);
    let Some(actual) = actual else {
        println!(
            "cargo:warning=neither sha256sum nor shasum available; skipping SHA256 verification"
        );
        return;
    };

    if actual != expected {
        panic!("SHA256 mismatch for {archive_name}: expected {expected}, got {actual}");
    }
}

fn compute_sha256(path: &Path) -> Option<String> {
    let tools: &[(&str, &[&str])] = &[("sha256sum", &[]), ("shasum", &["-a", "256"])];
    for &(tool, args) in tools {
        let Ok(output) = Command::new(tool).args(args).arg(path).output() else {
            continue;
        };
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(digest) = stdout.split_whitespace().next()
                && digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Some(digest.to_ascii_lowercase());
            }
        }
    }
    None
}

fn locate_extracted_binary(extract_dir: &Path, version: &str, platform: &str) -> Option<PathBuf> {
    let candidates = [
        extract_dir
            .join(format!("esp-emu-{version}-{platform}"))
            .join("esp-emu"),
        extract_dir.join("esp-emu"),
    ];
    for candidate in candidates {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    find_named_file(extract_dir, "esp-emu")
}

fn find_named_file(dir: &Path, target_name: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|n| n.to_str()) == Some(target_name) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_named_file(&path, target_name)
        {
            return Some(found);
        }
    }
    None
}

fn write_embedded_rs(rs_path: &Path, embedded: Option<(&str, &str)>) {
    let content = match embedded {
        Some((hash, version)) => format!(
            "pub const EMBEDDED_ESP_EMU_GZ: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/esp-emu.bin.gz\"));\n\
             pub const EMBEDDED_ESP_EMU_HASH: &str = {hash:?};\n\
             pub const EMBEDDED_ESP_EMU_VERSION: &str = {version:?};\n"
        ),
        None => "pub const EMBEDDED_ESP_EMU_GZ: &[u8] = &[];\n\
                 pub const EMBEDDED_ESP_EMU_HASH: &str = \"\";\n\
                 pub const EMBEDDED_ESP_EMU_VERSION: &str = \"\";\n"
            .to_string(),
    };
    fs::write(rs_path, content)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", rs_path.display()));
}
