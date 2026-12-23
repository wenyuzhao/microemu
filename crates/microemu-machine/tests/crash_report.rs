use microemu_machine::{analyze_crash, discover_sibling_elf};
use std::path::{Path, PathBuf};

#[inline(never)]
fn microemu_dwarf_symbolize_probe(x: u64) -> u64 {
    std::hint::black_box(x.wrapping_mul(3).wrapping_add(1))
}

/// Convert a runtime function pointer in the current test executable to its ELF virtual address
/// (handling both PIE `ET_DYN` with ASLR and non-PIE `ET_EXEC` binaries on Linux).
fn runtime_addr_to_elf_vma(exe: &Path, runtime_addr: u64) -> u64 {
    let header = std::fs::read(exe).expect("read current_exe");
    assert!(header.len() >= 20 && &header[0..4] == b"\x7fELF");
    let e_type = u16::from_le_bytes([header[16], header[17]]);
    if e_type != 3 {
        // Non-PIE ET_EXEC: runtime VA equals ELF VMA.
        return runtime_addr;
    }

    let canon = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let canon_str = canon.to_string_lossy();
    let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let Some(range) = parts.next() else { continue };
        let _perms = parts.next();
        let Some(offset_hex) = parts.next() else {
            continue;
        };
        let _dev = parts.next();
        let _inode = parts.next();
        let path = parts.collect::<Vec<_>>().join(" ");
        if offset_hex == "00000000" && path == canon_str {
            let start_hex = range.split('-').next().unwrap();
            let base = u64::from_str_radix(start_hex, 16).expect("parse map base");
            return runtime_addr.checked_sub(base).expect("addr >= pie base");
        }
    }
    panic!(
        "could not locate PIE base for '{}' in /proc/self/maps",
        canon.display()
    );
}

#[test]
fn xtensa_guru_meditation_registers_and_backtrace_parsing() {
    let uart: Vec<String> = vec![
        "I (120) boot: ESP-IDF v5.3".into(),
        "I (340) app: starting main loop".into(),
        "\x1b[0;31mGuru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled.\x1b[0m".into(),
        "Core  0 register dump:".into(),
        "PC      : 0x42001234  PS      : 0x00060030  A0      : 0x82001300  A1      : 0x3fc91000".into(),
        "A2      : 0x00000000  A3      : 0x3fc91020  A4      : 0x00000001  A5      : 0x00000000".into(),
        "EXCCAUSE: 0x0000001c  EXCVADDR: 0x00000000".into(),
        "Backtrace: 0x42001234:0x3fc91000 0x42001300:0x3fc91020 0x40378abc:0x3fc91050".into(),
    ];

    let report = analyze_crash(&uart, &[], Some(1), 1_234_000_000, None)
        .expect("should detect Xtensa Guru Meditation crash");

    assert_eq!(report.exit_code, Some(1));
    assert_eq!(report.detected_at_sim_time_ns, 1_234_000_000);
    assert!(report.reason.contains("Guru Meditation Error"));
    assert!(report.reason.contains("LoadProhibited"));
    assert_eq!(report.pc.as_deref(), Some("0x42001234"));
    assert_eq!(report.excvaddr.as_deref(), Some("0x00000000"));
    assert_eq!(
        report.registers.get("EXCCAUSE").map(String::as_str),
        Some("0x0000001c")
    );
    assert_eq!(
        report.registers.get("A0").map(String::as_str),
        Some("0x82001300")
    );
    assert_eq!(report.frames.len(), 3);
    assert_eq!(report.frames[0].index, 0);
    assert_eq!(report.frames[0].pc, 0x4200_1234);
    assert_eq!(report.frames[0].pc_hex, "0x42001234");
    assert_eq!(report.frames[0].sp, Some(0x3fc9_1000));
    assert_eq!(report.frames[0].sp_hex.as_deref(), Some("0x3fc91000"));
    assert_eq!(report.frames[1].pc, 0x4200_1300);
    assert_eq!(report.frames[2].pc, 0x4037_8abc);
    assert!(!report.symbolized);
    assert!(
        report.hint.as_deref().is_some_and(|h| h.contains("--elf")),
        "expected hint mentioning --elf when unsymbolized"
    );
    assert!(report.formatted.contains("=== CRASH REPORT ==="));
    assert!(report.formatted.contains("PC: 0x42001234"));
    assert!(report.formatted.contains("EXCVADDR: 0x00000000"));
    assert!(report.formatted.contains("Stack trace:"));
    assert!(report.formatted.contains("0x42001234"));
}

