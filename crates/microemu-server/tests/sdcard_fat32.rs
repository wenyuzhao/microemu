use microemu_server::sdcard::{
    self, DEFAULT_SIZE_MB, MIN_SIZE_MB, SdEntry, create_formatted_fat32, delete, list_dir,
    list_recursive, mkdir, read_file, write_file,
};
use microemu_server::uploads::{ArtifactKind, ArtifactStore, sanitize_filename};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("microemu-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn find_fsck_vfat() -> Option<PathBuf> {
    for candidate in [
        "/usr/sbin/fsck.vfat",
        "/sbin/fsck.vfat",
        "/usr/bin/fsck.vfat",
    ] {
        let p = Path::new(candidate);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(output) = Command::new("which").arg("fsck.vfat").output()
        && output.status.success()
    {
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(PathBuf::from(s));
        }
    }
    None
}

/// Extracts partition 1 from an MBR disk image into `out_path` and returns
/// `(part_lba, part_sectors)`.
fn extract_mbr_partition_1(img_path: &Path, out_path: &Path) -> (u32, u32) {
    let mut f = File::open(img_path).expect("open disk image");
    let mut mbr = [0u8; 512];
    f.read_exact(&mut mbr).expect("read MBR");
    assert_eq!(&mbr[510..512], &[0x55, 0xAA], "MBR boot signature");
    assert_eq!(
        mbr[446 + 4],
        0x0C,
        "Partition 1 type should be 0x0C FAT32 LBA"
    );

    let part_lba = u32::from_le_bytes(mbr[446 + 8..446 + 12].try_into().unwrap());
    let part_sectors = u32::from_le_bytes(mbr[446 + 12..446 + 16].try_into().unwrap());
    assert!(part_lba > 0);
    assert!(part_sectors >= 65_525);

    f.seek(SeekFrom::Start(u64::from(part_lba) * 512))
        .expect("seek partition");
    let mut out = File::create(out_path).expect("create partition slice");
    let mut remaining = u64::from(part_sectors) * 512;
    let mut buf = vec![0u8; 256 * 1024];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        f.read_exact(&mut buf[..to_read])
            .expect("read partition data");
        out.write_all(&buf[..to_read])
            .expect("write partition slice");
        remaining -= to_read as u64;
    }
    out.flush().expect("flush partition slice");
    (part_lba, part_sectors)
}

fn assert_fsck_vfat_clean(img_path: &Path, work_dir: &Path, label: &str) {
    let part_path = work_dir.join(format!("{label}-part1.fat32"));
    extract_mbr_partition_1(img_path, &part_path);

    if let Some(fsck) = find_fsck_vfat() {
        let output = Command::new(&fsck)
            .args(["-n", "-S", "-U"])
            .arg(&part_path)
            .output()
            .expect("run fsck.vfat");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "fsck.vfat -n failed on {label} (exit {:?}):\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}",
            output.status.code()
        );
    }
    let _ = fs::remove_file(&part_path);
}

