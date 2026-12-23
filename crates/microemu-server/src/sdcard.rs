//! Pure-Rust FAT32 SD card image creator, reader, and writer.
//!
//! Produces MBR-partitioned FAT32 images (and transparently reads/writes both
//! MBR-partitioned and superfloppy FAT32 images) with full VFAT Long File Name
//! (LFN) and 8.3 Short File Name (SFN) support, compatible with ESP-IDF FatFs
//! (`esp_vfs_fat_sdspi_mount` / `esp_vfs_fat_sdmmc_mount`), Linux, macOS,
//! Windows, and `fsck.vfat`.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

fn image_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(canonical)
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Minimum FAT32 SD card image size in MiB (guarantees >= 65,525 data clusters).
pub const MIN_SIZE_MB: u32 = 33;
/// Default FAT32 SD card image size in MiB.
pub const DEFAULT_SIZE_MB: u32 = 64;
/// Maximum FAT32 SD card image size in MiB.
pub const MAX_SIZE_MB: u32 = 1024;

const SECTOR_SIZE: u32 = 512;
const MBR_PART_LBA_DEFAULT: u32 = 2048;
const MBR_PART_LBA_COMPACT: u32 = 63;
const FAT32_MIN_CLUSTERS: u32 = 65_525;
const FAT32_RESERVED_SECTORS: u16 = 32;
const FAT32_NUM_FATS: u8 = 2;
const FAT32_ROOT_CLUSTER: u32 = 2;
const FAT32_FSINFO_SECTOR: u16 = 1;
const FAT32_BACKUP_BOOT_SECTOR: u16 = 6;
const FAT32_MASK: u32 = 0x0FFF_FFFF;
const FAT32_EOC: u32 = 0x0FFF_FFFF;
const FAT32_EOC_MIN: u32 = 0x0FFF_FFF8;
const FAT32_BAD_CLUSTER: u32 = 0x0FFF_FFF7;
const FSINFO_LEAD_SIG: u32 = 0x4161_5252;
const FSINFO_STRUC_SIG: u32 = 0x6141_7272;
const FSINFO_TRAIL_SIG: u32 = 0xAA55_0000;
const FSINFO_UNKNOWN: u32 = 0xFFFF_FFFF;

const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LFN: u8 = 0x0F;

const MAX_LFN_UTF16_LEN: usize = 255;

/// Metadata for a single file or directory inside a FAT32 SD card image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// Creates a new MBR-partitioned, FAT32-formatted SD card image at `path`.
///
/// `size_mb` is normalized into `MIN_SIZE_MB..=MAX_SIZE_MB` (with `0` selecting
/// `DEFAULT_SIZE_MB`) so that the resulting volume always has `>= 65,525` data
/// clusters as required by the FAT32 specification.
///
/// Returns the created image size in bytes.
pub fn create_formatted_fat32(path: &Path, size_mb: u32) -> Result<u64> {
    let _img_lock = image_lock(path);
    let _img_guard = _img_lock.lock().unwrap_or_else(|e| e.into_inner());
    let clamped_mb = if size_mb == 0 {
        DEFAULT_SIZE_MB
    } else {
        size_mb.clamp(MIN_SIZE_MB, MAX_SIZE_MB)
    };

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let total_bytes = u64::from(clamped_mb) * 1024 * 1024;
    let total_sectors = u32::try_from(total_bytes / u64::from(SECTOR_SIZE))
        .context("SD card image exceeds 32-bit LBA sector count")?;

    let sectors_per_cluster: u8 = match clamped_mb {
        ..=256 => 1,
        257..=512 => 2,
        _ => 4,
    };

    // Prefer standard 1 MiB (LBA 2048) partition alignment; at exactly 33 MiB
    // use LBA 63 so the partition retains >= 65,525 clusters.
    let part_lba = if clamped_mb >= 34 {
        MBR_PART_LBA_DEFAULT
    } else {
        MBR_PART_LBA_COMPACT
    };
    let part_sectors = total_sectors
        .checked_sub(part_lba)
        .ok_or_else(|| anyhow!("image too small for partition offset"))?;

    let rsvd_sectors = u32::from(FAT32_RESERVED_SECTORS);
    let spc = u32::from(sectors_per_cluster);
    let num_fats = u32::from(FAT32_NUM_FATS);

    // Exact minimal FAT size (in 512-byte sectors) covering all clusters 0..=cluster_count+1.
    let fat_sectors = (part_sectors - rsvd_sectors + 2 * spc).div_ceil(128 * spc + num_fats);
    let data_sectors = part_sectors
        .checked_sub(rsvd_sectors + num_fats * fat_sectors)
        .ok_or_else(|| anyhow!("insufficient sectors for FAT32 data region"))?;
    let cluster_count = data_sectors / spc;

    if cluster_count < FAT32_MIN_CLUSTERS {
        bail!(
            "computed FAT32 cluster count {} is below specification minimum {}",
            cluster_count,
            FAT32_MIN_CLUSTERS
        );
    }
    if fat_sectors * 128 < cluster_count + 2 {
        bail!("computed FAT size does not cover all data clusters");
    }

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("failed to create SD image {}", path.display()))?;
    file.set_len(total_bytes)
        .with_context(|| format!("failed to size SD image {}", path.display()))?;

    // 1. Write MBR at LBA 0.
    let mbr = build_mbr(part_lba, part_sectors);
    write_sector(&mut file, 0, &mbr)?;

    // 2. Write FAT32 BPB at part_lba and backup at part_lba + 6.
    let vol_id = current_volume_id();
    let bpb = build_fat32_bpb(
        part_lba,
        part_sectors,
        sectors_per_cluster,
        fat_sectors,
        vol_id,
    );
    write_sector(&mut file, u64::from(part_lba), &bpb)?;
    write_sector(
        &mut file,
        u64::from(part_lba) + u64::from(FAT32_BACKUP_BOOT_SECTOR),
        &bpb,
    )?;

    // 3. Write FSInfo at part_lba + 1 and backup at part_lba + 7.
    let fsinfo = build_fsinfo(cluster_count - 1, FAT32_ROOT_CLUSTER + 1);
    write_sector(
        &mut file,
        u64::from(part_lba) + u64::from(FAT32_FSINFO_SECTOR),
        &fsinfo,
    )?;
    write_sector(
        &mut file,
        u64::from(part_lba) + u64::from(FAT32_BACKUP_BOOT_SECTOR) + 1,
        &fsinfo,
    )?;

    // 4. Initialize FAT1 and FAT2 first sectors: FAT[0], FAT[1], FAT[2] (root dir EOC).
    let mut fat_sec0 = [0u8; SECTOR_SIZE as usize];
    fat_sec0[0..4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes());
    fat_sec0[4..8].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    fat_sec0[8..12].copy_from_slice(&FAT32_EOC.to_le_bytes());

    let fat1_lba = u64::from(part_lba) + u64::from(rsvd_sectors);
    let fat2_lba = fat1_lba + u64::from(fat_sectors);
    write_sector(&mut file, fat1_lba, &fat_sec0)?;
    write_sector(&mut file, fat2_lba, &fat_sec0)?;

    // 5. Initialize root directory cluster 2 with the matching volume label entry
    //    (keeps BS_VolLab and root directory volume label consistent for fsck.vfat).
    let root_lba = fat1_lba + u64::from(num_fats) * u64::from(fat_sectors);
    let (date, time, tenth) = current_fat_timestamp();
    let vol_entry = build_sfn_entry(*b"MICROEMU   ", ATTR_VOLUME_ID, 0, 0, date, time, tenth);
    let mut root_sec0 = [0u8; SECTOR_SIZE as usize];
    root_sec0[0..32].copy_from_slice(&vol_entry);
    write_sector(&mut file, root_lba, &root_sec0)?;
    let zero_sector = [0u8; SECTOR_SIZE as usize];
    for s in 1..u64::from(spc) {
        write_sector(&mut file, root_lba + s, &zero_sector)?;
    }

    file.flush()
        .with_context(|| format!("failed to flush SD image {}", path.display()))?;
    Ok(total_bytes)
}