#[test]
fn riscv_panic_abort_assert_watchdog_stack_canary_and_exit_code() {
    // 1. RISC-V register dump (synthesizes frames from MEPC and RA)
    let riscv_uart: Vec<String> = vec![
        "Guru Meditation Error: Core  0 panic'ed (Load access fault). Exception was unhandled."
            .into(),
        "Core  0 register dump:".into(),
        "MEPC    : 0x42005500  RA      : 0x42005600  SP      : 0x3fc88000  GP      : 0x3fc80000"
            .into(),
        "MCAUSE  : 0x00000005  MTVAL   : 0xdeadbeef".into(),
    ];
    let rv = analyze_crash(&riscv_uart, &[], None, 500_000_000, None)
        .expect("should detect RISC-V panic");
    assert_eq!(rv.pc.as_deref(), Some("0x42005500"));
    assert_eq!(rv.excvaddr.as_deref(), Some("0xdeadbeef"));
    assert_eq!(
        rv.registers.get("MCAUSE").map(String::as_str),
        Some("0x00000005")
    );
    assert_eq!(rv.frames.len(), 2);
    assert_eq!(rv.frames[0].pc, 0x4200_5500);
    assert_eq!(rv.frames[1].pc, 0x4200_5600);

    // 2. abort()
    let abort_uart = vec![
        "abort() was called at PC 0x42009999 on core 0".to_string(),
        "Backtrace: 0x42009999:0x3fc90000 0x4200aaaa:0x3fc90020".to_string(),
    ];
    let ab = analyze_crash(&abort_uart, &[], None, 0, None).expect("abort crash");
    assert!(ab.reason.contains("abort() was called"));
    assert_eq!(ab.pc.as_deref(), Some("0x42009999"));
    assert_eq!(ab.frames.len(), 2);

    // 3. assert failed
    let assert_uart = vec![
        "assert failed: ptr != NULL main.c:42 (init_display)".to_string(),
        "Backtrace: 0x42001000:0x3fc90000".to_string(),
    ];
    let asrt = analyze_crash(&assert_uart, &[], None, 0, None).expect("assert crash");
    assert!(asrt.reason.contains("assert failed: ptr != NULL"));
    assert_eq!(asrt.frames.len(), 1);

    // 4. Stack canary
    let canary_uart = vec![
        "***ERROR*** A stack overflow in task main has been detected.".to_string(),
        "Stack canary watchpoint triggered (main)".to_string(),
    ];
    let can = analyze_crash(&canary_uart, &[], None, 0, None).expect("stack canary crash");
    assert!(can.reason.contains("Stack canary watchpoint triggered"));

    // 5. Task watchdog
    let wdt_uart = vec![
        "E (10500) task_wdt: Task watchdog got triggered. The following tasks/users did not reset the watchdog in time:".to_string(),
    ];
    let wdt = analyze_crash(&wdt_uart, &[], None, 0, None).expect("watchdog crash");
    assert!(wdt.reason.contains("Task watchdog got triggered"));

    // 6. Non-zero exit code without ESP-IDF banner still yields CrashReport
    let stderr_only = vec!["fatal emulator internal trap at PC=0x4200abcd".to_string()];
    let exit_rep = analyze_crash(&[], &stderr_only, Some(139), 42, None)
        .expect("non-zero exit should produce crash report");
    assert_eq!(exit_rep.exit_code, Some(139));
    assert_eq!(exit_rep.pc.as_deref(), Some("0x4200abcd"));
    assert_eq!(exit_rep.stderr_tail.len(), 1);

    // 7. Normal boot logs without exit error return None
    let normal_uart = vec![
        "I (100) boot: ESP-IDF v5.3".to_string(),
        "E (250) wifi: failed to connect, retrying".to_string(),
        "I (300) app_main: ready".to_string(),
    ];
    assert!(analyze_crash(&normal_uart, &[], None, 1000, None).is_none());
    assert!(analyze_crash(&normal_uart, &[], Some(0), 1000, None).is_none());
}