#[test]
fn fat32_34mb_and_64mb_full_lifecycle_and_fsck() {
    let tmp = TempDir::new("fat32-lifecycle");

    for size_mb in [34u32, 64u32] {
        let img = tmp.path().join(format!("sd-{size_mb}mb.img"));
        let created_bytes = create_formatted_fat32(&img, size_mb).expect("create fat32 image");
        assert_eq!(created_bytes, u64::from(size_mb) * 1024 * 1024);
        assert_eq!(fs::metadata(&img).unwrap().len(), created_bytes);

        // Fresh image should be empty and fsck-clean.
        assert!(list_dir(&img, "/").unwrap().is_empty());
        assert_fsck_vfat_clean(&img, tmp.path(), &format!("fresh-{size_mb}mb"));

        // Nested mkdir -p and idempotent re-run.
        mkdir(&img, "/books/sci-fi/2026").expect("nested mkdir");
        mkdir(&img, "/books/sci-fi/2026").expect("idempotent mkdir");

        // Long mixed-case filename with spaces and punctuation.
        let long_path = "/books/sci-fi/2026/My Long Filename With Spaces (v2).txt";
        let long_payload = b"Hello from MicroEmu FAT32 VFAT LFN!\nLine 2.";
        write_file(&img, long_path, long_payload).expect("write long filename");
        assert_eq!(read_file(&img, long_path).unwrap(), long_payload);

        // Unicode UTF-16LE LFN filenames (Chinese + accented Latin).
        let zh_path = "/books/sci-fi/2026/中文-test.md";
        let zh_payload = "你好，FAT32 长文件名支持！".as_bytes();
        write_file(&img, zh_path, zh_payload).expect("write unicode LFN");
        assert_eq!(read_file(&img, zh_path).unwrap(), zh_payload);

        let accent_path = "/books/café-résumé.txt";
        write_file(&img, accent_path, b"accented").expect("write accented LFN");
        assert_eq!(read_file(&img, accent_path).unwrap(), b"accented");

        // Exact 13-char and 26-char LFN boundary tests (no NUL padding needed).
        write_file(&img, "/1234567890123", b"len13").expect("write 13-char LFN");
        write_file(&img, "/12345678901234567890123456", b"len26").expect("write 26-char LFN");
        assert_eq!(read_file(&img, "/1234567890123").unwrap(), b"len13");
        assert_eq!(
            read_file(&img, "/12345678901234567890123456").unwrap(),
            b"len26"
        );

        // Very long LFN (>200 chars -> 17 LFN entries + 1 SFN = 18 slots > 16 slots per 512B cluster).
        let very_long_name = format!("{}.txt", "A".repeat(205));
        let very_long_path = format!("/books/{very_long_name}");
        write_file(&img, &very_long_path, b"cross-cluster-lfn").expect("write 209-char LFN");
        assert_eq!(
            read_file(&img, &very_long_path).unwrap(),
            b"cross-cluster-lfn"
        );

        // Classic 8.3 uppercase SFN file.
        write_file(&img, "/README.TXT", b"SHORT83").expect("write 8.3 SFN");
        assert_eq!(read_file(&img, "/README.TXT").unwrap(), b"SHORT83");
        // Case-insensitive lookup.
        assert_eq!(read_file(&img, "/readme.txt").unwrap(), b"SHORT83");

        // 0-byte file.
        write_file(&img, "/books/empty.dat", &[]).expect("write 0-byte file");
        assert!(read_file(&img, "/books/empty.dat").unwrap().is_empty());

        // Large multi-cluster file (~155 KiB spanning >300 clusters on 512B clusters).
        let big_len: usize = 155 * 1024 + 317;
        let big_data: Vec<u8> = (0..big_len)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xFF) as u8)
            .collect();
        write_file(&img, "/books/sci-fi/large_payload.bin", &big_data).expect("write big file");
        assert_eq!(
            read_file(&img, "/books/sci-fi/large_payload.bin").unwrap(),
            big_data
        );

        // Overwrite existing file: larger -> smaller -> larger -> 0 bytes -> non-empty.
        let smaller = b"shrunk content";
        write_file(&img, "/books/sci-fi/large_payload.bin", smaller).expect("overwrite smaller");
        assert_eq!(
            read_file(&img, "/books/sci-fi/large_payload.bin").unwrap(),
            smaller
        );

        let bigger_again: Vec<u8> = (0..180 * 1024 + 19).map(|i| (i % 251) as u8).collect();
        write_file(&img, "/books/sci-fi/large_payload.bin", &bigger_again)
            .expect("overwrite larger");
        assert_eq!(
            read_file(&img, "/books/sci-fi/large_payload.bin").unwrap(),
            bigger_again
        );

        write_file(&img, "/books/sci-fi/large_payload.bin", &[]).expect("overwrite zero");
        assert!(
            read_file(&img, "/books/sci-fi/large_payload.bin")
                .unwrap()
                .is_empty()
        );

        write_file(&img, "/books/sci-fi/large_payload.bin", b"restored")
            .expect("overwrite after zero");
        assert_eq!(
            read_file(&img, "/books/sci-fi/large_payload.bin").unwrap(),
            b"restored"
        );

        // Create >30 files in a single directory (forces multi-cluster directory chain
        // growth AND SFN ~1..~36 collision handling).
        for idx in 1..=36 {
            let p = format!("/many/Shared Prefix Long Document #{idx:02}.txt");
            let content = format!("document payload number {idx}");
            write_file(&img, &p, content.as_bytes()).expect("write in /many");
        }
        let many_entries = list_dir(&img, "/many").expect("list /many");
        assert_eq!(many_entries.len(), 36);
        for idx in 1..=36 {
            let p = format!("/many/Shared Prefix Long Document #{idx:02}.txt");
            let expected = format!("document payload number {idx}");
            assert_eq!(read_file(&img, &p).unwrap(), expected.as_bytes());
        }

        // Verify sorting (dirs first, then case-insensitive name).
        let root_entries = list_dir(&img, "/").expect("list root");
        assert!(root_entries[0].is_dir);
        assert!(root_entries[1].is_dir);
        assert_eq!(root_entries[0].name, "books");
        assert_eq!(root_entries[1].name, "many");
        assert!(!root_entries[2].is_dir);

        // Verify recursive listing.
        let rec_books = list_recursive(&img, "/books").expect("recursive list /books");
        let rec_paths: Vec<&str> = rec_books.iter().map(|e| e.path.as_str()).collect();
        assert!(rec_paths.contains(&"/books/sci-fi"));
        assert!(rec_paths.contains(&"/books/sci-fi/2026"));
        assert!(rec_paths.contains(&long_path));
        assert!(rec_paths.contains(&zh_path));
        assert!(rec_paths.contains(&"/books/empty.dat"));
        assert!(rec_paths.contains(&very_long_path.as_str()));

        // Check fsck.vfat BEFORE delete (all files, LFNs, multi-cluster dirs intact).
        assert_fsck_vfat_clean(&img, tmp.path(), &format!("populated-{size_mb}mb"));

        // Recursive delete of non-empty directory `/books`.
        delete(&img, "/books").expect("recursive delete /books");
        let root_after = list_dir(&img, "/").expect("list root after delete");
        assert!(root_after.iter().all(|e| e.name != "books"));
        assert!(list_dir(&img, "/books").is_err());

        // Delete a few entries in /many and add new entries to exercise deleted-slot reuse.
        delete(&img, "/many/Shared Prefix Long Document #05.txt").expect("delete #05");
        delete(&img, "/many/Shared Prefix Long Document #06.txt").expect("delete #06");
        write_file(&img, "/many/Reused Slot File.txt", b"reused!").expect("write reused slot");
        assert_eq!(
            read_file(&img, "/many/Reused Slot File.txt").unwrap(),
            b"reused!"
        );
        assert_eq!(list_dir(&img, "/many").unwrap().len(), 35);

        // Check fsck.vfat AFTER deletes & slot reuse (verifies zero lost clusters & exact FSInfo).
        assert_fsck_vfat_clean(&img, tmp.path(), &format!("after-delete-{size_mb}mb"));
    }
}