/// Lists immediate entries in `dir_path` inside the FAT32 image at `img_path`.
///
/// Entries are sorted with directories first, then case-insensitively by name.
pub fn list_dir(img_path: &Path, dir_path: &str) -> Result<Vec<SdEntry>> {
    let _img_lock = image_lock(img_path);
    let _img_guard = _img_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut vol = Fat32Volume::open(img_path, false)?;
    let norm = normalize_path(dir_path)?;
    let dir_cluster = vol.resolve_dir(&norm)?;
    let mut entries = vol.read_dir_sd_entries(dir_cluster, &norm)?;
    sort_entries(&mut entries);
    Ok(entries)
}

/// Recursively lists all files and directories under `dir_path`.
pub fn list_recursive(img_path: &Path, dir_path: &str) -> Result<Vec<SdEntry>> {
    let _img_lock = image_lock(img_path);
    let _img_guard = _img_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut vol = Fat32Volume::open(img_path, false)?;
    let norm = normalize_path(dir_path)?;
    let dir_cluster = vol.resolve_dir(&norm)?;
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    vol.collect_recursive(dir_cluster, &norm, &mut visited, &mut out)?;
    Ok(out)
}

/// Reads the full byte contents of `file_path` from the FAT32 image at `img_path`.
pub fn read_file(img_path: &Path, file_path: &str) -> Result<Vec<u8>> {
    let _img_lock = image_lock(img_path);
    let _img_guard = _img_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut vol = Fat32Volume::open(img_path, false)?;
    let norm = normalize_path(file_path)?;
    let (parent, name) = split_parent_and_name(&norm)?;
    let parent_cluster = vol.resolve_dir(&parent)?;
    let entry = vol
        .find_entry_in_dir(parent_cluster, &name)?
        .ok_or_else(|| anyhow!("file not found: {norm}"))?;
    if entry.is_dir {
        bail!("path is a directory, not a file: {norm}");
    }
    vol.read_file_data(entry.first_cluster, entry.file_size)
}

/// Writes `data` to `file_path` inside the FAT32 image at `img_path`.
///
/// Missing parent directories are created automatically. If `file_path` already
/// exists as a file, its old cluster chain is freed and its entry is updated.
pub fn write_file(img_path: &Path, file_path: &str, data: &[u8]) -> Result<()> {
    let _img_lock = image_lock(img_path);
    let _img_guard = _img_lock.lock().unwrap_or_else(|e| e.into_inner());
    let file_size =
        u32::try_from(data.len()).map_err(|_| anyhow!("file exceeds FAT32 4 GiB limit"))?;
    let mut vol = Fat32Volume::open(img_path, true)?;
    let norm = normalize_path(file_path)?;
    let (parent, name) = split_parent_and_name(&norm)?;
    validate_filename(&name)?;

    let parent_cluster = vol.ensure_dir(&parent)?;
    if let Some(existing) = vol.find_entry_in_dir(parent_cluster, &name)? {
        if existing.is_dir {
            bail!("cannot overwrite directory with file: {norm}");
        }
        if existing.first_cluster >= 2 {
            vol.free_chain(existing.first_cluster)?;
        }
        let new_cluster = if data.is_empty() {
            0
        } else {
            vol.allocate_and_write_data(data)?
        };
        vol.update_file_sfn_in_place(parent_cluster, existing.sfn_slot, new_cluster, file_size)?;
    } else {
        let first_cluster = if data.is_empty() {
            0
        } else {
            vol.allocate_and_write_data(data)?
        };
        vol.add_dir_entry(
            parent_cluster,
            &name,
            ATTR_ARCHIVE,
            first_cluster,
            file_size,
        )?;
    }

    vol.flush()
}

/// Creates directory `dir_path` and any missing parent directories (`mkdir -p` semantics).
pub fn mkdir(img_path: &Path, dir_path: &str) -> Result<()> {
    let _img_lock = image_lock(img_path);
    let _img_guard = _img_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut vol = Fat32Volume::open(img_path, true)?;
    let norm = normalize_path(dir_path)?;
    vol.ensure_dir(&norm)?;
    vol.flush()
}

/// Deletes a file or recursively deletes a directory at `target_path`.
pub fn delete(img_path: &Path, target_path: &str) -> Result<()> {
    let _img_lock = image_lock(img_path);
    let _img_guard = _img_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut vol = Fat32Volume::open(img_path, true)?;
    let norm = normalize_path(target_path)?;
    let (parent, name) = split_parent_and_name(&norm)?;
    let parent_cluster = vol.resolve_dir(&parent)?;
    let entry = vol
        .find_entry_in_dir(parent_cluster, &name)?
        .ok_or_else(|| anyhow!("path not found: {norm}"))?;

    if entry.is_dir {
        let mut visited = HashSet::new();
        vol.delete_dir_contents(entry.first_cluster, &mut visited)?;
        if entry.first_cluster >= 2 {
            vol.free_chain(entry.first_cluster)?;
        }
    } else if entry.first_cluster >= 2 {
        vol.free_chain(entry.first_cluster)?;
    }

    vol.mark_slots_deleted(parent_cluster, entry.start_slot, entry.sfn_slot)?;
    vol.flush()
}

// ---------------------------------------------------------------------------
// Volume state & low-level FAT32 operations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DirEntry {
    name: String,
    is_dir: bool,
    first_cluster: u32,
    file_size: u32,
    start_slot: usize,
    sfn_slot: usize,
}

struct Fat32Volume {
    file: File,
    part_lba: u64,
    bytes_per_sector: u32,
    sectors_per_cluster: u32,
    reserved_sectors: u32,
    num_fats: u32,
    fat_sectors: u32,
    root_cluster: u32,
    fsinfo_sector: u16,
    cluster_count: u32,
    first_data_sector: u64,
    fat_bytes: Vec<u8>,
    dirty_fat_sectors: BTreeSet<u32>,
    free_count: Option<u32>,
    next_free: u32,
    fsinfo_valid: bool,
    fsinfo_dirty: bool,
}

impl Fat32Volume {
    fn open(path: &Path, writable: bool) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .with_context(|| format!("failed to open SD image {}", path.display()))?;

        let file_len = file
            .metadata()
            .with_context(|| format!("failed to stat SD image {}", path.display()))?
            .len();
        if file_len < u64::from(SECTOR_SIZE) {
            bail!("image is smaller than one 512-byte sector");
        }

        let (part_lba, bpb) = detect_fat32_bpb(&mut file, file_len)?;

        let bytes_per_sector = u32::from(u16::from_le_bytes([bpb[11], bpb[12]]));
        let sectors_per_cluster = u32::from(bpb[13]);
        let reserved_sectors = u32::from(u16::from_le_bytes([bpb[14], bpb[15]]));
        let num_fats = u32::from(bpb[16]);
        let total_sectors = u32::from_le_bytes([bpb[32], bpb[33], bpb[34], bpb[35]]);
        let fat_sectors = u32::from_le_bytes([bpb[36], bpb[37], bpb[38], bpb[39]]);
        let root_cluster = u32::from_le_bytes([bpb[44], bpb[45], bpb[46], bpb[47]]) & FAT32_MASK;
        let fsinfo_sector = u16::from_le_bytes([bpb[48], bpb[49]]);

        let first_data_rel =
            u64::from(reserved_sectors) + u64::from(num_fats) * u64::from(fat_sectors);
        if u64::from(total_sectors) <= first_data_rel {
            bail!("invalid FAT32 BPB: data region size is zero");
        }
        let data_sectors = u64::from(total_sectors) - first_data_rel;
        let cluster_count = u32::try_from(data_sectors / u64::from(sectors_per_cluster))
            .context("cluster count overflow")?;
        if cluster_count == 0 || root_cluster < 2 || root_cluster >= cluster_count + 2 {
            bail!("invalid FAT32 cluster geometry");
        }

