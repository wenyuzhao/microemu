use object::{Architecture, Object, ObjectSection, ObjectSymbol, SymbolKind};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const TAIL_LINES: usize = 30;

/// Single stack frame in a detected firmware crash report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StackFrame {
    pub index: usize,
    pub pc: u64,
    pub pc_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sp_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol_offset: Option<u64>,
    #[serde(default)]
    pub inlined: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

/// Structured crash report parsed from UART/stderr output and optionally symbolized via ELF/DWARF.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrashReport {
    pub detected_at_sim_time_ns: u64,
    pub exit_code: Option<i32>,
    pub reason: String,
    pub pc: Option<String>,
    pub excvaddr: Option<String>,
    pub registers: BTreeMap<String, String>,
    pub frames: Vec<StackFrame>,
    pub symbolized: bool,
    pub elf_path: Option<String>,
    pub raw_backtrace_lines: Vec<String>,
    pub uart_tail: Vec<String>,
    pub stderr_tail: Vec<String>,
    pub hint: Option<String>,
    pub formatted: String,
}

/// Discover a sibling `.elf` application file next to a merged flash firmware image.
///
/// 1. If `<firmware_dir>/<firmware_stem>.elf` exists, return it.
/// 2. Otherwise scan `firmware.parent()` for `.elf` files excluding names containing
///    `bootloader`, `partition`, or `rom` (case-insensitive). If exactly one app `.elf`
///    exists, return it.
pub fn discover_sibling_elf(firmware: &Path) -> Option<PathBuf> {
    let parent = match firmware.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    if let Some(stem) = firmware.file_stem() {
        let exact = parent.join(format!("{}.elf", stem.to_string_lossy()));
        if exact.is_file() {
            return Some(exact);
        }
    }

    let entries = std::fs::read_dir(parent).ok()?;
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_elf = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("elf"));
        if !is_elf {
            continue;
        }
        let name_lower = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name_lower.contains("bootloader")
            || name_lower.contains("partition")
            || name_lower.contains("rom")
        {
            continue;
        }
        candidates.push(path);
    }

    if candidates.len() == 1 {
        candidates.into_iter().next()
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct ParsedFrame {
    pc: u64,
    sp: Option<u64>,
    is_return_addr: bool,
    function: Option<String>,
    file: Option<String>,
    line: Option<u32>,
    symbol_offset: Option<u64>,
    raw: Option<String>,
}

/// Analyze captured UART and stderr output (and optional process exit code) for firmware crashes,
/// extracting registers and stack frames and symbolizing them against `elf_path` when provided.
pub fn analyze_crash(
    uart_lines: &[String],
    stderr_lines: &[String],
    exit_code: Option<i32>,
    sim_time_ns: u64,
    elf_path: Option<&Path>,
) -> Option<CrashReport> {
    let clean_uart: Vec<String> = uart_lines.iter().map(|l| strip_ansi(l)).collect();
    let clean_stderr: Vec<String> = stderr_lines.iter().map(|l| strip_ansi(l)).collect();

    // Find the latest primary crash banner in UART so repeated boots/crashes focus on the latest one.
    let uart_start = clean_uart
        .iter()
        .rposition(|line| is_primary_crash_banner(line))
        .unwrap_or(0);
    let uart_slice = &clean_uart[uart_start..];

    let mut best_reason: Option<(u8, String)> = None;
    let mut registers: BTreeMap<String, String> = BTreeMap::new();
    let mut raw_backtrace_lines: Vec<String> = Vec::new();
    let mut bt_frames: Vec<ParsedFrame> = Vec::new();
    let mut numbered_frames: Vec<ParsedFrame> = Vec::new();

    // Scan UART lines (starting from latest primary crash banner if any).
    for line in uart_slice {
        if let Some((prio, reason)) = classify_uart_crash_line(line) {
            update_reason(&mut best_reason, prio, reason);
        }
        extract_registers_from_line(line, &mut registers);
        if let Some(frames) = parse_backtrace_line(line) {
            raw_backtrace_lines.push(line.trim().to_string());
            bt_frames.extend(frames);
            update_reason(&mut best_reason, 60, "Crash backtrace captured".to_string());
        } else if let Some(frame) = parse_numbered_frame_line(line) {
            raw_backtrace_lines.push(line.trim().to_string());
            numbered_frames.push(frame);
            update_reason(&mut best_reason, 60, "Crash backtrace captured".to_string());
        }
    }

    // Scan stderr lines (from esp-emu).
    let stderr_start = clean_stderr
        .iter()
        .rposition(|line| is_primary_crash_banner(line))
        .unwrap_or(0);
    let stderr_slice = &clean_stderr[stderr_start..];
    for line in stderr_slice {
        if let Some((prio, reason)) = classify_stderr_crash_line(line) {
            update_reason(&mut best_reason, prio, reason);
        }
        extract_registers_from_line(line, &mut registers);
        if let Some(frames) = parse_backtrace_line(line) {
            raw_backtrace_lines.push(line.trim().to_string());
            bt_frames.extend(frames);
            update_reason(&mut best_reason, 60, "Crash backtrace captured".to_string());
        } else if let Some(frame) = parse_numbered_frame_line(line) {
            raw_backtrace_lines.push(line.trim().to_string());
            numbered_frames.push(frame);
            update_reason(&mut best_reason, 60, "Crash backtrace captured".to_string());
        }
    }

    // Non-zero exit code always produces a CrashReport.
    if let Some(code) = exit_code
        && code != 0
    {
        if best_reason.is_none() {
            // Check stderr for any generic error line to give a more informative reason.
            if let Some(err_line) = clean_stderr
                .iter()
                .rev()
                .find(|l| {
                    let lo = l.to_ascii_lowercase();
                    !l.trim().is_empty() && (lo.contains("error") || lo.contains("failed"))
                })
                .map(|s| s.trim().to_string())
            {
                update_reason(
                    &mut best_reason,
                    20,
                    format!("esp-emu exited with status {code}: {err_line}"),
                );
            }
        }
        update_reason(
            &mut best_reason,
            10,
            format!("esp-emu exited unexpectedly with status {code}"),
        );
    }

    let (_, reason) = best_reason?;

    // Choose and merge parsed frames:
    // - If both Backtrace: PC:SP and pre-formatted #N lines exist, enrich Backtrace frames
    //   with any pre-parsed symbol info from matching #N frames.
    // - Otherwise use whichever list is non-empty.
    // - If neither produced frames, synthesize from PC/MEPC and A0/RA registers.
    let mut parsed_frames = if !bt_frames.is_empty() {
        if !numbered_frames.is_empty() {
            for bf in &mut bt_frames {
                if let Some(nf) = numbered_frames.iter().find(|n| n.pc == bf.pc) {
                    if bf.function.is_none() {
                        bf.function = nf.function.clone();
                    }
                    if bf.file.is_none() {
                        bf.file = nf.file.clone();
                        bf.line = nf.line;
                    }
                    if bf.symbol_offset.is_none() {
                        bf.symbol_offset = nf.symbol_offset;
                    }
                    if bf.raw.is_none() {
                        bf.raw = nf.raw.clone();
                    }
                }
            }
        }
        bt_frames
    } else if !numbered_frames.is_empty() {
        numbered_frames
    } else {
        synthesize_frames_from_registers(&registers)
    };

    // Ensure index 0 is not marked as return address; subsequent frames in a stack trace are.
    for (i, frame) in parsed_frames.iter_mut().enumerate() {
        if i == 0 {
            frame.is_return_addr = false;
        }
    }

    let pc = registers
        .get("PC")
        .or_else(|| registers.get("MEPC"))
        .cloned()
        .or_else(|| parsed_frames.first().map(|f| format_hex_addr(f.pc)));
    let excvaddr = registers
        .get("EXCVADDR")
        .or_else(|| registers.get("MTVAL"))
        .cloned();

    // Symbolize frames via pure-Rust ELF/DWARF if elf_path is provided.
    let mut elf_error: Option<String> = None;
    let (frames, symbolized) = if let Some(path) = elf_path {
        match symbolize_frames_with_elf(path, &parsed_frames) {
            Ok((sym_frames, any_sym)) => (sym_frames, any_sym),
            Err(err) => {
                elf_error = Some(err);
                (finalize_unsym_frames(&parsed_frames), false)
            }
        }
    } else {
        let frames = finalize_unsym_frames(&parsed_frames);
        let pre_sym = frames
            .iter()
            .any(|f| f.function.is_some() || f.file.is_some());
        (frames, pre_sym)
    };

    let elf_path_str = elf_path.map(|p| p.display().to_string());

    let hint = if !frames.is_empty() && !symbolized {
        match (&elf_path_str, elf_error) {
            (None, _) => Some(
                "No ELF binary was provided or auto-discovered; pass --elf <path/to/app.elf> (or 'elf' in start_machine / get_crash_report) to symbolize stack trace addresses to function names and file:line.".to_string(),
            ),
            (Some(p), Some(err)) => Some(format!(
                "Failed to load ELF '{p}' for symbolization ({err}); verify the ELF path is readable and matches the flashed firmware."
            )),
            (Some(p), None) => Some(format!(
                "Could not resolve addresses against ELF '{p}'; verify the ELF matches the flashed firmware and was built with debug symbols."
            )),
        }
    } else {
        None
    };

    let uart_tail = tail_slice(uart_lines, TAIL_LINES);
    let stderr_tail = tail_slice(stderr_lines, TAIL_LINES);

    let mut report = CrashReport {
        detected_at_sim_time_ns: sim_time_ns,
        exit_code,
        reason,
        pc,
        excvaddr,
        registers,
        frames,
        symbolized,
        elf_path: elf_path_str,
        raw_backtrace_lines,
        uart_tail,
        stderr_tail,
        hint,
        formatted: String::new(),
    };
    report.formatted = format_crash_report(&report);
    Some(report)
}

fn tail_slice(lines: &[String], max_lines: usize) -> Vec<String> {
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].to_vec()
}