#[test]
fn real_elf_dwarf_symbolization_against_current_exe() {
    let exe = std::env::current_exe().expect("current_exe");
    // Ensure the probe function is linked and not optimized out.
    assert_eq!(microemu_dwarf_symbolize_probe(7), 22);

    let fn_runtime_addr = microemu_dwarf_symbolize_probe as *const () as usize as u64;
    let elf_vma = runtime_addr_to_elf_vma(&exe, fn_runtime_addr);

    let uart = vec![
        "Guru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled."
            .to_string(),
        format!("Backtrace: 0x{elf_vma:x}:0x3fc91000"),
    ];

    let report = analyze_crash(&uart, &[], Some(1), 2_000_000_000, Some(&exe))
        .expect("should produce symbolized crash report");

    assert!(
        report.symbolized,
        "expected ELF/DWARF symbolization to succeed"
    );
    assert_eq!(
        report.elf_path.as_deref(),
        Some(exe.to_string_lossy().as_ref())
    );
    assert!(!report.frames.is_empty());

    let matched = report.frames.iter().any(|f| {
        let fn_ok = f
            .function
            .as_deref()
            .is_some_and(|name| name.contains("microemu_dwarf_symbolize_probe"));
        let file_ok = f
            .file
            .as_deref()
            .is_some_and(|file| file.ends_with("crash_report.rs"));
        let line_ok = f.line.is_some_and(|l| l > 0 && l < 30);
        fn_ok && file_ok && line_ok
    });
    assert!(
        matched,
        "expected frame resolving microemu_dwarf_symbolize_probe in crash_report.rs, got:\n{}",
        report.formatted
    );
    assert!(report.formatted.contains("microemu_dwarf_symbolize_probe"));
    assert!(report.formatted.contains("crash_report.rs:"));
}