        // Load FAT1 into memory.
        let fat_byte_len = usize::try_from(u64::from(fat_sectors) * u64::from(bytes_per_sector))
            .context("FAT table too large")?;
        let mut fat_bytes = vec![0u8; fat_byte_len];
        let fat1_offset = (part_lba + u64::from(reserved_sectors)) * u64::from(bytes_per_sector);
        file.seek(SeekFrom::Start(fat1_offset))?;
        file.read_exact(&mut fat_bytes)
            .context("failed to read FAT1 table")?;

        // Read FSInfo if present and valid.
        let mut free_count = None;
        let mut next_free = FAT32_ROOT_CLUSTER + 1;
        let mut fsinfo_valid = false;
        if fsinfo_sector > 0 && u32::from(fsinfo_sector) < reserved_sectors {
            let mut fsi = vec![0u8; bytes_per_sector as usize];
            let fsi_off = (part_lba + u64::from(fsinfo_sector)) * u64::from(bytes_per_sector);
            if file.seek(SeekFrom::Start(fsi_off)).is_ok() && file.read_exact(&mut fsi).is_ok() {
                let lead = u32::from_le_bytes([fsi[0], fsi[1], fsi[2], fsi[3]]);
                let struc = u32::from_le_bytes([fsi[484], fsi[485], fsi[486], fsi[487]]);
                let trail = u32::from_le_bytes([fsi[508], fsi[509], fsi[510], fsi[511]]);
                if lead == FSINFO_LEAD_SIG && struc == FSINFO_STRUC_SIG && trail == FSINFO_TRAIL_SIG
                {
                    fsinfo_valid = true;
                    let fc = u32::from_le_bytes([fsi[488], fsi[489], fsi[490], fsi[491]]);
                    if fc != FSINFO_UNKNOWN && fc <= cluster_count {
                        free_count = Some(fc);
                    }
                    let nf = u32::from_le_bytes([fsi[492], fsi[493], fsi[494], fsi[495]]);
                    if nf >= 2 && nf < cluster_count + 2 {
                        next_free = nf;
                    }
                }
            }
        }