fn update_reason(best: &mut Option<(u8, String)>, prio: u8, reason: String) {
    match best {
        Some((cur_prio, _)) if *cur_prio > prio => {}
        _ => *best = Some((prio, reason)),
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if nc.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

fn is_primary_crash_banner(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("guru meditation error")
        || (lower.contains("core ") && lower.contains("panic'ed"))
        || lower.contains("abort() was called")
        || lower.contains("assert failed:")
        || lower.contains("task watchdog got triggered")
        || lower.contains("interrupt wdt timeout")
        || lower.contains("stack canary watchpoint triggered")
        || lower.contains("panicked at ")
}

fn classify_uart_crash_line(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("guru meditation error") {
        return Some((100, trimmed.to_string()));
    }
    if lower.contains("core ") && lower.contains("panic'ed") {
        return Some((98, trimmed.to_string()));
    }
    if lower.contains("abort() was called") {
        return Some((95, trimmed.to_string()));
    }
    if lower.contains("assert failed:") {
        return Some((90, trimmed.to_string()));
    }
    if lower.contains("stack canary watchpoint triggered") {
        return Some((85, trimmed.to_string()));
    }
    if lower.contains("task watchdog got triggered") || lower.contains("interrupt wdt timeout") {
        return Some((80, trimmed.to_string()));
    }
    if lower.contains("panicked at ") || lower.contains("rust panic") {
        return Some((75, trimmed.to_string()));
    }
    None
}

fn classify_stderr_crash_line(line: &str) -> Option<(u8, String)> {
    if let Some(res) = classify_uart_crash_line(line) {
        return Some(res);
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_crash_kw = [
        "panic",
        "fatal",
        "trapped",
        "double exception",
        "unhandled exception",
        "cpu exception",
        "exception:",
        "exception ",
        "segfault",
        "illegal instruction",
        "core dump",
        "abort",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    if is_crash_kw {
        return Some((70, trimmed.to_string()));
    }
    None
}

fn is_known_register(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "PC" | "PS"
            | "EXCCAUSE"
            | "EXCVADDR"
            | "LBEG"
            | "LEND"
            | "LCOUNT"
            | "SAR"
            | "A0"
            | "A1"
            | "A2"
            | "A3"
            | "A4"
            | "A5"
            | "A6"
            | "A7"
            | "A8"
            | "A9"
            | "A10"
            | "A11"
            | "A12"
            | "A13"
            | "A14"
            | "A15"
            | "MEPC"
            | "RA"
            | "SP"
            | "GP"
            | "TP"
            | "MCAUSE"
            | "MTVAL"
            | "MSTATUS"
            | "MHARTID"
            | "T0"
            | "T1"
            | "T2"
            | "T3"
            | "T4"
            | "T5"
            | "T6"
            | "S0"
            | "S1"
            | "S2"
            | "S3"
            | "S4"
            | "S5"
            | "S6"
            | "S7"
            | "S8"
            | "S9"
            | "S10"
            | "S11"
    )
}

fn parse_hex_token(token: &str) -> Option<u64> {
    let cleaned =
        token.trim_matches(|c: char| matches!(c, ',' | ';' | ')' | '(' | ']' | '[' | '.'));
    let hex = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 16 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

fn format_hex_addr(addr: u64) -> String {
    if addr <= 0xFFFF_FFFF {
        format!("0x{addr:08x}")
    } else {
        format!("0x{addr:016x}")
    }
}

fn extract_registers_from_line(line: &str, registers: &mut BTreeMap<String, String>) {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];

        // Case 1: REG=0xVAL
        if let Some((lhs, rhs)) = tok.split_once('=') {
            let reg = lhs.trim_matches(|c: char| matches!(c, '(' | '[' | ','));
            if is_known_register(reg)
                && let Some(val) = parse_hex_token(rhs)
            {
                registers.insert(reg.to_ascii_uppercase(), format_hex_addr(val));
                i += 1;
                continue;
            }
        }

        // Case 2: REG:0xVAL or REG: 0xVAL
        if let Some((lhs, rhs)) = tok.split_once(':') {
            let reg = lhs.trim_matches(|c: char| matches!(c, '(' | '[' | ','));
            if is_known_register(reg) {
                if !rhs.is_empty() {
                    if let Some(val) = parse_hex_token(rhs) {
                        registers.insert(reg.to_ascii_uppercase(), format_hex_addr(val));
                        i += 1;
                        continue;
                    }
                } else if i + 1 < tokens.len()
                    && let Some(val) = parse_hex_token(tokens[i + 1])
                {
                    registers.insert(reg.to_ascii_uppercase(), format_hex_addr(val));
                    i += 2;
                    continue;
                }
            }
        }

        // Case 3: REG : 0xVAL or REG = 0xVAL
        if is_known_register(tok)
            && i + 2 < tokens.len()
            && matches!(tokens[i + 1], ":" | "=")
            && let Some(val) = parse_hex_token(tokens[i + 2])
        {
            registers.insert(tok.to_ascii_uppercase(), format_hex_addr(val));
            i += 3;
            continue;
        }

        // Case 4: "at PC 0x..." (e.g. "abort() was called at PC 0x42001234 on core 0")
        if tok.eq_ignore_ascii_case("PC")
            && i > 0
            && tokens[i - 1].eq_ignore_ascii_case("at")
            && i + 1 < tokens.len()
            && let Some(val) = parse_hex_token(tokens[i + 1])
        {
            registers.insert("PC".to_string(), format_hex_addr(val));
            i += 2;
            continue;
        }

        i += 1;
    }
}

fn parse_backtrace_line(line: &str) -> Option<Vec<ParsedFrame>> {
    let lower = line.to_ascii_lowercase();
    let bt_pos = lower.find("backtrace:")?;
    let rest = &line[bt_pos + "backtrace:".len()..];
    let mut frames = Vec::new();
    for tok in rest.split_whitespace() {
        if tok.contains("CORRUPTED") || tok.starts_with('|') {
            continue;
        }
        if let Some((pc_str, sp_str)) = tok.split_once(':') {
            if let Some(pc) = parse_hex_token(pc_str)
                && pc != 0
            {
                let sp = parse_hex_token(sp_str);
                frames.push(ParsedFrame {
                    pc,
                    sp,
                    is_return_addr: !frames.is_empty(),
                    function: None,
                    file: None,
                    line: None,
                    symbol_offset: None,
                    raw: None,
                });
            }
        } else if let Some(pc) = parse_hex_token(tok)
            && pc != 0
        {
            frames.push(ParsedFrame {
                pc,
                sp: None,
                is_return_addr: !frames.is_empty(),
                function: None,
                file: None,
                line: None,
                symbol_offset: None,
                raw: None,
            });
        }
    }
    if frames.is_empty() {
        None
    } else {
        Some(frames)
    }
}

/// Parse pre-formatted frame lines like:
/// - `#0  0x42001234 in crash_here at src/main.c:42`
/// - `#1  0x42001300 in app_main (src/main.c:60)`
/// - `#2  0x42001400 in foo+0x14`
/// - `#3  0x42001500`
fn parse_numbered_frame_line(line: &str) -> Option<ParsedFrame> {
    let trimmed = line.trim();
    let after_hash = trimmed.strip_prefix('#')?;
    let mut parts = after_hash.split_whitespace();
    let idx_str = parts.next()?;
    if idx_str.is_empty() || !idx_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let idx: usize = idx_str.parse().ok()?;
    let pc_tok = parts.next()?;
    let pc = parse_hex_token(pc_tok)?;
    if pc == 0 {
        return None;
    }

    // Reconstruct remainder after the PC token.
    let pc_pos = trimmed.find(pc_tok)?;
    let rest = trimmed[pc_pos + pc_tok.len()..].trim();

    let mut function: Option<String> = None;
    let mut file: Option<String> = None;
    let mut line_num: Option<u32> = None;
    let mut symbol_offset: Option<u64> = None;
    let mut sp: Option<u64> = None;

    // Optional trailing `[sp=0x...]`
    let rest_no_sp = if let Some(sp_idx) = rest.find("[sp=") {
        if let Some(end_idx) = rest[sp_idx..].find(']') {
            let sp_val = &rest[sp_idx + 4..sp_idx + end_idx];
            sp = parse_hex_token(sp_val);
            rest[..sp_idx].trim()
        } else {
            rest
        }
    } else {
        rest
    };

    if let Some(after_in) = rest_no_sp.strip_prefix("in ") {
        let after_in = after_in.trim();
        let (fn_part, loc_part) = if let Some(at_idx) = after_in.find(" at ") {
            (&after_in[..at_idx], Some(after_in[at_idx + 4..].trim()))
        } else if let Some(paren_idx) = after_in.rfind(" (") {
            let inner = after_in[paren_idx + 2..].trim().trim_end_matches(')');
            if inner.contains(':') {
                (&after_in[..paren_idx], Some(inner))
            } else {
                (after_in, None)
            }
        } else {
            (after_in, None)
        };

        let fn_clean = fn_part.trim();
        if !fn_clean.is_empty() && fn_clean != "<unknown>" && fn_clean != "??" {
            if let Some((base_fn, off_str)) = fn_clean.rsplit_once("+0x") {
                function = Some(base_fn.trim().to_string());
                symbol_offset = u64::from_str_radix(off_str.trim(), 16).ok();
            } else {
                function = Some(fn_clean.to_string());
            }
        }

        if let Some(loc) = loc_part
            && let Some((f, l)) = split_file_line(loc)
        {
            file = Some(f);
            line_num = l;
        }
    }

    Some(ParsedFrame {
        pc,
        sp,
        is_return_addr: idx > 0,
        function,
        file,
        line: line_num,
        symbol_offset,
        raw: Some(trimmed.to_string()),
    })
}

fn split_file_line(loc: &str) -> Option<(String, Option<u32>)> {
    let loc = loc.trim();
    if loc.is_empty() || loc == "??:0" || loc == "??:?" {
        return None;
    }
    if let Some((f, l_str)) = loc.rsplit_once(':') {
        let line = l_str.trim().parse::<u32>().ok().filter(|&n| n > 0);
        if !f.is_empty() {
            return Some((f.to_string(), line));
        }
    }
    Some((loc.to_string(), None))
}

fn synthesize_frames_from_registers(registers: &BTreeMap<String, String>) -> Vec<ParsedFrame> {
    let mut frames = Vec::new();
    let pc = registers
        .get("PC")
        .or_else(|| registers.get("MEPC"))
        .and_then(|s| parse_hex_token(s))
        .filter(|&v| v != 0);
    let sp = registers
        .get("SP")
        .or_else(|| registers.get("A1"))
        .and_then(|s| parse_hex_token(s));

    if let Some(pc_val) = pc {
        frames.push(ParsedFrame {
            pc: pc_val,
            sp,
            is_return_addr: false,
            function: None,
            file: None,
            line: None,
            symbol_offset: None,
            raw: None,
        });
    }

    // Frame #1 from A0 (Xtensa) or RA (RISC-V) if it looks like a code address (>= 0x4000_0000).
    let ret_addr = if let Some(a0_str) = registers.get("A0") {
        parse_hex_token(a0_str).map(|raw| {
            // Xtensa windowed ABI encodes call increment in bits 31..30 (0x8xxxxxxx / 0xcxxxxxxx);
            // unmask to the top 2 bits of PC (0x4xxxxxxx on ESP32).
            if raw <= 0xFFFF_FFFF && matches!(raw & 0xC000_0000, 0x8000_0000 | 0xC000_0000) {
                let top = pc.map(|p| p & 0xC000_0000).unwrap_or(0x4000_0000);
                (raw & 0x3FFF_FFFF) | if top != 0 { top } else { 0x4000_0000 }
            } else {
                raw
            }
        })
    } else if let Some(ra_str) = registers.get("RA") {
        parse_hex_token(ra_str)
    } else {
        None
    };

    if let Some(ret_pc) = ret_addr
        && ret_pc >= 0x4000_0000
        && Some(ret_pc) != pc
    {
        frames.push(ParsedFrame {
            pc: ret_pc,
            sp: None,
            is_return_addr: true,
            function: None,
            file: None,
            line: None,
            symbol_offset: None,
            raw: None,
        });
    }

    frames
}

fn finalize_unsym_frames(parsed: &[ParsedFrame]) -> Vec<StackFrame> {
    parsed
        .iter()
        .enumerate()
        .map(|(i, pf)| StackFrame {
            index: i,
            pc: pf.pc,
            pc_hex: format_hex_addr(pf.pc),
            sp: pf.sp,
            sp_hex: pf.sp.map(format_hex_addr),
            function: pf.function.clone(),
            file: pf.file.clone(),
            line: pf.line,
            symbol_offset: pf.symbol_offset,
            inlined: false,
            raw: pf.raw.clone(),
        })
        .collect()
}

struct ElfSym {
    addr: u64,
    size: u64,
    name: String,
}

struct ResolvedEntry {
    function: Option<String>,
    file: Option<String>,
    line: Option<u32>,
    symbol_offset: Option<u64>,
    inlined: bool,
}

fn symbolize_frames_with_elf(
    elf_path: &Path,
    parsed: &[ParsedFrame],
) -> Result<(Vec<StackFrame>, bool), String> {
    let bytes = std::fs::read(elf_path).map_err(|e| e.to_string())?;
    let obj = object::File::parse(&bytes[..]).map_err(|e| e.to_string())?;
    let arch = obj.architecture();

    // Collect valid loaded section ranges so symtab lookups don't falsely match out-of-range ROM addresses.
    let section_ranges: Vec<(u64, u64)> = obj
        .sections()
        .filter_map(|sec| {
            let addr = sec.address();
            let size = sec.size();
            if addr != 0 && size > 0 {
                Some((addr, addr.saturating_add(size)))
            } else {
                None
            }
        })
        .collect();

    // Build sorted symbol table from .symtab (and dynamic symbols as backup).
    let mut syms: Vec<ElfSym> = Vec::new();
    for sym in obj.symbols().chain(obj.dynamic_symbols()) {
        if !sym.is_definition() {
            continue;
        }
        let addr = sym.address();
        if addr == 0 {
            continue;
        }
        if !matches!(
            sym.kind(),
            SymbolKind::Text | SymbolKind::Unknown | SymbolKind::Label
        ) {
            continue;
        }
        let Ok(raw_name) = sym.name() else {
            continue;
        };
        if raw_name.is_empty() || raw_name.starts_with('$') {
            continue;
        }
        let demangled = addr2line::demangle_auto(Cow::Borrowed(raw_name), None).into_owned();
        syms.push(ElfSym {
            addr,
            size: sym.size(),
            name: demangled,
        });
    }
    syms.sort_by_key(|s| (s.addr, Reverse(s.size)));
    syms.dedup_by(|a, b| a.addr == b.addr && a.name == b.name);

    let lookup_symtab = |addr: u64| -> Option<(String, u64)> {
        if !section_ranges.is_empty()
            && !section_ranges
                .iter()
                .any(|&(start, end)| addr >= start && addr < end)
        {
            return None;
        }
        let pos = syms.partition_point(|s| s.addr <= addr);
        if pos == 0 {
            return None;
        }
        // Check nearest symbol(s) at or below `addr`.
        let cand = &syms[pos - 1];
        let offset = addr.saturating_sub(cand.addr);
        if cand.size > 0 {
            if offset < cand.size {
                return Some((cand.name.clone(), offset));
            }
            // Some linkers emit size==0 or slightly short sizes; check if an earlier overlapping symbol covers addr.
            for prev in syms[..pos - 1].iter().rev().take(8) {
                if prev.size > 0 && addr < prev.addr.saturating_add(prev.size) {
                    return Some((prev.name.clone(), addr.saturating_sub(prev.addr)));
                }
            }
            None
        } else if offset < 0x10_0000 {
            Some((cand.name.clone(), offset))
        } else {
            None
        }
    };

    let endian = if obj.is_little_endian() {
        gimli::RunTimeEndian::Little
    } else {
        gimli::RunTimeEndian::Big
    };

    let dwarf_cow = gimli::DwarfSections::load(|id| -> Result<Cow<'_, [u8]>, object::Error> {
        match obj.section_by_name(id.name()) {
            Some(sec) => Ok(sec.uncompressed_data().unwrap_or(Cow::Borrowed(&[]))),
            None => Ok(Cow::Borrowed(&[])),
        }
    })
    .ok();

    let ctx = dwarf_cow.as_ref().and_then(|dc| {
        let dwarf = dc.borrow(|section| gimli::EndianSlice::new(section, endian));
        addr2line::Context::from_dwarf(dwarf).ok()
    });

    let resolve_addr = |lookup_pc: u64| -> Vec<ResolvedEntry> {
        let sym_hit = lookup_symtab(lookup_pc);

        if let Some(ref c) = ctx
            && let Ok(mut iter) = c.find_frames(lookup_pc).skip_all_loads()
        {
            let mut dwarf_frames = Vec::new();
            while let Ok(Some(frame)) = iter.next() {
                let func = frame
                    .function
                    .as_ref()
                    .and_then(|f| f.demangle().ok())
                    .map(|s| s.into_owned());
                let file = frame
                    .location
                    .as_ref()
                    .and_then(|l| l.file)
                    .map(str::to_string);
                let line = frame.location.as_ref().and_then(|l| l.line);
                if func.is_some() || file.is_some() {
                    dwarf_frames.push((func, file, line));
                }
            }
            if !dwarf_frames.is_empty() {
                let total = dwarf_frames.len();
                return dwarf_frames
                    .into_iter()
                    .enumerate()
                    .map(|(k, (func, file, line))| {
                        let is_outermost = k + 1 == total;
                        let (final_func, symbol_offset) = if is_outermost {
                            match (func, &sym_hit) {
                                (Some(f), Some((_, off))) => (Some(f), Some(*off)),
                                (Some(f), None) => (Some(f), None),
                                (None, Some((sf, off))) => (Some(sf.clone()), Some(*off)),
                                (None, None) => (None, None),
                            }
                        } else {
                            (func, None)
                        };
                        ResolvedEntry {
                            function: final_func,
                            file,
                            line,
                            symbol_offset,
                            inlined: !is_outermost,
                        }
                    })
                    .collect();
            }

            if let Ok(Some(loc)) = c.find_location(lookup_pc)
                && (loc.file.is_some() || sym_hit.is_some())
            {
                let (func, off) = match sym_hit {
                    Some((f, o)) => (Some(f), Some(o)),
                    None => (None, None),
                };
                return vec![ResolvedEntry {
                    function: func,
                    file: loc.file.map(str::to_string),
                    line: loc.line,
                    symbol_offset: off,
                    inlined: false,
                }];
            }
        }

        if let Some((func, off)) = sym_hit {
            return vec![ResolvedEntry {
                function: Some(func),
                file: None,
                line: None,
                symbol_offset: Some(off),
                inlined: false,
            }];
        }

        Vec::new()
    };

    let mut out_frames = Vec::new();
    let mut any_symbolized = false;

    for pf in parsed {
        let candidates: Vec<u64> =
            if pf.is_return_addr && arch == Architecture::Xtensa && pf.pc >= 3 {
                vec![pf.pc.saturating_sub(3), pf.pc]
            } else if pf.is_return_addr
                && matches!(arch, Architecture::Riscv32 | Architecture::Riscv64)
                && pf.pc >= 2
            {
                vec![pf.pc.saturating_sub(2), pf.pc]
            } else if pf.is_return_addr && pf.pc >= 1 {
                vec![pf.pc, pf.pc.saturating_sub(1)]
            } else {
                vec![pf.pc]
            };

        let mut resolved = Vec::new();
        for cand in candidates {
            let entries = resolve_addr(cand);
            if !entries.is_empty() {
                resolved = entries;
                break;
            }
        }

        if resolved.is_empty() {
            if pf.function.is_some() || pf.file.is_some() {
                any_symbolized = true;
            }
            out_frames.push(StackFrame {
                index: out_frames.len(),
                pc: pf.pc,
                pc_hex: format_hex_addr(pf.pc),
                sp: pf.sp,
                sp_hex: pf.sp.map(format_hex_addr),
                function: pf.function.clone(),
                file: pf.file.clone(),
                line: pf.line,
                symbol_offset: pf.symbol_offset,
                inlined: false,
                raw: pf.raw.clone(),
            });
        } else {
            for entry in resolved {
                let func = entry.function.or_else(|| pf.function.clone());
                let file = entry.file.or_else(|| pf.file.clone());
                let line = entry.line.or(pf.line);
                if func.is_some() || file.is_some() {
                    any_symbolized = true;
                }
                out_frames.push(StackFrame {
                    index: out_frames.len(),
                    pc: pf.pc,
                    pc_hex: format_hex_addr(pf.pc),
                    sp: if entry.inlined { None } else { pf.sp },
                    sp_hex: if entry.inlined {
                        None
                    } else {
                        pf.sp.map(format_hex_addr)
                    },
                    function: func,
                    file,
                    line,
                    symbol_offset: entry.symbol_offset.or(pf.symbol_offset),
                    inlined: entry.inlined,
                    raw: if entry.inlined { None } else { pf.raw.clone() },
                });
            }
        }
    }

    Ok((out_frames, any_symbolized))
}

fn format_crash_report(report: &CrashReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== CRASH REPORT ===");
    let _ = writeln!(out, "Reason: {}", report.reason);

    let mut meta = Vec::new();
    if let Some(code) = report.exit_code {
        meta.push(format!("Exit code: {code}"));
    }
    meta.push(format!(
        "Sim time: {:.3} s",
        report.detected_at_sim_time_ns as f64 / 1_000_000_000.0
    ));
    if let Some(ref elf) = report.elf_path {
        meta.push(format!("ELF: {elf}"));
    }
    let _ = writeln!(out, "{}", meta.join(" | "));

    if report.pc.is_some() || report.excvaddr.is_some() {
        let mut parts = Vec::new();
        if let Some(ref pc) = report.pc {
            parts.push(format!("PC: {pc}"));
        }
        if let Some(ref exc) = report.excvaddr {
            parts.push(format!("EXCVADDR: {exc}"));
        }
        let _ = writeln!(out, "{}", parts.join("  "));
    }

    if !report.frames.is_empty() {
        let _ = writeln!(out, "Stack trace:");
        for frame in &report.frames {
            let _ = write!(out, "  #{:<2} {}", frame.index, frame.pc_hex);
            if let Some(ref func) = frame.function {
                let _ = write!(out, " in {func}");
                if let Some(off) = frame.symbol_offset
                    && off > 0
                {
                    let _ = write!(out, "+0x{off:x}");
                }
            } else {
                let _ = write!(out, " in <unknown>");
            }
            if let Some(ref file) = frame.file {
                match frame.line {
                    Some(line) => {
                        let _ = write!(out, " ({file}:{line})");
                    }
                    None => {
                        let _ = write!(out, " ({file})");
                    }
                }
            }
            if frame.inlined {
                let _ = write!(out, " [inlined]");
            }
            if let Some(ref sp_hex) = frame.sp_hex {
                let _ = write!(out, " [sp={sp_hex}]");
            }
            let _ = writeln!(out);
        }
    }

    if !report.registers.is_empty() {
        let _ = writeln!(out, "Registers:");
        let entries: Vec<(&String, &String)> = report.registers.iter().collect();
        for chunk in entries.chunks(4) {
            let _ = write!(out, " ");
            for (k, v) in chunk {
                let _ = write!(out, " {k}={v}");
            }
            let _ = writeln!(out);
        }
    }

    if report.frames.is_empty() {
        if !report.stderr_tail.is_empty() {
            let _ = writeln!(out, "Recent stderr:");
            let start = report.stderr_tail.len().saturating_sub(10);
            for line in &report.stderr_tail[start..] {
                let _ = writeln!(out, "  {line}");
            }
        }
        if !report.uart_tail.is_empty() {
            let _ = writeln!(out, "Recent UART:");
            let start = report.uart_tail.len().saturating_sub(10);
            for line in &report.uart_tail[start..] {
                let _ = writeln!(out, "  {line}");
            }
        }
    }

    if let Some(ref hint) = report.hint {
        let _ = writeln!(out, "Hint: {hint}");
    }

    out.trim_end().to_string()
}