#[test]
fn fat32_superfloppy_and_size_clamping_and_path_traversal() {
    let tmp = TempDir::new("fat32-edge");

    // 33 MiB minimum & 0 -> default 64 MiB.
    let img_min = tmp.path().join("min.img");
    let bytes_min = create_formatted_fat32(&img_min, 10).expect("clamp small size to 33 MiB");
    assert_eq!(bytes_min, u64::from(MIN_SIZE_MB) * 1024 * 1024);
    write_file(&img_min, "/hello.txt", b"min-fat32").expect("write on 33 MiB image");
    assert_eq!(read_file(&img_min, "/hello.txt").unwrap(), b"min-fat32");
    assert_fsck_vfat_clean(&img_min, tmp.path(), "min-33mb");

    let img_def = tmp.path().join("default.img");
    let bytes_def = create_formatted_fat32(&img_def, 0).expect("default 64 MiB");
    assert_eq!(bytes_def, u64::from(DEFAULT_SIZE_MB) * 1024 * 1024);

    // Extract partition 1 to form a superfloppy FAT32 image (BPB at LBA 0) and test read/write.
    let superfloppy = tmp.path().join("superfloppy.fat32");
    extract_mbr_partition_1(&img_min, &superfloppy);
    assert_eq!(read_file(&superfloppy, "/hello.txt").unwrap(), b"min-fat32");
    write_file(&superfloppy, "/sub/From Superfloppy.txt", b"works!").expect("write superfloppy");
    assert_eq!(
        read_file(&superfloppy, "/sub/From Superfloppy.txt").unwrap(),
        b"works!"
    );
    let root = list_dir(&superfloppy, "").expect("empty path treated as root");
    assert_eq!(
        root,
        vec![
            SdEntry {
                name: "sub".to_string(),
                path: "/sub".to_string(),
                is_dir: true,
                size: 0,
            },
            SdEntry {
                name: "hello.txt".to_string(),
                path: "/hello.txt".to_string(),
                is_dir: false,
                size: 9,
            },
        ]
    );

    if let Some(fsck) = find_fsck_vfat() {
        let output = Command::new(fsck)
            .args(["-n", "-S", "-U"])
            .arg(&superfloppy)
            .output()
            .expect("fsck superfloppy");
        assert!(
            output.status.success(),
            "fsck.vfat failed on superfloppy: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    // Path traversal & invalid path rejections.
    assert!(read_file(&img_min, "/../etc/passwd").is_err());
    assert!(write_file(&img_min, "/books/../../escape.txt", b"nope").is_err());
    assert!(mkdir(&img_min, "/a/../b").is_err());
    assert!(delete(&img_min, "/").is_err());
    assert!(delete(&img_min, "").is_err());
    assert!(write_file(&img_min, "/", b"nope").is_err());
    assert!(write_file(&img_min, "/bad\\slash.txt", b"nope").is_err());
    assert!(write_file(&img_min, "/bad:name.txt", b"nope").is_err());

    // Cannot overwrite a directory with a file, nor read a directory as a file.
    mkdir(&img_min, "/adir").expect("mkdir /adir");
    assert!(write_file(&img_min, "/adir", b"nope").is_err());
    assert!(read_file(&img_min, "/adir").is_err());
    // Cannot create a directory where a file already exists.
    assert!(mkdir(&img_min, "/hello.txt").is_err());
}

#[test]
fn artifact_store_operations_and_sanitization() {
    let tmp = TempDir::new("artifact-store");
    let store = ArtifactStore::new(tmp.path().join("uploads")).expect("create store");
    assert_eq!(store.root_dir(), tmp.path().join("uploads"));

    // ArtifactKind parsing & extension detection.
    assert_eq!(
        ArtifactKind::from_filename("app.bin"),
        ArtifactKind::Firmware
    );
    assert_eq!(
        ArtifactKind::from_filename("app.HEX"),
        ArtifactKind::Firmware
    );
    assert_eq!(ArtifactKind::from_filename("app.elf"), ArtifactKind::Elf);
    assert_eq!(
        ArtifactKind::from_filename("keys.efuse"),
        ArtifactKind::Efuse
    );
    assert_eq!(ArtifactKind::from_filename("disk.img"), ArtifactKind::Sd);
    assert_eq!(ArtifactKind::from_filename("disk.fat32"), ArtifactKind::Sd);
    assert_eq!(
        ArtifactKind::from_filename("custom.toml"),
        ArtifactKind::Board
    );
    assert_eq!(
        ArtifactKind::from_filename("notes.txt"),
        ArtifactKind::Other
    );
    assert_eq!(
        ArtifactKind::from_str("firmware").unwrap(),
        ArtifactKind::Firmware
    );
    assert_eq!(ArtifactKind::from_str("SD").unwrap(), ArtifactKind::Sd);
    assert!(ArtifactKind::from_str("invalid_kind").is_err());

    // Store various artifacts.
    let fw = store
        .store_bytes("firmware_v1.bin", None, &[0xE9, 0x01, 0x02, 0x03])
        .expect("store fw");
    assert_eq!(fw.kind, ArtifactKind::Firmware);
    assert_eq!(fw.size_bytes, 4);
    assert_eq!(fw.download_url, format!("/api/uploads/{}", fw.id));
    assert!(fw.created_at.ends_with('Z'));
    assert!(fw.path.exists());

    let board = store
        .store_bytes("my-board.toml", None, b"[board]\nname = \"test\"\n")
        .expect("store board");
    assert_eq!(board.kind, ArtifactKind::Board);

    let efuse = store
        .store_bytes("efuse.bin", Some(ArtifactKind::Efuse), &[0xAA; 128])
        .expect("store efuse with explicit kind");
    assert_eq!(efuse.kind, ArtifactKind::Efuse);

    // Malicious filename sanitization.
    let evil = store
        .store_bytes("../../etc/passwd", None, b"not-passwd")
        .expect("store sanitized");
    assert_eq!(evil.filename, "passwd");
    assert_eq!(evil.path.parent(), Some(store.root_dir()));
    assert!(!evil.path.to_string_lossy().contains(".."));

    assert_eq!(sanitize_filename("..\\..\\windows\\cmd.exe"), "cmd.exe");
    assert_eq!(sanitize_filename("../.."), "artifact.bin");
    assert_eq!(sanitize_filename(""), "artifact.bin");
    assert_eq!(sanitize_filename("...hidden..bin"), "hidden.bin");

    // Create SD image via store and verify FAT32 operations work on it.
    let sd = store
        .create_sd_image(Some("books-card"), 34)
        .expect("create sd image");
    assert_eq!(sd.kind, ArtifactKind::Sd);
    assert_eq!(sd.filename, "books-card.img");
    assert_eq!(sd.size_bytes, 34 * 1024 * 1024);
    sdcard::write_file(&sd.path, "/welcome.txt", b"hello sd").expect("write into store SD");
    assert_eq!(
        sdcard::read_file(&sd.path, "/welcome.txt").unwrap(),
        b"hello sd"
    );

    // Register an existing external file.
    let ext_file = tmp.path().join("external.elf");
    fs::write(&ext_file, b"\x7fELFxxxx").expect("write external elf");
    let reg = store
        .register_existing_file("external.elf", ArtifactKind::Elf, ext_file.clone())
        .expect("register existing");
    assert_eq!(reg.kind, ArtifactKind::Elf);
    assert_eq!(reg.size_bytes, 8);
    assert_eq!(reg.path, ext_file);

    // Modify file on disk and refresh_size.
    fs::write(&fw.path, [0x55; 256]).expect("grow fw file");
    let refreshed = store.refresh_size(&fw.id).expect("refresh size");
    assert_eq!(refreshed.size_bytes, 256);
    assert_eq!(store.get(&fw.id).unwrap().size_bytes, 256);

    // List and filter by kind.
    assert_eq!(store.list(None).len(), 6);
    assert_eq!(store.list(Some(ArtifactKind::Firmware)).len(), 1);
    assert_eq!(store.list(Some(ArtifactKind::Sd)).len(), 1);
    assert_eq!(store.list(Some(ArtifactKind::Board)).len(), 1);
    assert_eq!(store.list(Some(ArtifactKind::Elf)).len(), 1);
    assert_eq!(store.list(Some(ArtifactKind::Efuse)).len(), 1);
    assert_eq!(store.list(Some(ArtifactKind::Other)).len(), 1);

    // Delete artifact removes from index and disk.
    let fw_path = fw.path.clone();
    assert!(store.delete(&fw.id).expect("delete fw"));
    assert!(!fw_path.exists());
    assert!(store.get(&fw.id).is_none());
    assert!(!store.delete(&fw.id).expect("second delete returns false"));

    // Reloading store from the same directory rediscovers remaining on-disk artifacts.
    let reloaded = ArtifactStore::new(store.root_dir().to_path_buf()).expect("reload store");
    assert!(reloaded.get(&board.id).is_some());
    assert!(reloaded.get(&sd.id).is_some());
    assert!(reloaded.get(&evil.id).is_some());
    assert!(reloaded.get(&fw.id).is_none());
}