#[test]
fn discover_sibling_elf_rules() {
    let base =
        std::env::temp_dir().join(format!("microemu-discover-elf-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);

    // Case 1: exact stem match wins even if another app elf exists
    let d1 = base.join("case1");
    std::fs::create_dir_all(&d1).unwrap();
    let fw1 = d1.join("my_app.bin");
    let elf1 = d1.join("my_app.elf");
    let other1 = d1.join("other.elf");
    std::fs::write(&fw1, b"bin").unwrap();
    std::fs::write(&elf1, b"elf").unwrap();
    std::fs::write(&other1, b"elf").unwrap();
    assert_eq!(discover_sibling_elf(&fw1), Some(elf1));

    // Case 2: single app elf discovered when bootloader/partition/rom elfs are present
    let d2 = base.join("case2");
    std::fs::create_dir_all(&d2).unwrap();
    let fw2 = d2.join("merged-flash.bin");
    let app2 = d2.join("stopwatch_fw.elf");
    std::fs::write(&fw2, b"bin").unwrap();
    std::fs::write(&app2, b"elf").unwrap();
    std::fs::write(d2.join("bootloader.elf"), b"elf").unwrap();
    std::fs::write(d2.join("partition-table.elf"), b"elf").unwrap();
    std::fs::write(d2.join("esp32s3_rom.elf"), b"elf").unwrap();
    assert_eq!(discover_sibling_elf(&fw2), Some(app2));

    // Case 3: ambiguous multiple app elfs -> None
    let d3 = base.join("case3");
    std::fs::create_dir_all(&d3).unwrap();
    let fw3 = d3.join("merged-flash.bin");
    std::fs::write(&fw3, b"bin").unwrap();
    std::fs::write(d3.join("app_a.elf"), b"elf").unwrap();
    std::fs::write(d3.join("app_b.elf"), b"elf").unwrap();
    assert_eq!(discover_sibling_elf(&fw3), None);

    // Case 4: no elfs -> None
    let d4 = base.join("case4");
    std::fs::create_dir_all(&d4).unwrap();
    let fw4 = d4.join("merged-flash.bin");
    std::fs::write(&fw4, b"bin").unwrap();
    assert_eq!(discover_sibling_elf(&fw4), None);

    let _ = std::fs::remove_dir_all(&base);
    let _: PathBuf = base;
}

#[test]
fn preformatted_esp_emu_frames_and_machine_handle_helpers() {
    let stderr = vec![
        "esp-emu: panic intercepted on core 0 (StoreProhibited)".to_string(),
        "PC=0x42002222 EXCVADDR=0x00000004".to_string(),
        "#0  0x42002222 in bad_write at src/driver.c:88".to_string(),
        "#1  0x42002300 in app_main (src/main.c:120) [sp=0x3fc91040]".to_string(),
    ];
    let rep = analyze_crash(&[], &stderr, Some(1), 999_000_000, None)
        .expect("should parse preformatted esp-emu crash");
    assert!(rep.symbolized);
    assert_eq!(rep.frames.len(), 2);
    assert_eq!(rep.frames[0].function.as_deref(), Some("bad_write"));
    assert_eq!(rep.frames[0].file.as_deref(), Some("src/driver.c"));
    assert_eq!(rep.frames[0].line, Some(88));
    assert!(
        rep.frames[0]
            .raw
            .as_deref()
            .is_some_and(|r| r.contains("#0"))
    );
    assert_eq!(rep.frames[1].function.as_deref(), Some("app_main"));
    assert_eq!(rep.frames[1].file.as_deref(), Some("src/main.c"));
    assert_eq!(rep.frames[1].line, Some(120));
    assert_eq!(rep.frames[1].sp_hex.as_deref(), Some("0x3fc91040"));

    // Test MachineHandle stderr_lines_window / push_stderr_line / last_crash / analyze_crash_with_elf
    let cpus = microemu_core::CpuBackendRegistry::with_builtins();
    let board_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../boards/m5-stopwatch.toml");
    let board = microemu_config::load_board_file(&board_path).expect("load board");
    let machine = microemu_machine::Machine::build_offline(board, &cpus).expect("build offline");
    let handle = machine.handle();

    assert!(handle.last_crash().is_none());
    handle.push_stderr_line("esp-emu: starting");
    let (total, lines) = handle.stderr_lines_window();
    assert_eq!(total, 1);
    assert_eq!(lines, vec!["esp-emu: starting".to_string()]);
    assert!(handle.last_crash().is_none());

    let exe = std::env::current_exe().expect("current_exe");
    let vma = runtime_addr_to_elf_vma(
        &exe,
        microemu_dwarf_symbolize_probe as *const () as usize as u64,
    );
    handle.push_uart_line(
        "Guru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled.",
    );
    handle.push_uart_line(format!("Backtrace: 0x{vma:x}:0x3fc91000"));

    let unsym = handle.last_crash().expect("detect crash via handle");
    assert!(!unsym.symbolized);
    let resym = handle
        .analyze_crash_with_elf(Some(&exe))
        .expect("re-symbolize via handle");
    assert!(resym.symbolized);
    assert!(resym.formatted.contains("microemu_dwarf_symbolize_probe"));
}