        Ok(Self {
            file,
            part_lba,
            bytes_per_sector,
            sectors_per_cluster,
            reserved_sectors,
            num_fats,
            fat_sectors,
            root_cluster,
            fsinfo_sector,
            cluster_count,
            first_data_sector: part_lba + first_data_rel,
            fat_bytes,
            dirty_fat_sectors: BTreeSet::new(),
            free_count,
            next_free,
            fsinfo_valid,
            fsinfo_dirty: false,
        })
    }

    fn cluster_size(&self) -> usize {
        (self.bytes_per_sector * self.sectors_per_cluster) as usize
    }

    fn max_cluster(&self) -> u32 {
        self.cluster_count + 1
    }

    fn cluster_offset(&self, cluster: u32) -> Result<u64> {
        if cluster < 2 || cluster > self.max_cluster() {
            bail!(
                "cluster {} out of range 2..={}",
                cluster,
                self.max_cluster()
            );
        }
        let lba =
            self.first_data_sector + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster);
        Ok(lba * u64::from(self.bytes_per_sector))
    }

    fn fat_entry(&self, cluster: u32) -> Result<u32> {
        let off = (cluster as usize)
            .checked_mul(4)
            .ok_or_else(|| anyhow!("FAT index overflow"))?;
        if off + 4 > self.fat_bytes.len() {
            bail!("FAT entry {} out of bounds", cluster);
        }
        Ok(u32::from_le_bytes([
            self.fat_bytes[off],
            self.fat_bytes[off + 1],
            self.fat_bytes[off + 2],
            self.fat_bytes[off + 3],
        ]) & FAT32_MASK)
    }

    fn set_fat_entry(&mut self, cluster: u32, value: u32) -> Result<()> {
        let off = (cluster as usize)
            .checked_mul(4)
            .ok_or_else(|| anyhow!("FAT index overflow"))?;
        if off + 4 > self.fat_bytes.len() {
            bail!("FAT entry {} out of bounds", cluster);
        }
        // Preserve top 4 reserved bits per FAT32 specification.
        let existing = u32::from_le_bytes([
            self.fat_bytes[off],
            self.fat_bytes[off + 1],
            self.fat_bytes[off + 2],
            self.fat_bytes[off + 3],
        ]);
        let merged = (existing & !FAT32_MASK) | (value & FAT32_MASK);
        self.fat_bytes[off..off + 4].copy_from_slice(&merged.to_le_bytes());
        let fat_sector = (off as u32) / self.bytes_per_sector;
        self.dirty_fat_sectors.insert(fat_sector);
        Ok(())
    }

    fn ensure_free_count(&mut self) -> Result<u32> {
        if let Some(fc) = self.free_count {
            return Ok(fc);
        }
        let mut free = 0u32;
        for c in 2..=self.max_cluster() {
            if self.fat_entry(c)? == 0 {
                free += 1;
            }
        }
        self.free_count = Some(free);
        Ok(free)
    }

    fn cluster_chain(&self, start_cluster: u32) -> Result<Vec<u32>> {
        if start_cluster < 2 {
            return Ok(Vec::new());
        }
        let mut chain = Vec::new();
        let mut cur = start_cluster;
        let max_len = self.cluster_count as usize;
        loop {
            if cur < 2 || cur > self.max_cluster() {
                bail!("corrupt FAT chain: invalid cluster {}", cur);
            }
            chain.push(cur);
            if chain.len() > max_len {
                bail!("corrupt FAT chain: cycle detected at cluster {}", cur);
            }
            let next = self.fat_entry(cur)?;
            if next >= FAT32_EOC_MIN {
                break;
            }
            if next == 0 || next == FAT32_BAD_CLUSTER {
                bail!("corrupt FAT chain: unexpected entry 0x{next:08X} at cluster {cur}");
            }
            cur = next;
        }
        Ok(chain)
    }

    fn read_cluster(&mut self, cluster: u32) -> Result<Vec<u8>> {
        let off = self.cluster_offset(cluster)?;
        let mut buf = vec![0u8; self.cluster_size()];
        self.file.seek(SeekFrom::Start(off))?;
        self.file.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn write_cluster(&mut self, cluster: u32, data: &[u8]) -> Result<()> {
        let csize = self.cluster_size();
        if data.len() != csize {
            bail!("write_cluster expected {} bytes, got {}", csize, data.len());
        }
        let off = self.cluster_offset(cluster)?;
        self.file.seek(SeekFrom::Start(off))?;
        self.file.write_all(data)?;
        Ok(())
    }

    fn allocate_cluster(&mut self, zero_fill: bool) -> Result<u32> {
        let free = self.ensure_free_count()?;
        if free == 0 {
            bail!("FAT32 volume has no free clusters left");
        }
        let max_c = self.max_cluster();
        let start = self.next_free.clamp(2, max_c);
        let mut found = None;

        for c in start..=max_c {
            if self.fat_entry(c)? == 0 {
                found = Some(c);
                break;
            }
        }
        if found.is_none() {
            for c in 2..start {
                if self.fat_entry(c)? == 0 {
                    found = Some(c);
                    break;
                }
            }
        }

        let cluster = found.ok_or_else(|| anyhow!("FAT32 volume is full"))?;
        self.set_fat_entry(cluster, FAT32_EOC)?;
        if let Some(fc) = self.free_count.as_mut() {
            *fc = fc.saturating_sub(1);
        }
        self.next_free = if cluster < max_c { cluster + 1 } else { 2 };
        self.fsinfo_dirty = true;

        if zero_fill {
            let zeros = vec![0u8; self.cluster_size()];
            self.write_cluster(cluster, &zeros)?;
        }
        Ok(cluster)
    }

    fn free_chain(&mut self, start_cluster: u32) -> Result<()> {
        if start_cluster < 2 {
            return Ok(());
        }
        let chain = self.cluster_chain(start_cluster)?;
        let _ = self.ensure_free_count()?;
        for c in chain {
            self.set_fat_entry(c, 0)?;
            if let Some(fc) = self.free_count.as_mut() {
                *fc = fc.saturating_add(1).min(self.cluster_count);
            }
            if c < self.next_free {
                self.next_free = c;
            }
            self.fsinfo_dirty = true;
        }
        Ok(())
    }

    fn allocate_and_write_data(&mut self, data: &[u8]) -> Result<u32> {
        if data.is_empty() {
            return Ok(0);
        }
        let csize = self.cluster_size();
        let needed = data.len().div_ceil(csize);
        let free = self.ensure_free_count()?;
        if (free as usize) < needed {
            bail!(
                "insufficient free space on FAT32 volume: need {} clusters, have {}",
                needed,
                free
            );
        }

        let mut clusters = Vec::with_capacity(needed);
        for _ in 0..needed {
            let c = self.allocate_cluster(false)?;
            clusters.push(c);
        }
        for pair in clusters.windows(2) {
            self.set_fat_entry(pair[0], pair[1])?;
        }
        if let Some(&last) = clusters.last() {
            self.set_fat_entry(last, FAT32_EOC)?;
        }

        let mut buf = vec![0u8; csize];
        for (idx, &cluster) in clusters.iter().enumerate() {
            let start = idx * csize;
            let end = (start + csize).min(data.len());
            let chunk = &data[start..end];
            buf[..chunk.len()].copy_from_slice(chunk);
            if chunk.len() < csize {
                buf[chunk.len()..].fill(0);
            }
            self.write_cluster(cluster, &buf)?;
        }

        Ok(clusters[0])
    }

    fn read_file_data(&mut self, first_cluster: u32, file_size: u32) -> Result<Vec<u8>> {
        if file_size == 0 {
            return Ok(Vec::new());
        }
        if first_cluster < 2 {
            bail!(
                "corrupt file entry: size is {} bytes but first_cluster is {}",
                file_size,
                first_cluster
            );
        }
        let chain = self.cluster_chain(first_cluster)?;
        let expected_size = file_size as usize;
        if chain.len() * self.cluster_size() < expected_size {
            bail!(
                "corrupt file chain: chain holds {} bytes, file size is {}",
                chain.len() * self.cluster_size(),
                expected_size
            );
        }
        let mut out = Vec::with_capacity(expected_size);
        for cluster in chain {
            if out.len() >= expected_size {
                break;
            }
            let block = self.read_cluster(cluster)?;
            let take = (expected_size - out.len()).min(block.len());
            out.extend_from_slice(&block[..take]);
        }
        Ok(out)
    }

    fn flush(&mut self) -> Result<()> {
        let bps = u64::from(self.bytes_per_sector);
        let dirty: Vec<u32> = self.dirty_fat_sectors.iter().copied().collect();
        for fat_sec in dirty {
            let byte_off = (fat_sec as usize) * (self.bytes_per_sector as usize);
            let slice = &self.fat_bytes[byte_off..byte_off + (self.bytes_per_sector as usize)];
            for fat_idx in 0..self.num_fats {
                let lba = self.part_lba
                    + u64::from(self.reserved_sectors)
                    + u64::from(fat_idx) * u64::from(self.fat_sectors)
                    + u64::from(fat_sec);
                self.file.seek(SeekFrom::Start(lba * bps))?;
                self.file.write_all(slice)?;
            }
        }
        self.dirty_fat_sectors.clear();

        if self.fsinfo_dirty && self.fsinfo_valid {
            let fc = self.free_count.unwrap_or(FSINFO_UNKNOWN);
            let fsi = build_fsinfo(fc, self.next_free);
            let fsi_off = (self.part_lba + u64::from(self.fsinfo_sector)) * bps;
            self.file.seek(SeekFrom::Start(fsi_off))?;
            self.file.write_all(&fsi)?;
            self.fsinfo_dirty = false;
        }

        self.file.flush()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Directory reading & path resolution
    // -----------------------------------------------------------------------

    fn read_dir_raw(&mut self, dir_cluster: u32) -> Result<(Vec<u32>, Vec<u8>)> {
        let chain = self.cluster_chain(dir_cluster)?;
        let mut raw = Vec::with_capacity(chain.len() * self.cluster_size());
        for &c in &chain {
            let block = self.read_cluster(c)?;
            raw.extend_from_slice(&block);
        }
        Ok((chain, raw))
    }

    fn parse_dir_entries(
        &mut self,
        dir_cluster: u32,
    ) -> Result<(Vec<DirEntry>, HashSet<[u8; 11]>)> {
        let (_chain, raw) = self.read_dir_raw(dir_cluster)?;
        let total_slots = raw.len() / 32;

        let mut entries = Vec::new();
        let mut existing_sfns = HashSet::new();

        let mut lfn_parts: Vec<(u8, [u16; 13])> = Vec::new();
        let mut lfn_chksum: Option<u8> = None;
        let mut lfn_expected_ord: Option<u8> = None;
        let mut lfn_start_slot: Option<usize> = None;

        let reset_lfn = |parts: &mut Vec<(u8, [u16; 13])>,
                         chk: &mut Option<u8>,
                         exp: &mut Option<u8>,
                         start: &mut Option<usize>| {
            parts.clear();
            *chk = None;
            *exp = None;
            *start = None;
        };

        for slot in 0..total_slots {
            let rec = &raw[slot * 32..(slot + 1) * 32];
            let first = rec[0];
            if first == 0x00 {
                break;
            }
            if first == 0xE5 {
                reset_lfn(
                    &mut lfn_parts,
                    &mut lfn_chksum,
                    &mut lfn_expected_ord,
                    &mut lfn_start_slot,
                );
                continue;
            }

            let attr = rec[11];
            if attr == ATTR_LFN {
                let ldir_type = rec[12];
                let ldir_clus = u16::from_le_bytes([rec[26], rec[27]]);
                if ldir_type != 0 || ldir_clus != 0 {
                    reset_lfn(
                        &mut lfn_parts,
                        &mut lfn_chksum,
                        &mut lfn_expected_ord,
                        &mut lfn_start_slot,
                    );
                    continue;
                }
                let ord = rec[0];
                let chksum = rec[13];
                let chars = decode_lfn_entry_chars(rec);
                if (ord & 0x40) != 0 {
                    let seq = ord & 0x1F;
                    if (1..=20).contains(&seq) {
                        lfn_parts.clear();
                        lfn_parts.push((seq, chars));
                        lfn_chksum = Some(chksum);
                        lfn_expected_ord = Some(seq - 1);
                        lfn_start_slot = Some(slot);
                    } else {
                        reset_lfn(
                            &mut lfn_parts,
                            &mut lfn_chksum,
                            &mut lfn_expected_ord,
                            &mut lfn_start_slot,
                        );
                    }
                } else if lfn_expected_ord == Some(ord) && ord >= 1 && lfn_chksum == Some(chksum) {
                    lfn_parts.push((ord, chars));
                    lfn_expected_ord = Some(ord - 1);
                } else {
                    reset_lfn(
                        &mut lfn_parts,
                        &mut lfn_chksum,
                        &mut lfn_expected_ord,
                        &mut lfn_start_slot,
                    );
                }
                continue;
            }

            // Volume label entry: skip.
            if (attr & ATTR_VOLUME_ID) != 0 {
                reset_lfn(
                    &mut lfn_parts,
                    &mut lfn_chksum,
                    &mut lfn_expected_ord,
                    &mut lfn_start_slot,
                );
                continue;
            }

            let mut sfn = [0u8; 11];
            sfn.copy_from_slice(&rec[0..11]);
            existing_sfns.insert(sfn);

            let chk = lfn_checksum(&sfn);
            let (name, start_slot) = if lfn_expected_ord == Some(0) && lfn_chksum == Some(chk) {
                let decoded = assemble_lfn(&mut lfn_parts);
                let start = lfn_start_slot.unwrap_or(slot);
                (decoded, start)
            } else {
                (decode_sfn(&sfn, rec[12]), slot)
            };

            reset_lfn(
                &mut lfn_parts,
                &mut lfn_chksum,
                &mut lfn_expected_ord,
                &mut lfn_start_slot,
            );

            if name == "." || name == ".." {
                continue;
            }

            let clus_hi = u32::from(u16::from_le_bytes([rec[20], rec[21]]));
            let clus_lo = u32::from(u16::from_le_bytes([rec[26], rec[27]]));
            let first_cluster = ((clus_hi << 16) | clus_lo) & FAT32_MASK;
            let file_size = u32::from_le_bytes([rec[28], rec[29], rec[30], rec[31]]);
            let is_dir = (attr & ATTR_DIRECTORY) != 0;

            entries.push(DirEntry {
                name,
                is_dir,
                first_cluster,
                file_size,
                start_slot,
                sfn_slot: slot,
            });
        }

        Ok((entries, existing_sfns))
    }

    fn find_entry_in_dir(&mut self, dir_cluster: u32, name: &str) -> Result<Option<DirEntry>> {
        let (entries, _) = self.parse_dir_entries(dir_cluster)?;
        let target_lower = name.to_lowercase();
        Ok(entries
            .into_iter()
            .find(|e| e.name.to_lowercase() == target_lower))
    }

    fn resolve_dir(&mut self, norm_path: &str) -> Result<u32> {
        if norm_path == "/" {
            return Ok(self.root_cluster);
        }
        let mut cur = self.root_cluster;
        for part in norm_path.trim_start_matches('/').split('/') {
            let entry = self
                .find_entry_in_dir(cur, part)?
                .ok_or_else(|| anyhow!("directory not found: {norm_path}"))?;
            if !entry.is_dir {
                bail!("path component '{part}' in '{norm_path}' is not a directory");
            }
            cur = if entry.first_cluster == 0 {
                self.root_cluster
            } else {
                entry.first_cluster
            };
        }
        Ok(cur)
    }

    fn ensure_dir(&mut self, norm_path: &str) -> Result<u32> {
        if norm_path == "/" {
            return Ok(self.root_cluster);
        }
        let mut cur = self.root_cluster;
        for part in norm_path.trim_start_matches('/').split('/') {
            validate_filename(part)?;
            if let Some(existing) = self.find_entry_in_dir(cur, part)? {
                if !existing.is_dir {
                    bail!("path component '{part}' in '{norm_path}' is an existing file");
                }
                cur = if existing.first_cluster == 0 {
                    self.root_cluster
                } else {
                    existing.first_cluster
                };
            } else {
                cur = self.create_subdir(cur, part)?;
            }
        }
        Ok(cur)
    }

    fn create_subdir(&mut self, parent_cluster: u32, name: &str) -> Result<u32> {
        let child_cluster = self.allocate_cluster(true)?;
        let (date, time, tenth) = current_fat_timestamp();

        let mut buf = vec![0u8; self.cluster_size()];
        let dot = build_sfn_entry(
            *b".          ",
            ATTR_DIRECTORY,
            child_cluster,
            0,
            date,
            time,
            tenth,
        );
        // Per FAT32 spec, `..` points to cluster 0 when the parent is the root directory.
        let parent_ref = if parent_cluster == self.root_cluster {
            0
        } else {
            parent_cluster
        };
        let dotdot = build_sfn_entry(
            *b"..         ",
            ATTR_DIRECTORY,
            parent_ref,
            0,
            date,
            time,
            tenth,
        );

        buf[0..32].copy_from_slice(&dot);
        buf[32..64].copy_from_slice(&dotdot);
        self.write_cluster(child_cluster, &buf)?;

        self.add_dir_entry(parent_cluster, name, ATTR_DIRECTORY, child_cluster, 0)?;
        Ok(child_cluster)
    }

    fn read_dir_sd_entries(&mut self, dir_cluster: u32, norm_dir: &str) -> Result<Vec<SdEntry>> {
        let (entries, _) = self.parse_dir_entries(dir_cluster)?;
        Ok(entries
            .into_iter()
            .map(|e| {
                let path = join_child_path(norm_dir, &e.name);
                SdEntry {
                    name: e.name,
                    path,
                    is_dir: e.is_dir,
                    size: if e.is_dir { 0 } else { u64::from(e.file_size) },
                }
            })
            .collect())
    }

    fn collect_recursive(
        &mut self,
        dir_cluster: u32,
        norm_dir: &str,
        visited: &mut HashSet<u32>,
        out: &mut Vec<SdEntry>,
    ) -> Result<()> {
        if !visited.insert(dir_cluster) {
            bail!("directory cycle detected at cluster {}", dir_cluster);
        }
        let (mut entries, _) = self.parse_dir_entries(dir_cluster)?;
        entries.sort_by(|a, b| {
            (!a.is_dir)
                .cmp(&(!b.is_dir))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });

        for e in entries {
            let path = join_child_path(norm_dir, &e.name);
            out.push(SdEntry {
                name: e.name,
                path: path.clone(),
                is_dir: e.is_dir,
                size: if e.is_dir { 0 } else { u64::from(e.file_size) },
            });
            if e.is_dir && e.first_cluster >= 2 {
                self.collect_recursive(e.first_cluster, &path, visited, out)?;
            }
        }
        Ok(())
    }

    fn delete_dir_contents(&mut self, dir_cluster: u32, visited: &mut HashSet<u32>) -> Result<()> {
        if dir_cluster < 2 || !visited.insert(dir_cluster) {
            return Ok(());
        }
        let (entries, _) = self.parse_dir_entries(dir_cluster)?;
        for e in entries {
            if e.is_dir {
                self.delete_dir_contents(e.first_cluster, visited)?;
                if e.first_cluster >= 2 {
                    self.free_chain(e.first_cluster)?;
                }
            } else if e.first_cluster >= 2 {
                self.free_chain(e.first_cluster)?;
            }
            self.mark_slots_deleted(dir_cluster, e.start_slot, e.sfn_slot)?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Directory mutation
    // -----------------------------------------------------------------------

    fn add_dir_entry(
        &mut self,
        dir_cluster: u32,
        name: &str,
        attr: u8,
        first_cluster: u32,
        file_size: u32,
    ) -> Result<()> {
        let (_, existing_sfns) = self.parse_dir_entries(dir_cluster)?;
        let (sfn, needs_lfn) = generate_sfn(name, &existing_sfns)?;
        let (date, time, tenth) = current_fat_timestamp();
        let sfn_entry = build_sfn_entry(sfn, attr, first_cluster, file_size, date, time, tenth);

        let mut records: Vec<[u8; 32]> = Vec::new();
        if needs_lfn {
            let chk = lfn_checksum(&sfn);
            records.extend(build_lfn_entries(name, chk)?);
        }
        records.push(sfn_entry);

        let needed_slots = records.len();
        let (mut chain, raw) = self.read_dir_raw(dir_cluster)?;
        let total_slots = raw.len() / 32;

        // Find `needed_slots` contiguous free slots without ever leaving a 0x00
        // end-of-directory sentinel before live entries.
        let start_slot = find_or_plan_dir_slots(&raw, total_slots, needed_slots);

        let slots_per_cluster = self.cluster_size() / 32;
        while chain.len() * slots_per_cluster < start_slot + needed_slots {
            let new_cluster = self.allocate_cluster(true)?;
            let last_cluster = *chain
                .last()
                .ok_or_else(|| anyhow!("directory has empty cluster chain"))?;
            self.set_fat_entry(last_cluster, new_cluster)?;
            chain.push(new_cluster);
        }

        for (i, rec) in records.iter().enumerate() {
            self.write_dir_slot(&chain, start_slot + i, rec)?;
        }
        Ok(())
    }

    fn update_file_sfn_in_place(
        &mut self,
        dir_cluster: u32,
        sfn_slot: usize,
        first_cluster: u32,
        file_size: u32,
    ) -> Result<()> {
        let chain = self.cluster_chain(dir_cluster)?;
        let mut rec = self.read_dir_slot(&chain, sfn_slot)?;
        let (date, time, _) = current_fat_timestamp();
        rec[18..20].copy_from_slice(&date.to_le_bytes());
        rec[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        rec[22..24].copy_from_slice(&time.to_le_bytes());
        rec[24..26].copy_from_slice(&date.to_le_bytes());
        rec[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
        rec[28..32].copy_from_slice(&file_size.to_le_bytes());
        self.write_dir_slot(&chain, sfn_slot, &rec)
    }

    fn mark_slots_deleted(
        &mut self,
        dir_cluster: u32,
        start_slot: usize,
        end_slot: usize,
    ) -> Result<()> {
        let chain = self.cluster_chain(dir_cluster)?;
        for slot in start_slot..=end_slot {
            let mut rec = self.read_dir_slot(&chain, slot)?;
            rec[0] = 0xE5;
            self.write_dir_slot(&chain, slot, &rec)?;
        }
        Ok(())
    }

    fn read_dir_slot(&mut self, chain: &[u32], slot: usize) -> Result<[u8; 32]> {
        let slots_per_cluster = self.cluster_size() / 32;
        let clus_idx = slot / slots_per_cluster;
        let in_clus_off = (slot % slots_per_cluster) * 32;
        let cluster = *chain
            .get(clus_idx)
            .ok_or_else(|| anyhow!("directory slot {} out of bounds", slot))?;
        let off = self.cluster_offset(cluster)? + in_clus_off as u64;
        let mut rec = [0u8; 32];
        self.file.seek(SeekFrom::Start(off))?;
        self.file.read_exact(&mut rec)?;
        Ok(rec)
    }

    fn write_dir_slot(&mut self, chain: &[u32], slot: usize, rec: &[u8; 32]) -> Result<()> {
        let slots_per_cluster = self.cluster_size() / 32;
        let clus_idx = slot / slots_per_cluster;
        let in_clus_off = (slot % slots_per_cluster) * 32;
        let cluster = *chain
            .get(clus_idx)
            .ok_or_else(|| anyhow!("directory slot {} out of bounds", slot))?;
        let off = self.cluster_offset(cluster)? + in_clus_off as u64;
        self.file.seek(SeekFrom::Start(off))?;
        self.file.write_all(rec)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Formatting & structure builders
// ---------------------------------------------------------------------------

fn write_sector(file: &mut File, lba: u64, sector: &[u8; SECTOR_SIZE as usize]) -> Result<()> {
    file.seek(SeekFrom::Start(lba * u64::from(SECTOR_SIZE)))?;
    file.write_all(sector)?;
    Ok(())
}

fn encode_chs(lba: u32) -> [u8; 3] {
    const HEADS: u32 = 255;
    const SPT: u32 = 63;
    let cyl = lba / (HEADS * SPT);
    if cyl > 1023 {
        return [0xFE, 0xFF, 0xFF];
    }
    let rem = lba % (HEADS * SPT);
    let head = rem / SPT;
    let sec = (rem % SPT) + 1;
    [
        head as u8,
        ((sec & 0x3F) | (((cyl >> 8) & 0x03) << 6)) as u8,
        (cyl & 0xFF) as u8,
    ]
}

fn build_mbr(part_lba: u32, part_sectors: u32) -> [u8; SECTOR_SIZE as usize] {
    let mut mbr = [0u8; SECTOR_SIZE as usize];
    // Optional non-zero disk signature at offset 440..444.
    mbr[440..444].copy_from_slice(&0x4D45_4D55u32.to_le_bytes());

    // Partition 1 entry at offset 446..462.
    let p = &mut mbr[446..462];
    p[0] = 0x00; // not active/bootable
    p[1..4].copy_from_slice(&encode_chs(part_lba));
    p[4] = 0x0C; // FAT32 LBA
    p[5..8].copy_from_slice(&encode_chs(part_lba + part_sectors - 1));
    p[8..12].copy_from_slice(&part_lba.to_le_bytes());
    p[12..16].copy_from_slice(&part_sectors.to_le_bytes());

    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr
}

fn build_fat32_bpb(
    part_lba: u32,
    part_sectors: u32,
    sectors_per_cluster: u8,
    fat_sectors: u32,
    vol_id: u32,
) -> [u8; SECTOR_SIZE as usize] {
    let mut bpb = [0u8; SECTOR_SIZE as usize];
    bpb[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    bpb[3..11].copy_from_slice(b"MICROEMU");
    bpb[11..13].copy_from_slice(&(SECTOR_SIZE as u16).to_le_bytes());
    bpb[13] = sectors_per_cluster;
    bpb[14..16].copy_from_slice(&FAT32_RESERVED_SECTORS.to_le_bytes());
    bpb[16] = FAT32_NUM_FATS;
    bpb[17..19].copy_from_slice(&0u16.to_le_bytes()); // BPB_RootEntCnt
    bpb[19..21].copy_from_slice(&0u16.to_le_bytes()); // BPB_TotSec16
    bpb[21] = 0xF8; // BPB_Media (fixed disk)
    bpb[22..24].copy_from_slice(&0u16.to_le_bytes()); // BPB_FATSz16
    bpb[24..26].copy_from_slice(&63u16.to_le_bytes()); // BPB_SecPerTrk
    bpb[26..28].copy_from_slice(&255u16.to_le_bytes()); // BPB_NumHeads
    bpb[28..32].copy_from_slice(&part_lba.to_le_bytes()); // BPB_HiddSec
    bpb[32..36].copy_from_slice(&part_sectors.to_le_bytes()); // BPB_TotSec32
    bpb[36..40].copy_from_slice(&fat_sectors.to_le_bytes()); // BPB_FATSz32
    bpb[40..42].copy_from_slice(&0u16.to_le_bytes()); // BPB_ExtFlags
    bpb[42..44].copy_from_slice(&0u16.to_le_bytes()); // BPB_FSVer
    bpb[44..48].copy_from_slice(&FAT32_ROOT_CLUSTER.to_le_bytes()); // BPB_RootClus
    bpb[48..50].copy_from_slice(&FAT32_FSINFO_SECTOR.to_le_bytes()); // BPB_FSInfo
    bpb[50..52].copy_from_slice(&FAT32_BACKUP_BOOT_SECTOR.to_le_bytes()); // BPB_BkBootSec
    bpb[64] = 0x80; // BS_DrvNum
    bpb[65] = 0x00; // BS_Reserved1
    bpb[66] = 0x29; // BS_BootSig
    bpb[67..71].copy_from_slice(&vol_id.to_le_bytes());
    bpb[71..82].copy_from_slice(b"MICROEMU   ");
    bpb[82..90].copy_from_slice(b"FAT32   ");
    bpb[510] = 0x55;
    bpb[511] = 0xAA;
    bpb
}

fn build_fsinfo(free_count: u32, next_free: u32) -> [u8; SECTOR_SIZE as usize] {
    let mut fsi = [0u8; SECTOR_SIZE as usize];
    fsi[0..4].copy_from_slice(&FSINFO_LEAD_SIG.to_le_bytes());
    fsi[484..488].copy_from_slice(&FSINFO_STRUC_SIG.to_le_bytes());
    fsi[488..492].copy_from_slice(&free_count.to_le_bytes());
    fsi[492..496].copy_from_slice(&next_free.to_le_bytes());
    fsi[508..512].copy_from_slice(&FSINFO_TRAIL_SIG.to_le_bytes());
    fsi
}

fn detect_fat32_bpb(file: &mut File, file_len: u64) -> Result<(u64, [u8; SECTOR_SIZE as usize])> {
    let mut sec0 = [0u8; SECTOR_SIZE as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut sec0)?;

    if sec0[510] != 0x55 || sec0[511] != 0xAA {
        bail!("missing 0x55AA boot signature at LBA 0");
    }

    // First inspect MBR partition entries, prioritizing explicit FAT32 types 0x0B / 0x0C.
    let mut fat32_candidates = Vec::new();
    let mut other_candidates = Vec::new();
    for i in 0..4 {
        let base = 446 + i * 16;
        let part_type = sec0[base + 4];
        let lba_start = u32::from_le_bytes([
            sec0[base + 8],
            sec0[base + 9],
            sec0[base + 10],
            sec0[base + 11],
        ]);
        let num_sectors = u32::from_le_bytes([
            sec0[base + 12],
            sec0[base + 13],
            sec0[base + 14],
            sec0[base + 15],
        ]);
        if part_type == 0 || lba_start == 0 || num_sectors == 0 {
            continue;
        }
        let byte_off = u64::from(lba_start) * u64::from(SECTOR_SIZE);
        if byte_off + u64::from(SECTOR_SIZE) > file_len {
            continue;
        }
        if part_type == 0x0B || part_type == 0x0C {
            fat32_candidates.push(u64::from(lba_start));
        } else {
            other_candidates.push(u64::from(lba_start));
        }
    }

    for lba in fat32_candidates.into_iter().chain(other_candidates) {
        let mut bpb = [0u8; SECTOR_SIZE as usize];
        file.seek(SeekFrom::Start(lba * u64::from(SECTOR_SIZE)))?;
        if file.read_exact(&mut bpb).is_ok() && is_valid_fat32_bpb(&bpb) {
            return Ok((lba, bpb));
        }
    }

    // Fallback: superfloppy FAT32 directly at LBA 0.
    if is_valid_fat32_bpb(&sec0) {
        return Ok((0, sec0));
    }

    bail!("image does not contain a valid FAT32 filesystem (checked MBR partitions and LBA 0)")
}

fn is_valid_fat32_bpb(bpb: &[u8; SECTOR_SIZE as usize]) -> bool {
    if bpb[510] != 0x55 || bpb[511] != 0xAA {
        return false;
    }
    let valid_jmp = (bpb[0] == 0xEB && bpb[2] == 0x90) || bpb[0] == 0xE9;
    if !valid_jmp {
        return false;
    }
    let bps = u16::from_le_bytes([bpb[11], bpb[12]]);
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return false;
    }
    let spc = bpb[13];
    if spc == 0 || !spc.is_power_of_two() {
        return false;
    }
    let rsvd = u16::from_le_bytes([bpb[14], bpb[15]]);
    let num_fats = bpb[16];
    let root_ent_cnt = u16::from_le_bytes([bpb[17], bpb[18]]);
    let fat_sz_16 = u16::from_le_bytes([bpb[22], bpb[23]]);
    let tot_sec_32 = u32::from_le_bytes([bpb[32], bpb[33], bpb[34], bpb[35]]);
    let fat_sz_32 = u32::from_le_bytes([bpb[36], bpb[37], bpb[38], bpb[39]]);
    let root_clus = u32::from_le_bytes([bpb[44], bpb[45], bpb[46], bpb[47]]) & FAT32_MASK;

    rsvd > 0
        && (1..=2).contains(&num_fats)
        && root_ent_cnt == 0
        && fat_sz_16 == 0
        && fat_sz_32 > 0
        && tot_sec_32 > 0
        && root_clus >= 2
}

// ---------------------------------------------------------------------------
// SFN & VFAT LFN helpers
// ---------------------------------------------------------------------------

fn lfn_checksum(sfn: &[u8; 11]) -> u8 {
    let mut sum: u8 = 0;
    for &b in sfn {
        sum = sum.rotate_right(1).wrapping_add(b);
    }
    sum
}

fn decode_lfn_entry_chars(rec: &[u8]) -> [u16; 13] {
    let mut out = [0u16; 13];
    for (i, slot) in out[0..5].iter_mut().enumerate() {
        let off = 1 + i * 2;
        *slot = u16::from_le_bytes([rec[off], rec[off + 1]]);
    }
    for (i, slot) in out[5..11].iter_mut().enumerate() {
        let off = 14 + i * 2;
        *slot = u16::from_le_bytes([rec[off], rec[off + 1]]);
    }
    for (i, slot) in out[11..13].iter_mut().enumerate() {
        let off = 28 + i * 2;
        *slot = u16::from_le_bytes([rec[off], rec[off + 1]]);
    }
    out
}

fn assemble_lfn(parts: &mut [(u8, [u16; 13])]) -> String {
    parts.sort_by_key(|(ord, _)| *ord);
    let mut utf16 = Vec::with_capacity(parts.len() * 13);
    'outer: for (_, chars) in parts.iter() {
        for &cu in chars {
            if cu == 0x0000 {
                break 'outer;
            }
            if cu == 0xFFFF {
                continue;
            }
            utf16.push(cu);
        }
    }
    String::from_utf16_lossy(&utf16)
}

fn decode_sfn(sfn: &[u8; 11], nt_res: u8) -> String {
    let mut base_bytes = sfn[0..8].to_vec();
    if base_bytes[0] == 0x05 {
        base_bytes[0] = 0xE5;
    }
    while base_bytes.last() == Some(&b' ') {
        base_bytes.pop();
    }
    let mut ext_bytes = sfn[8..11].to_vec();
    while ext_bytes.last() == Some(&b' ') {
        ext_bytes.pop();
    }

    let mut base = String::from_utf8_lossy(&base_bytes).into_owned();
    let mut ext = String::from_utf8_lossy(&ext_bytes).into_owned();
    if (nt_res & 0x08) != 0 {
        base = base.to_ascii_lowercase();
    }
    if (nt_res & 0x10) != 0 {
        ext = ext.to_ascii_lowercase();
    }

    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

fn is_valid_sfn_char(b: u8) -> bool {
    matches!(
        b,
        b'A'..=b'Z'
            | b'0'..=b'9'
            | b'$'
            | b'%'
            | b'\''
            | b'-'
            | b'_'
            | b'@'
            | b'~'
            | b'`'
            | b'!'
            | b'('
            | b')'
            | b'{'
            | b'}'
            | b'^'
            | b'#'
            | b'&'
    )
}

fn try_exact_sfn(name: &str) -> Option<[u8; 11]> {
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') || name.contains(' ') {
        return None;
    }
    let mut parts = name.split('.');
    let base = parts.next()?;
    let ext = parts.next().unwrap_or("");
    if parts.next().is_some() {
        return None;
    }
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return None;
    }
    if !base.bytes().all(is_valid_sfn_char) || !ext.bytes().all(is_valid_sfn_char) {
        return None;
    }
    let mut sfn = [b' '; 11];
    sfn[..base.len()].copy_from_slice(base.as_bytes());
    sfn[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    Some(sfn)
}

fn generate_sfn(name: &str, existing: &HashSet<[u8; 11]>) -> Result<([u8; 11], bool)> {
    // If the filename is already a strict uppercase 8.3 SFN and unused, emit SFN only.
    if let Some(exact) = try_exact_sfn(name)
        && !existing.contains(&exact)
    {
        return Ok((exact, false));
    }

    // Build lossy-checked 8.3 basis for VFAT LFN + SFN.
    let trimmed = name.trim_matches(|c| c == ' ' || c == '.');
    let mut lossy = trimmed.len() != name.len();

    let (raw_base_str, raw_ext_str) = match trimmed.rfind('.') {
        Some(dot) => (&trimmed[..dot], &trimmed[dot + 1..]),
        None => (trimmed, ""),
    };
    if raw_base_str.contains('.') {
        lossy = true;
    }

    let mut clean_base = Vec::new();
    for ch in raw_base_str.chars() {
        if ch == ' ' || ch == '.' {
            lossy = true;
            continue;
        }
        let up = ch.to_ascii_uppercase();
        if up.is_ascii() && is_valid_sfn_char(up as u8) {
            clean_base.push(up as u8);
        } else {
            clean_base.push(b'_');
            lossy = true;
        }
    }

    let mut clean_ext = Vec::new();
    for ch in raw_ext_str.chars() {
        if ch == ' ' || ch == '.' {
            lossy = true;
            continue;
        }
        let up = ch.to_ascii_uppercase();
        if up.is_ascii() && is_valid_sfn_char(up as u8) {
            clean_ext.push(up as u8);
        } else {
            clean_ext.push(b'_');
            lossy = true;
        }
    }

    if clean_base.is_empty() {
        clean_base.push(b'_');
        lossy = true;
    }
    if clean_base.len() > 8 || clean_ext.len() > 3 {
        lossy = true;
    }

    let mut ext_arr = [b' '; 3];
    let ext_len = clean_ext.len().min(3);
    ext_arr[..ext_len].copy_from_slice(&clean_ext[..ext_len]);

    if !lossy {
        let mut cand = [b' '; 11];
        cand[..clean_base.len()].copy_from_slice(&clean_base);
        cand[8..11].copy_from_slice(&ext_arr);
        if !existing.contains(&cand) {
            return Ok((cand, true));
        }
    }

    for n in 1u32..=999_999 {
        let suffix = format!("~{n}");
        let suffix_bytes = suffix.as_bytes();
        let max_prefix = 8usize.saturating_sub(suffix_bytes.len());
        let prefix_len = clean_base.len().min(max_prefix);

        let mut cand = [b' '; 11];
        cand[..prefix_len].copy_from_slice(&clean_base[..prefix_len]);
        cand[prefix_len..prefix_len + suffix_bytes.len()].copy_from_slice(suffix_bytes);
        cand[8..11].copy_from_slice(&ext_arr);
        if !existing.contains(&cand) {
            return Ok((cand, true));
        }
    }

    bail!("unable to generate unique 8.3 short filename for '{name}'")
}

fn build_lfn_entries(name: &str, chksum: u8) -> Result<Vec<[u8; 32]>> {
    let utf16: Vec<u16> = name.encode_utf16().collect();
    if utf16.is_empty() || utf16.len() > MAX_LFN_UTF16_LEN {
        bail!(
            "filename '{}' UTF-16 length {} out of range 1..={}",
            name,
            utf16.len(),
            MAX_LFN_UTF16_LEN
        );
    }

    let num_entries = utf16.len().div_ceil(13);
    let mut entries = Vec::with_capacity(num_entries);

    // Emit in reverse order: highest sequence number (with 0x40 flag) first.
    for seq in (1..=num_entries).rev() {
        let mut rec = [0u8; 32];
        let ord = (seq as u8) | if seq == num_entries { 0x40 } else { 0x00 };
        rec[0] = ord;
        rec[11] = ATTR_LFN;
        rec[12] = 0x00;
        rec[13] = chksum;
        rec[26] = 0x00;
        rec[27] = 0x00;

        let base_idx = (seq - 1) * 13;
        let mut chunk = [0xFFFFu16; 13];
        for (i, slot) in chunk.iter_mut().enumerate() {
            let idx = base_idx + i;
            if idx < utf16.len() {
                *slot = utf16[idx];
            } else if idx == utf16.len() {
                *slot = 0x0000;
            }
        }

        for (i, &cu) in chunk[0..5].iter().enumerate() {
            let off = 1 + i * 2;
            rec[off..off + 2].copy_from_slice(&cu.to_le_bytes());
        }
        for (i, &cu) in chunk[5..11].iter().enumerate() {
            let off = 14 + i * 2;
            rec[off..off + 2].copy_from_slice(&cu.to_le_bytes());
        }
        for (i, &cu) in chunk[11..13].iter().enumerate() {
            let off = 28 + i * 2;
            rec[off..off + 2].copy_from_slice(&cu.to_le_bytes());
        }

        entries.push(rec);
    }

    Ok(entries)
}

fn build_sfn_entry(
    sfn: [u8; 11],
    attr: u8,
    first_cluster: u32,
    file_size: u32,
    date: u16,
    time: u16,
    tenth: u8,
) -> [u8; 32] {
    let mut rec = [0u8; 32];
    rec[0..11].copy_from_slice(&sfn);
    rec[11] = attr;
    rec[12] = 0x00; // DIR_NTRes
    rec[13] = tenth;
    rec[14..16].copy_from_slice(&time.to_le_bytes());
    rec[16..18].copy_from_slice(&date.to_le_bytes());
    rec[18..20].copy_from_slice(&date.to_le_bytes());
    rec[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
    rec[22..24].copy_from_slice(&time.to_le_bytes());
    rec[24..26].copy_from_slice(&date.to_le_bytes());
    rec[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
    rec[28..32].copy_from_slice(&file_size.to_le_bytes());
    rec
}

fn find_or_plan_dir_slots(raw: &[u8], total_slots: usize, needed: usize) -> usize {
    let mut run_start = 0usize;
    let mut run_len = 0usize;

    for slot in 0..total_slots {
        let first = raw[slot * 32];
        if first == 0x00 {
            // Everything from this end-of-directory sentinel onward is free;
            // reuse any immediately preceding deleted slots too.
            return if run_len > 0 { run_start } else { slot };
        }
        if first == 0xE5 {
            if run_len == 0 {
                run_start = slot;
            }
            run_len += 1;
            if run_len >= needed {
                return run_start;
            }
        } else {
            run_len = 0;
        }
    }

    if run_len > 0 { run_start } else { total_slots }
}

// ---------------------------------------------------------------------------
// Path normalization, validation, sorting & timestamps
// ---------------------------------------------------------------------------

fn normalize_path(path: &str) -> Result<String> {
    if path.contains('\\') {
        bail!("invalid path '{}': backslashes are not allowed", path);
    }
    let mut components = Vec::new();
    for raw in path.split('/') {
        if raw.is_empty() {
            continue;
        }
        if raw == ".." || raw == "." {
            bail!(
                "invalid path '{}': relative traversal component '{}' is not allowed",
                path,
                raw
            );
        }
        components.push(raw);
    }
    if components.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", components.join("/")))
    }
}

fn split_parent_and_name(norm_path: &str) -> Result<(String, String)> {
    if norm_path == "/" {
        bail!("root directory '/' is not valid for this operation");
    }
    let trimmed = norm_path.trim_start_matches('/');
    match trimmed.rsplit_once('/') {
        Some((parent, name)) => Ok((format!("/{parent}"), name.to_string())),
        None => Ok(("/".to_string(), trimmed.to_string())),
    }
}

fn join_child_path(norm_dir: &str, child_name: &str) -> String {
    if norm_dir == "/" {
        format!("/{child_name}")
    } else {
        format!("{norm_dir}/{child_name}")
    }
}

fn validate_filename(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        bail!("invalid FAT32 filename: '{name}'");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        bail!("FAT32 filename cannot end with a space or dot: '{name}'");
    }
    for ch in name.chars() {
        if (ch as u32) < 0x20 || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            bail!("invalid character '{}' in FAT32 filename '{}'", ch, name);
        }
    }
    let utf16_len = name.encode_utf16().count();
    if utf16_len > MAX_LFN_UTF16_LEN {
        bail!(
            "FAT32 filename '{}' exceeds maximum length ({} > {} UTF-16 code units)",
            name,
            utf16_len,
            MAX_LFN_UTF16_LEN
        );
    }
    Ok(())
}

fn sort_entries(entries: &mut [SdEntry]) {
    entries.sort_by(|a, b| {
        (!a.is_dir)
            .cmp(&(!b.is_dir))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn current_volume_id() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678);
    let id = ((nanos >> 32) ^ nanos) as u32;
    if id == 0 { 0x4D45_0001 } else { id }
}

fn current_fat_timestamp() -> (u16, u16, u8) {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();

    let days = (secs / 86_400) as i64;
    let sod = (secs % 86_400) as u32;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    let (year, month, day) = civil_from_days(days);
    let clamped_year = year.clamp(1980, 2107) as u16;
    let fat_date = ((clamped_year - 1980) << 9) | ((month as u16) << 5) | (day as u16);
    let fat_time = ((hour as u16) << 11) | ((minute as u16) << 5) | ((second / 2) as u16);
    let fat_tenth = ((second % 2) * 100 + millis / 10) as u8;
    (fat_date, fat_time, fat_tenth)
}

/// Howard Hinnant's civil-from-days algorithm (UTC Gregorian calendar).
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
