#!/usr/bin/env python3
"""Bidirectional end-to-end REPL test driver for microemu-testfw.

Supports both emulated boards (spawning `microemu run` with `--uart-tcp` and
exercising `/api/state`, `/api/frame.png`, `/api/screenshot`, `/api/command`)
and real ESP32-S3 hardware over serial (`--serial /dev/ttyUSB0`).

Dependencies: Python 3.11+ stdlib + Pillow (`PIL`). Optional `pyserial` for
`--serial` mode.
"""

from __future__ import annotations

import argparse
import base64
import dataclasses
import hashlib
import io
import json
import math
import socket
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

from PIL import Image

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BOARDS_DIR = REPO_ROOT / "boards"
DEFAULT_FIRMWARE = (
    REPO_ROOT / "firmware" / "microemu-testfw" / "target" / "microemu-testfw-merged.bin"
)
DEFAULT_MICROEMU_BIN = REPO_ROOT / "target" / "debug" / "microemu"
ALL_BOARDS = [
    "m5-stopwatch",
    "m5-papermono",
    "m5-papercolor",
    "m5-stackchan",
    "m5-papers3",
    "eegoread-a4",
    "seeed-sticky",
]

# Expected bar colors (RGB) matching firmware display.rs BAR_COLORS.
BAR_COLORS = [
    (255, 255, 255),  # White
    (255, 255, 0),    # Yellow
    (0, 255, 255),    # Cyan
    (0, 255, 0),      # Green
    (255, 0, 255),    # Magenta
    (255, 0, 0),      # Red
    (0, 0, 255),      # Blue
    (0, 0, 0),        # Black
]


# ---------------------------------------------------------------------------
# Pure-Python FAT32 SD card image builder (MBR + FAT32 + 8.3 root entries)
# ---------------------------------------------------------------------------


def _encode_sfn(name: str) -> bytes:
    if "." in name:
        base, ext = name.rsplit(".", 1)
    else:
        base, ext = name, ""
    b = base.upper().encode("ascii")[:8].ljust(8, b" ")
    e = ext.upper().encode("ascii")[:3].ljust(3, b" ")
    return b + e


def create_fat32_image(
    path: Path,
    files: dict[str, bytes] | None = None,
    volume_label: str = "MICROEMU",
) -> Path:
    """Create a compact MBR-partitioned FAT32 image (~35 MiB, >= 65,525 clusters).

    Compatible with `fsck.vfat -n -S -U`, ESP-IDF FatFs, and `microemu-testfw`'s
    minimal SPI FAT32 driver.
    """
    if files is None:
        files = {"HELLO.TXT": b"hello microemu fat32\n"}

    sector_size = 512
    part_lba = 2048
    reserved_sectors = 32
    num_fats = 2
    sec_per_clus = 1
    fat_sz32 = 528  # 528 * 128 = 67,584 FAT entries
    # Ensure data clusters >= 65,525 (FAT32 spec minimum) and <= fat_sz32*128 - 2.
    data_clusters = 66_864
    part_sectors = reserved_sectors + num_fats * fat_sz32 + data_clusters * sec_per_clus
    total_sectors = part_lba + part_sectors
    root_clus = 2

    with open(path, "wb") as f:
        f.truncate(total_sectors * sector_size)

        # MBR (LBA 0)
        mbr = bytearray(sector_size)
        part_off = 446
        mbr[part_off + 0] = 0x00  # non-bootable
        mbr[part_off + 1 : part_off + 4] = b"\x20\x21\x00"  # CHS start
        mbr[part_off + 4] = 0x0C  # FAT32 LBA
        mbr[part_off + 5 : part_off + 8] = b"\xFE\xFF\xFF"  # CHS end
        struct.pack_into("<II", mbr, part_off + 8, part_lba, part_sectors)
        mbr[510:512] = b"\x55\xAA"
        f.seek(0)
        f.write(mbr)

        # FAT32 VBR (part_lba)
        vbr = bytearray(sector_size)
        vbr[0:3] = b"\xEB\x58\x90"
        vbr[3:11] = b"MSDOS5.0"
        struct.pack_into("<H", vbr, 11, sector_size)
        vbr[13] = sec_per_clus
        struct.pack_into("<H", vbr, 14, reserved_sectors)
        vbr[16] = num_fats
        struct.pack_into("<H", vbr, 17, 0)  # root_ent_cnt = 0 for FAT32
        struct.pack_into("<H", vbr, 19, 0)  # tot_sec16 = 0
        vbr[21] = 0xF8  # fixed disk media descriptor
        struct.pack_into("<H", vbr, 22, 0)  # fat_sz16 = 0
        struct.pack_into("<H", vbr, 24, 63)  # sec_per_trk
        struct.pack_into("<H", vbr, 26, 255)  # num_heads
        struct.pack_into("<I", vbr, 28, part_lba)  # hidden sectors
        struct.pack_into("<I", vbr, 32, part_sectors)
        struct.pack_into("<I", vbr, 36, fat_sz32)
        struct.pack_into("<H", vbr, 40, 0)  # ext_flags
        struct.pack_into("<H", vbr, 42, 0)  # fs_ver
        struct.pack_into("<I", vbr, 44, root_clus)
        struct.pack_into("<H", vbr, 48, 1)  # fs_info sector
        struct.pack_into("<H", vbr, 50, 6)  # backup boot sector
        vbr[64] = 0x80  # drv_num
        vbr[66] = 0x29  # boot_sig
        struct.pack_into("<I", vbr, 67, 0x20261223)  # vol_id
        vbr[71:82] = volume_label.upper().encode("ascii")[:11].ljust(11, b" ")
        vbr[82:90] = b"FAT32   "
        vbr[510:512] = b"\x55\xAA"

        # Allocate clusters for files (root dir is cluster 2, files start at 3).
        fat_entries: dict[int, int] = {
            0: 0x0FFF_FFF8,
            1: 0x0FFF_FFFF,
            root_clus: 0x0FFF_FFFF,
        }
        root_dir = bytearray(sector_size * sec_per_clus)
        dir_slot = 0

        # Volume label entry
        root_dir[0:11] = volume_label.upper().encode("ascii")[:11].ljust(11, b" ")
        root_dir[11] = 0x08  # ATTR_VOLUME_ID
        dir_slot += 1

        next_clus = 3
        data_lba = part_lba + reserved_sectors + num_fats * fat_sz32

        for name, content in files.items():
            clus_count = max(1, (len(content) + sector_size - 1) // sector_size)
            start_clus = next_clus
            for i in range(clus_count):
                c = start_clus + i
                fat_entries[c] = 0x0FFF_FFFF if i == clus_count - 1 else c + 1
                chunk = content[i * sector_size : (i + 1) * sector_size]
                sec = bytearray(sector_size)
                sec[: len(chunk)] = chunk
                lba = data_lba + (c - 2) * sec_per_clus
                f.seek(lba * sector_size)
                f.write(sec)
            next_clus += clus_count

            ent_off = dir_slot * 32
            root_dir[ent_off : ent_off + 11] = _encode_sfn(name)
            root_dir[ent_off + 11] = 0x20  # ATTR_ARCHIVE
            struct.pack_into("<H", root_dir, ent_off + 20, (start_clus >> 16) & 0xFFFF)
            struct.pack_into("<H", root_dir, ent_off + 26, start_clus & 0xFFFF)
            struct.pack_into("<I", root_dir, ent_off + 28, len(content))
            dir_slot += 1

        used_clusters = next_clus - 2
        free_clusters = data_clusters - used_clusters

        # FSInfo sector (part_lba + 1)
        fsinfo = bytearray(sector_size)
        struct.pack_into("<I", fsinfo, 0, 0x4161_5252)
        struct.pack_into("<I", fsinfo, 484, 0x6141_7272)
        struct.pack_into("<I", fsinfo, 488, free_clusters)
        struct.pack_into("<I", fsinfo, 492, next_clus)
        struct.pack_into("<I", fsinfo, 508, 0xAA55_0000)

        # Write primary & backup VBR/FSInfo
        f.seek(part_lba * sector_size)
        f.write(vbr)
        f.seek((part_lba + 1) * sector_size)
        f.write(fsinfo)
        f.seek((part_lba + 6) * sector_size)
        f.write(vbr)
        f.seek((part_lba + 7) * sector_size)
        f.write(fsinfo)

        # Write first sector of both FAT copies (remaining sectors are zeroed)
        fat0 = bytearray(sector_size)
        for idx, val in fat_entries.items():
            if idx < 128:
                struct.pack_into("<I", fat0, idx * 4, val)
        for fat_idx in range(num_fats):
            fat_lba = part_lba + reserved_sectors + fat_idx * fat_sz32
            f.seek(fat_lba * sector_size)
            f.write(fat0)

        # Write root directory cluster (cluster 2)
        f.seek(data_lba * sector_size)
        f.write(root_dir)

    return path


# ---------------------------------------------------------------------------
# Audio helpers (WAV parsing, RMS, Goertzel + zero-crossing frequency)
# ---------------------------------------------------------------------------


def parse_wav(wav_bytes: bytes) -> tuple[dict[str, int], list[int]]:
    if len(wav_bytes) < 44:
        raise AssertionError(f"WAV too short: {len(wav_bytes)} bytes")
    if wav_bytes[0:4] != b"RIFF" or wav_bytes[8:12] != b"WAVE":
        raise AssertionError("invalid RIFF/WAVE header")
    riff_size = struct.unpack_from("<I", wav_bytes, 4)[0]
    if riff_size + 8 != len(wav_bytes):
        raise AssertionError(
            f"RIFF size mismatch: header says {riff_size + 8}, got {len(wav_bytes)}"
        )
    if wav_bytes[12:16] != b"fmt ":
        raise AssertionError("missing fmt chunk")
    fmt_size = struct.unpack_from("<I", wav_bytes, 16)[0]
    audio_fmt, channels, sample_rate, byte_rate, block_align, bits = struct.unpack_from(
        "<HHIIHH", wav_bytes, 20
    )
    data_off = 20 + fmt_size
    if wav_bytes[data_off : data_off + 4] != b"data":
        raise AssertionError("missing data chunk")
    data_size = struct.unpack_from("<I", wav_bytes, data_off + 4)[0]
    pcm = wav_bytes[data_off + 8 : data_off + 8 + data_size]
    if len(pcm) != data_size:
        raise AssertionError("truncated PCM data")
    n_samples = data_size // 2
    samples = list(struct.unpack(f"<{n_samples}h", pcm)) if bits == 16 else []
    info = {
        "audio_format": audio_fmt,
        "channels": channels,
        "sample_rate": sample_rate,
        "byte_rate": byte_rate,
        "block_align": block_align,
        "bits": bits,
        "data_bytes": data_size,
        "sample_count": n_samples,
    }
    return info, samples


def compute_rms(samples: list[int]) -> float:
    if not samples:
        return 0.0
    return math.sqrt(sum(s * s for s in samples) / len(samples))


def estimate_freq_zero_crossing(samples: list[int], sample_rate: int) -> float:
    if len(samples) < 4:
        return 0.0
    crossings = 0
    for i in range(1, len(samples)):
        if samples[i - 1] < 0 <= samples[i]:
            crossings += 1
    duration_s = len(samples) / float(sample_rate)
    return crossings / duration_s if duration_s > 0 else 0.0


def goertzel_power(samples: list[int], sample_rate: int, target_hz: float) -> float:
    n = len(samples)
    if n == 0:
        return 0.0
    omega = 2.0 * math.pi * target_hz / sample_rate
    coeff = 2.0 * math.cos(omega)
    s_prev = 0.0
    s_prev2 = 0.0
    for x in samples:
        s = x + coeff * s_prev - s_prev2
        s_prev2 = s_prev
        s_prev = s
    return s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2


def estimate_dominant_freq(samples: list[int], sample_rate: int, hint_hz: float | None = None) -> float:
    zc = estimate_freq_zero_crossing(samples, sample_rate)
    center = zc if (hint_hz is None and zc > 0) else (hint_hz or 440.0)
    lo = max(20.0, center - 100.0)
    hi = min(sample_rate / 2.0 - 1.0, center + 100.0)
    best_f = zc
    best_p = -1.0
    f = lo
    while f <= hi:
        p = goertzel_power(samples, sample_rate, f)
        if p > best_p:
            best_p = p
            best_f = f
        f += 2.0
    return best_f


# ---------------------------------------------------------------------------
# Framed REPL Clients (TCP & Serial)
# ---------------------------------------------------------------------------


@dataclasses.dataclass
class ReplResponse:
    ok: bool
    data: dict[str, Any]
    chunks: bytes
    error: str | None
    debug_lines: list[str]
    raw_line: str


class BaseReplClient:
    """Framed line-oriented client for microemu-testfw UART0 REPL."""

    def __init__(self, default_timeout: float = 15.0) -> None:
        self.default_timeout = default_timeout
        self.ready_data: dict[str, Any] | None = None
        self.debug_lines: list[str] = []
        self._buf = bytearray()

    def _read_some(self, timeout: float) -> bytes:
        raise NotImplementedError

    def _write_all(self, data: bytes) -> None:
        raise NotImplementedError

    def close(self) -> None:
        raise NotImplementedError

    def _readline(self, deadline: float) -> str:
        while True:
            nl = self._buf.find(b"\n")
            if nl != -1:
                raw = bytes(self._buf[:nl])
                del self._buf[: nl + 1]
                return raw.decode("utf-8", errors="replace").strip("\r")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("timed out waiting for REPL line")
            chunk = self._read_some(remaining)
            if not chunk:
                raise EOFError("REPL stream closed unexpectedly")
            self._buf.extend(chunk)

    def wait_ready(self, timeout: float = 10.0, send_ping_fallback: bool = True) -> dict[str, Any]:
        deadline = time.monotonic() + min(timeout, 2.0 if send_ping_fallback else timeout)
        try:
            while True:
                line = self._readline(deadline)
                if line.startswith("@READY "):
                    self.ready_data = json.loads(line[7:])
                    return self.ready_data
                if line:
                    self.debug_lines.append(line)
        except TimeoutError:
            if not send_ping_fallback:
                raise
        # If @READY was emitted before TCP connect, verify liveness via ping.
        resp = self.send("ping", timeout=timeout)
        if not resp.ok:
            raise RuntimeError(f"REPL ping failed waiting for ready: {resp.error}")
        self.ready_data = resp.data
        return resp.data

    def send(self, cmd: str, timeout: float | None = None) -> ReplResponse:
        to = self.default_timeout if timeout is None else timeout
        deadline = time.monotonic() + to
        self._write_all((cmd.rstrip("\r\n") + "\n").encode("utf-8"))

        chunks: dict[int, bytes] = {}
        debug: list[str] = []
        while True:
            line = self._readline(deadline)
            if not line:
                continue
            if line.startswith("@READY "):
                try:
                    self.ready_data = json.loads(line[7:])
                except json.JSONDecodeError:
                    pass
                debug.append(line)
            elif line.startswith("@CHUNK "):
                parts = line.split(" ", 2)
                if len(parts) == 3:
                    seq = int(parts[1])
                    chunks[seq] = base64.b64decode(parts[2])
                else:
                    debug.append(line)
            elif line.startswith("@OK "):
                payload = json.loads(line[4:])
                ordered = b"".join(chunks[k] for k in sorted(chunks))
                return ReplResponse(
                    ok=True,
                    data=payload,
                    chunks=ordered,
                    error=None,
                    debug_lines=debug,
                    raw_line=line,
                )
            elif line.startswith("@ERR "):
                payload = json.loads(line[5:])
                ordered = b"".join(chunks[k] for k in sorted(chunks))
                return ReplResponse(
                    ok=False,
                    data=payload,
                    chunks=ordered,
                    error=payload.get("error", line[5:]),
                    debug_lines=debug,
                    raw_line=line,
                )
            else:
                self.debug_lines.append(line)
                debug.append(line)

    def require_ok(self, cmd: str, timeout: float | None = None) -> dict[str, Any]:
        resp = self.send(cmd, timeout=timeout)
        if not resp.ok:
            raise AssertionError(f"command {cmd!r} failed: {resp.error}")
        return resp.data

    def dump_image(self, scale: int = 1, timeout: float = 60.0) -> tuple[dict[str, Any], Image.Image]:
        cmd = "display dump" if scale <= 1 else f"display dump {scale}"
        resp = self.send(cmd, timeout=timeout)
        if not resp.ok:
            raise AssertionError(f"{cmd!r} failed: {resp.error}")
        meta = resp.data
        w = int(meta["width"])
        h = int(meta["height"])
        expected = w * h * 3
        if len(resp.chunks) != expected:
            raise AssertionError(
                f"display dump byte count mismatch: expected {expected}, got {len(resp.chunks)}"
            )
        actual_sha = hashlib.sha256(resp.chunks).hexdigest()
        if actual_sha != meta.get("sha256"):
            raise AssertionError(
                f"display dump sha256 mismatch: meta={meta.get('sha256')} actual={actual_sha}"
            )
        img = Image.frombytes("RGB", (w, h), resp.chunks)
        return meta, img

    def dump_camera(self, timeout: float = 60.0) -> tuple[dict[str, Any], Image.Image]:
        resp = self.send("camera dump", timeout=timeout)
        if not resp.ok:
            raise AssertionError(f"'camera dump' failed: {resp.error}")
        meta = resp.data
        w = int(meta["width"])
        h = int(meta["height"])
        expected = w * h * 3
        if len(resp.chunks) != expected:
            raise AssertionError(
                f"camera dump byte count mismatch: expected {expected}, got {len(resp.chunks)}"
            )
        actual_sha = hashlib.sha256(resp.chunks).hexdigest()
        if actual_sha != meta.get("sha256"):
            raise AssertionError(
                f"camera dump sha256 mismatch: meta={meta.get('sha256')} actual={actual_sha}"
            )
        img = Image.frombytes("RGB", (w, h), resp.chunks)
        return meta, img

    def dump_audio(
        self, direction: str, timeout: float = 30.0
    ) -> tuple[dict[str, Any], bytes, list[int]]:
        cmd = f"audio dump {direction}"
        resp = self.send(cmd, timeout=timeout)
        if not resp.ok:
            raise AssertionError(f"{cmd!r} failed: {resp.error}")
        meta = resp.data
        wav_bytes = resp.chunks
        wav_info, samples = parse_wav(wav_bytes)
        if wav_info["sample_rate"] != int(meta["sample_rate"]):
            raise AssertionError("WAV sample rate mismatch vs metadata")
        if wav_info["sample_count"] != int(meta["samples"]):
            raise AssertionError("WAV sample count mismatch vs metadata")
        meta = dict(meta)
        meta["wav"] = wav_info
        return meta, wav_bytes, samples


class TcpReplClient(BaseReplClient):
    """Connects to `esp-emu --uart-tcp`."""

    def __init__(self, host: str, port: int, default_timeout: float = 15.0) -> None:
        super().__init__(default_timeout=default_timeout)
        self.host = host
        self.port = port
        self.sock = socket.create_connection((host, port), timeout=5.0)

    def _read_some(self, timeout: float) -> bytes:
        self.sock.settimeout(timeout)
        return self.sock.recv(4096)

    def _write_all(self, data: bytes) -> None:
        self.sock.settimeout(self.default_timeout)
        self.sock.sendall(data)

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


class SerialReplClient(BaseReplClient):
    """Connects to real ESP32-S3 hardware via pyserial."""

    def __init__(self, port: str, baud: int = 115200, default_timeout: float = 15.0) -> None:
        super().__init__(default_timeout=default_timeout)
        try:
            import serial  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RuntimeError(
                "pyserial is required for --serial mode (pip install pyserial)"
            ) from exc
        self.ser = serial.Serial(port, baudrate=baud, timeout=0.2)

    def _read_some(self, timeout: float) -> bytes:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.ser.timeout = min(0.25, max(0.05, deadline - time.monotonic()))
            data = self.ser.read(4096)
            if data:
                return data
        raise TimeoutError("timed out reading from serial port")

    def _write_all(self, data: bytes) -> None:
        self.ser.write(data)
        self.ser.flush()

    def close(self) -> None:
        try:
            self.ser.close()
        except Exception:
            pass


# ---------------------------------------------------------------------------
# Microemu process + HTTP REST harness
# ---------------------------------------------------------------------------


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class MicroemuRunner:
    """Manages an ephemeral `microemu run` subprocess with REST & UART-TCP access."""

    def __init__(
        self,
        board_id: str,
        firmware: Path,
        microemu_bin: Path = DEFAULT_MICROEMU_BIN,
        boards_dir: Path = DEFAULT_BOARDS_DIR,
        sd_image: Path | None = None,
        extra_args: list[str] | None = None,
    ) -> None:
        self.board_id = board_id
        self.firmware = firmware
        self.microemu_bin = microemu_bin
        self.boards_dir = boards_dir
        self.sd_image = sd_image
        self.extra_args = extra_args or []
        self.cosim_port = _free_port()
        self.control_port = _free_port()
        self.ui_port = _free_port()
        self.uart_port = _free_port()
        self.base_url = f"http://127.0.0.1:{self.ui_port}"
        self.proc: subprocess.Popen[str] | None = None
        self._tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self._log_path: Path | None = None
        self._log_file: Any = None
        self.repl: TcpReplClient | None = None

    def start(self, timeout: float = 20.0) -> TcpReplClient:
        self._tmpdir = tempfile.TemporaryDirectory(prefix=f"microemu-repl-{self.board_id}-")
        self._log_path = Path(self._tmpdir.name) / "microemu.log"
        self._log_file = open(self._log_path, "w", encoding="utf-8")

        cmd = [
            str(self.microemu_bin),
            "run",
            "--board",
            self.board_id,
            "--boards-dir",
            str(self.boards_dir),
            "--firmware",
            str(self.firmware),
            "--cosim-tcp",
            f"127.0.0.1:{self.cosim_port}",
            "--control-tcp",
            f"127.0.0.1:{self.control_port}",
            "--ui",
            f"127.0.0.1:{self.ui_port}",
        ]
        if self.sd_image is not None:
            cmd.extend(["--sd", str(self.sd_image)])
        cmd.extend(["--", "--uart-tcp", f"127.0.0.1:{self.uart_port}", *self.extra_args])

        self.proc = subprocess.Popen(
            cmd,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
            text=True,
        )

        deadline = time.monotonic() + timeout

        # 1. Connect to UART TCP promptly so we don't miss @READY.
        while self.repl is None:
            if self.proc.poll() is not None:
                raise RuntimeError(f"microemu exited early:\n{self.log_tail()}")
            if time.monotonic() >= deadline:
                raise TimeoutError(f"timed out connecting to UART TCP:\n{self.log_tail()}")
            try:
                self.repl = TcpReplClient("127.0.0.1", self.uart_port)
            except OSError:
                time.sleep(0.05)

        # 2. Wait for GET /api/state to report all registered cosim peripherals.
        board_cfg = load_board_toml(self.boards_dir / f"{self.board_id}.toml")
        expected_periphs = len(board_cfg.get("peripherals", []))
        while True:
            if self.proc.poll() is not None:
                raise RuntimeError(f"microemu exited early:\n{self.log_tail()}")
            if time.monotonic() >= deadline:
                raise TimeoutError(f"timed out waiting for /api/state:\n{self.log_tail()}")
            try:
                st = self.get_state(timeout=1.0)
                if len(st.get("peripherals", [])) >= expected_periphs and expected_periphs > 0:
                    break
            except Exception:
                pass
            time.sleep(0.05)

        # 3. Wait for @READY (or ping fallback if @READY preceded connect).
        self.repl.wait_ready(timeout=max(2.0, deadline - time.monotonic()), send_ping_fallback=True)
        return self.repl

    def log_tail(self, lines: int = 30) -> str:
        if self._log_path is None or not self._log_path.exists():
            return ""
        text = self._log_path.read_text(encoding="utf-8", errors="replace")
        return "\n".join(text.splitlines()[-lines:])

    def get_state(self, timeout: float = 5.0) -> dict[str, Any]:
        with urllib.request.urlopen(f"{self.base_url}/api/state", timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def find_peripheral(self, state: dict[str, Any], p_id: str) -> dict[str, Any] | None:
        for p in state.get("peripherals", []):
            if p.get("id") == p_id:
                return p
        return None

    def get_frame_png(self, timeout: float = 5.0) -> tuple[bytes, Image.Image]:
        with urllib.request.urlopen(f"{self.base_url}/api/frame.png", timeout=timeout) as resp:
            data = resp.read()
        return data, Image.open(io.BytesIO(data)).convert("RGB")

    def get_screenshot(
        self,
        *,
        wait_idle: bool = True,
        min_generation: int | None = None,
        timeout_ms: int = 10000,
    ) -> tuple[bytes, Image.Image, dict[str, str]]:
        params: dict[str, str] = {
            "wait_idle": "true" if wait_idle else "false",
            "timeout_ms": str(timeout_ms),
        }
        if min_generation is not None:
            params["min_generation"] = str(min_generation)
        url = f"{self.base_url}/api/screenshot?{urllib.parse.urlencode(params)}"
        with urllib.request.urlopen(url, timeout=timeout_ms / 1000.0 + 5.0) as resp:
            data = resp.read()
            headers = {k.lower(): v for k, v in resp.headers.items()}
        return data, Image.open(io.BytesIO(data)).convert("RGB"), headers

    def send_command(
        self, peripheral_id: str, command: dict[str, Any], timeout: float = 5.0
    ) -> dict[str, Any]:
        body = json.dumps({"peripheral_id": peripheral_id, "command": command}).encode("utf-8")
        req = urllib.request.Request(
            f"{self.base_url}/api/command",
            data=body,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            res = json.loads(resp.read().decode("utf-8"))
        if not res.get("ok"):
            raise AssertionError(f"/api/command failed for {peripheral_id}: {res}")
        return res

    def stop(self) -> None:
        if self.repl is not None:
            self.repl.close()
            self.repl = None
        if self.proc is not None:
            if self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=4)
            self.proc = None
        if self._log_file is not None:
            self._log_file.close()
            self._log_file = None
        if self._tmpdir is not None:
            self._tmpdir.cleanup()
            self._tmpdir = None

    def __enter__(self) -> "MicroemuRunner":
        self.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self.stop()


# ---------------------------------------------------------------------------
# Board TOML helpers
# ---------------------------------------------------------------------------


def load_board_toml(path: Path) -> dict[str, Any]:
    with open(path, "rb") as f:
        return tomllib.load(f)


def board_i2c_map(cfg: dict[str, Any]) -> dict[int, list[int]]:
    """Return {bus_index_matching_firmware: [sorted expected I2C addresses]}."""
    i2c_buses = cfg.get("buses", {}).get("i2c", {})
    bus_names = list(i2c_buses.keys())
    if len(bus_names) == 1:
        name_to_idx = {bus_names[0]: 0}
    else:
        name_to_idx = {name: i for i, name in enumerate(bus_names)}

    expected: dict[int, set[int]] = {idx: set() for idx in name_to_idx.values()}
    for p in cfg.get("peripherals", []):
        bus_name = p.get("i2c_bus")
        addr = p.get("address")
        if bus_name in name_to_idx and isinstance(addr, int):
            expected[name_to_idx[bus_name]].add(addr)
    return {idx: sorted(addrs) for idx, addrs in expected.items()}


def has_spi_sd(cfg: dict[str, Any]) -> bool:
    return any(s.get("kind") == "sd-spi" for s in cfg.get("storage", []))


def has_sdmmc(cfg: dict[str, Any]) -> bool:
    return any(s.get("kind") == "sdmmc" for s in cfg.get("storage", []))


def find_periph_by_types(cfg: dict[str, Any], types: tuple[str, ...]) -> dict[str, Any] | None:
    for p in cfg.get("peripherals", []):
        if p.get("type") in types:
            return p
    return None


def find_all_periphs_by_types(cfg: dict[str, Any], types: tuple[str, ...]) -> list[dict[str, Any]]:
    return [p for p in cfg.get("peripherals", []) if p.get("type") in types]


# ---------------------------------------------------------------------------
# Image differential checks
# ---------------------------------------------------------------------------


def _color_dist(a: tuple[int, int, int], b: tuple[int, int, int]) -> float:
    return math.sqrt((a[0] - b[0]) ** 2 + (a[1] - b[1]) ** 2 + (a[2] - b[2]) ** 2)


def _luma(rgb: tuple[int, int, int]) -> float:
    return 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2]


def sample_bar_centers(
    img: Image.Image, *, y_frac: float = 0.5, x_pad_frac: float = 0.0
) -> list[tuple[int, int, int]]:
    w, h = img.size
    y = min(max(0, int(h * y_frac)), h - 1)
    x0 = w * x_pad_frac
    span = w * (1.0 - 2.0 * x_pad_frac)
    samples = []
    for i in range(8):
        x = min(max(0, int(x0 + (i + 0.5) * span / 8.0)), w - 1)
        px = img.getpixel((x, y))
        samples.append((int(px[0]), int(px[1]), int(px[2])))
    return samples


def verify_bars_image(
    img: Image.Image,
    display_type: str,
    label: str,
    *,
    y_frac: float = 0.5,
    x_pad_frac: float = 0.0,
) -> str:
    samples = sample_bar_centers(img, y_frac=y_frac, x_pad_frac=x_pad_frac)
    lumas = [_luma(s) for s in samples]
    spread = max(lumas) - min(lumas)
    if spread < 50.0:
        raise AssertionError(
            f"{label} ({display_type}) appears nearly uniform (luma spread={spread:.1f}, bars={samples})"
        )
    if display_type in ("co5300", "ili9342c"):
        dists = [_color_dist(samples[i], BAR_COLORS[i]) for i in range(8)]
        max_d = max(dists)
        if max_d > 45.0:
            raise AssertionError(
                f"{label} ({display_type}) color mismatch: max_dist={max_d:.1f}, got={samples}"
            )
        return f"color bars match (max_dist={max_d:.1f})"
    if display_type == "ed2208":
        uniq = len({(r // 32, g // 32, b // 32) for r, g, b in samples})
        if uniq < 5:
            raise AssertionError(
                f"{label} (ed2208) expected >=5 distinct bar colors, got {uniq}: {samples}"
            )
        return f"spectra6 bars distinct ({uniq} colors, luma_spread={spread:.1f})"
    if lumas[0] <= lumas[7] + 40.0:
        raise AssertionError(
            f"{label} ({display_type}) bar 0 not brighter than bar 7: luma0={lumas[0]:.1f} luma7={lumas[7]:.1f}"
        )
    return f"grayscale bars match (luma0={lumas[0]:.1f}, luma7={lumas[7]:.1f}, spread={spread:.1f})"


def _region_dark_bright_stats(
    img: Image.Image, x0f: float, y0f: float, x1f: float, y1f: float
) -> tuple[float, float, float]:
    w, h = img.size
    x0 = max(0, int(w * x0f))
    y0 = max(0, int(h * y0f))
    x1 = min(w, int(w * x1f))
    y1 = min(h, int(h * y1f))
    total = 0
    dark = 0
    bright = 0
    luma_sum = 0.0
    rgb = img.convert("RGB")
    px = rgb.load()
    for y in range(y0, y1):
        for x in range(x0, x1):
            r, g, b = px[x, y]
            l = 0.299 * r + 0.587 * g + 0.114 * b
            luma_sum += l
            if l < 80.0:
                dark += 1
            elif l > 190.0:
                bright += 1
            total += 1
    if total == 0:
        return (0.0, 0.0, 0.0)
    return (dark / total, bright / total, luma_sum / total)


def verify_testcard_image(
    img: Image.Image, display_type: str, label: str, *, is_round: bool = False
) -> tuple[str, float]:
    x_pad = (70.0 / 468.0) if is_round else 0.015
    bar_msg = verify_bars_image(
        img, display_type, label, y_frac=0.25, x_pad_frac=x_pad
    )
    # Central banner text density check (white background + crisp dark bitmap text)
    dark_f, bright_f, mean_luma = _region_dark_bright_stats(img, 0.14, 0.40, 0.86, 0.68)
    if bright_f < 0.50 or mean_luma < 150.0:
        raise AssertionError(
            f"{label} ({display_type}) banner background not bright: "
            f"bright={bright_f:.3f} mean_luma={mean_luma:.1f}"
        )
    if dark_f < 0.02 or dark_f > 0.45:
        raise AssertionError(
            f"{label} ({display_type}) banner text density out of range: "
            f"dark={dark_f:.3f} (expected 0.02..0.45)"
        )
    # Lower 4-level gray ramp sanity check (darkest left < brightest right)
    w, h = img.size
    lo_pad = (76.0 / 468.0) if is_round else 0.015
    ry = min(max(0, int(h * 0.76)), h - 1)
    lx0 = int(w * (lo_pad + (1.0 - 2.0 * lo_pad) * 0.125))
    lx3 = int(w * (lo_pad + (1.0 - 2.0 * lo_pad) * 0.875))
    l_dark = _luma(img.getpixel((min(max(0, lx0), w - 1), ry))[:3])
    l_bright = _luma(img.getpixel((min(max(0, lx3), w - 1), ry))[:3])
    if l_bright <= l_dark + 100.0:
        raise AssertionError(
            f"{label} ({display_type}) gray ramp check failed: dark={l_dark:.1f} bright={l_bright:.1f}"
        )
    return (f"{bar_msg}, banner_dark={dark_f:.1%}, ramp={l_dark:.0f}->{l_bright:.0f}", dark_f)


def verify_text_image(
    img: Image.Image, display_type: str, label: str, *, is_round: bool = False
) -> str:
    x0, x1 = (0.18, 0.82) if is_round else (0.06, 0.94)
    y0, y1 = (0.20, 0.80) if is_round else (0.18, 0.92)
    dark_f, bright_f, mean_luma = _region_dark_bright_stats(img, x0, y0, x1, y1)
    if bright_f < 0.55 or mean_luma < 170.0:
        raise AssertionError(
            f"{label} ({display_type}) text screen background not bright: "
            f"bright={bright_f:.3f} mean_luma={mean_luma:.1f}"
        )
    if dark_f < 0.005 or dark_f > 0.40:
        raise AssertionError(
            f"{label} ({display_type}) text screen appears blank/inverted: dark={dark_f:.3f}"
        )
    return f"text_dark={dark_f:.1%}, mean_luma={mean_luma:.1f}"


# ---------------------------------------------------------------------------
# Per-board comprehensive test suite
# ---------------------------------------------------------------------------


@dataclasses.dataclass
class CheckResult:
    name: str
    passed: bool
    detail: str
    skipped: bool = False


MAX_UPLOAD_BYTES = 40_000


def poll_state(
    emu: MicroemuRunner,
    predicate,
    *,
    timeout: float = 2.0,
    interval: float = 0.05,
) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    last_state: dict[str, Any] = {}
    while True:
        last_state = emu.get_state()
        if predicate(last_state):
            return last_state
        if time.monotonic() >= deadline:
            return last_state
        time.sleep(interval)


def encode_rgb565_be(img: Image.Image) -> tuple[int, int, bytes]:
    rgb = img.convert("RGB")
    w, h = rgb.size
    out = bytearray(w * h * 2)
    px = rgb.load()
    idx = 0
    for y in range(h):
        for x in range(w):
            r, g, b = px[x, y]
            v = ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | ((b >> 3) & 0x1F)
            out[idx] = (v >> 8) & 0xFF
            out[idx + 1] = v & 0xFF
            idx += 2
    return w, h, bytes(out)


def make_upload_test_image(w: int = 80, h: int = 60) -> Image.Image:
    """Deterministic 4-quadrant RGB image with white center cross and dark 2px border."""
    img = Image.new("RGB", (w, h), (0, 0, 0))
    px = img.load()
    mx, my = w // 2, h // 2
    for y in range(h):
        for x in range(w):
            if x < 2 or y < 2 or x >= w - 2 or y >= h - 2:
                c = (16, 16, 16)
            elif abs(x - mx) <= 2 or abs(y - my) <= 2:
                c = (255, 255, 255)
            elif x < mx and y < my:
                c = (240, 24, 24)  # TL: Red
            elif x >= mx and y < my:
                c = (24, 224, 24)  # TR: Green
            elif x < mx and y >= my:
                c = (24, 64, 240)  # BL: Blue
            else:
                c = (240, 224, 24)  # BR: Yellow
            px[x, y] = c
    return img


def load_custom_upload_image(path: Path, max_bytes: int = MAX_UPLOAD_BYTES) -> Image.Image:
    img = Image.open(path).convert("RGB")
    w, h = img.size
    max_pixels = max_bytes // 2
    if w * h > max_pixels:
        scale = math.sqrt(max_pixels / (w * h))
        nw = max(1, int(w * scale))
        nh = max(1, int(h * scale))
        while nw * nh > max_pixels and (nw > 1 or nh > 1):
            if nw >= nh:
                nw -= 1
            else:
                nh -= 1
        img = img.resize((nw, nh), Image.Resampling.LANCZOS)
    return img


def upload_image_to_fw(
    repl: BaseReplClient, img: Image.Image, *, chunk_bytes: int = 480
) -> dict[str, Any]:
    w, h, raw = encode_rgb565_be(img)
    beg = repl.require_ok(f"display upload begin {w} {h}", timeout=15.0)
    assert int(beg["expected_bytes"]) == len(raw), f"upload begin mismatch: {beg}"
    for off in range(0, len(raw), chunk_bytes):
        b64 = base64.b64encode(raw[off : off + chunk_bytes]).decode("ascii")
        repl.require_ok(f"display upload chunk {b64}", timeout=15.0)
    return repl.require_ok("display upload show", timeout=40.0)


def mean_luma(img: Image.Image) -> float:
    rgb = img.convert("RGB")
    small = rgb.resize((64, 64), Image.Resampling.BILINEAR)
    px = list((small.get_flattened_data() if hasattr(small, 'get_flattened_data') else small.getdata()))
    return sum(_luma(p) for p in px) / max(1, len(px))


def image_luma_std_and_buckets(img: Image.Image) -> tuple[float, int]:
    rgb = img.convert("RGB")
    small = rgb.resize((64, 64), Image.Resampling.BILINEAR)
    px = list((small.get_flattened_data() if hasattr(small, 'get_flattened_data') else small.getdata()))
    lumas = [_luma(p) for p in px]
    mean = sum(lumas) / max(1, len(lumas))
    var = sum((l - mean) ** 2 for l in lumas) / max(1, len(lumas))
    buckets = len({(p[0] // 32, p[1] // 32, p[2] // 32) for p in px})
    return math.sqrt(var), buckets


def distinct_gray_levels(img: Image.Image) -> int:
    rgb = img.convert("RGB")
    small = rgb.resize((96, 96), Image.Resampling.NEAREST)
    return len({int(round(_luma(p) / 16.0)) for p in (small.get_flattened_data() if hasattr(small, 'get_flattened_data') else small.getdata())})


def structural_similarity(img_a: Image.Image, img_b: Image.Image, size: int = 32) -> float:
    """Normalized Pearson correlation of downsampled grayscale frames (-1..1)."""
    a = [_luma(p) for p in (lambda im: im.get_flattened_data() if hasattr(im, "get_flattened_data") else im.getdata())(img_a.convert("RGB").resize((size, size), Image.Resampling.BILINEAR))]
    b = [_luma(p) for p in (lambda im: im.get_flattened_data() if hasattr(im, "get_flattened_data") else im.getdata())(img_b.convert("RGB").resize((size, size), Image.Resampling.BILINEAR))]
    ma = sum(a) / len(a)
    mb = sum(b) / len(b)
    num = sum((x - ma) * (y - mb) for x, y in zip(a, b))
    da = math.sqrt(sum((x - ma) ** 2 for x in a))
    db = math.sqrt(sum((y - mb) ** 2 for y in b))
    if da < 1e-6 or db < 1e-6:
        return 0.0
    return num / (da * db)


def verify_photo_image(img: Image.Image, display_type: str, label: str) -> str:
    std, buckets = image_luma_std_and_buckets(img)
    min_std = 20.0
    min_buckets = 3 if display_type in ("ssd1677", "uc8279c", "ed047tc1") else 5
    if std < min_std:
        raise AssertionError(
            f"{label} ({display_type}) photo luma std too low: {std:.1f} < {min_std:.1f}"
        )
    if buckets < min_buckets:
        raise AssertionError(
            f"{label} ({display_type}) photo too few color buckets: {buckets} < {min_buckets}"
        )
    return f"std={std:.1f} buckets={buckets}"


def verify_uploaded_image(
    img: Image.Image, display_type: str, label: str, *, is_round: bool = False
) -> str:
    w, h = img.size
    rgb = img.convert("RGB")
    ox = 0.30 if is_round else 0.25
    oy = 0.30 if is_round else 0.25
    coords = {
        "TL": (int(w * ox), int(h * oy)),
        "TR": (int(w * (1.0 - ox)), int(h * oy)),
        "BL": (int(w * ox), int(h * (1.0 - oy))),
        "BR": (int(w * (1.0 - ox)), int(h * (1.0 - oy))),
        "CENTER": (w // 2, h // 2),
    }
    samples = {k: rgb.getpixel((min(max(0, x), w - 1), min(max(0, y), h - 1))) for k, (x, y) in coords.items()}
    center_luma = _luma(samples["CENTER"])
    if center_luma < 180.0:
        raise AssertionError(
            f"{label} ({display_type}) center cross not white: CENTER={samples['CENTER']} luma={center_luma:.1f}"
        )
    if display_type in ("co5300", "ili9342c"):
        expected = {
            "TL": (240, 24, 24),
            "TR": (24, 224, 24),
            "BL": (24, 64, 240),
            "BR": (240, 224, 24),
        }
        dists = {k: _color_dist(samples[k], expected[k]) for k in expected}
        max_d = max(dists.values())
        if max_d > 55.0:
            raise AssertionError(
                f"{label} ({display_type}) quadrant color mismatch: samples={samples} dists={dists}"
            )
        return f"4 quadrants + white cross (max_dist={max_d:.1f})"
    if display_type == "ed2208":
        quads = [samples["TL"], samples["TR"], samples["BL"], samples["BR"]]
        uniq = len({(c[0] // 48, c[1] // 48, c[2] // 48) for c in quads})
        if uniq < 3:
            raise AssertionError(
                f"{label} (ed2208) expected >=3 distinct quadrant colors, got {uniq}: {samples}"
            )
        return f"spectra6 quadrants distinct ({uniq}/4) + white cross"
    # Monochrome / Gray4 panels: BR (yellow, bright) & TR (green, mid-bright) brighter than BL (blue, dark)
    quad_lumas = {k: _luma(samples[k]) for k in ("TL", "TR", "BL", "BR")}
    spread = max(quad_lumas.values()) - min(quad_lumas.values())
    if spread < 40.0 and center_luma - min(quad_lumas.values()) < 80.0:
        raise AssertionError(
            f"{label} ({display_type}) uploaded quadrants uniform: {quad_lumas} center={center_luma:.1f}"
        )
    return f"quad_lumas={ {k: round(v) for k, v in quad_lumas.items()} } center={center_luma:.0f}"


def verify_camera_image(img: Image.Image, *, rows_captured: int | None = None) -> str:
    w, h = img.size
    rgb = img.convert("RGB")
    y = (min(rows_captured, h) // 2) if rows_captured and rows_captured > 0 else 0
    samples = [rgb.getpixel((int((i + 0.5) * w / 8), y)) for i in range(8)]
    uniq = len({(r // 40, g // 40, b // 40) for r, g, b in samples})
    lumas = [_luma(s) for s in samples]
    spread = max(lumas) - min(lumas)
    if uniq < 6 or spread < 200.0:
        raise AssertionError(
            f"camera image lacks color bars at y={y} (uniq={uniq}, spread={spread:.1f}, samples={samples})"
        )
    return f"{w}x{h}@y={y} bars={uniq}/8 spread={spread:.1f}"


def run_board_tests(
    board_id: str,
    *,
    firmware: Path,
    microemu_bin: Path,
    boards_dir: Path,
    save_dir: Path | None,
    serial_port: str | None = None,
    baud: int = 115200,
    image_path: Path | None = None,
) -> list[CheckResult]:
    cfg = load_board_toml(boards_dir / f"{board_id}.toml")
    results: list[CheckResult] = []
    emu: MicroemuRunner | None = None
    repl: BaseReplClient | None = None
    sd_tmpdir: tempfile.TemporaryDirectory[str] | None = None

    def check(name: str, fn) -> None:
        try:
            detail = fn()
            if detail is None:
                detail = "ok"
            results.append(CheckResult(name, True, str(detail)))
            print(f"  [PASS] {name}: {detail}")
        except Exception as exc:
            results.append(CheckResult(name, False, str(exc)))
            print(f"  [FAIL] {name}: {exc}")

    try:
        if serial_port:
            repl = SerialReplClient(serial_port, baud=baud)
            repl.wait_ready(timeout=5.0, send_ping_fallback=True)
        else:
            sd_path: Path | None = None
            if has_spi_sd(cfg) or has_sdmmc(cfg):
                sd_tmpdir = tempfile.TemporaryDirectory(prefix=f"microemu-sd-{board_id}-")
                sd_path = create_fat32_image(
                    Path(sd_tmpdir.name) / "sdcard.img",
                    {"HELLO.TXT": b"hello microemu fat32\n"},
                )
            emu = MicroemuRunner(
                board_id=board_id,
                firmware=firmware,
                microemu_bin=microemu_bin,
                boards_dir=boards_dir,
                sd_image=sd_path,
            )
            repl = emu.start()

        assert repl is not None

        # 1. Core REPL, auto-detect, board info, I2C scan
        def t_ping():
            d = repl.require_ok("ping")
            assert d.get("pong") is True
            return f"uptime_ms={d.get('uptime_ms')}"

        def t_board_auto():
            d = repl.require_ok("board auto")
            assert d["id"] == board_id, f"expected {board_id}, got {d['id']}"
            return f"detected={d['id']}"

        def t_board_info():
            d = repl.require_ok("board info")
            assert d["id"] == board_id
            return f"display={d['display']}"

        def t_i2c_scan():
            exp = board_i2c_map(cfg)
            summaries = []
            for bus_idx, addrs in exp.items():
                d = repl.require_ok(f"i2c scan {bus_idx}")
                found = {int(a, 16) for a in d["addrs"]}
                missing = [f"0x{a:02X}" for a in addrs if a not in found]
                assert not missing, f"bus {bus_idx} missing {missing} (found={d['addrs']})"
                summaries.append(f"bus{bus_idx}={len(found)}/{len(addrs)}")
            return ", ".join(summaries) if summaries else "no i2c buses"

        def t_selftest():
            d = repl.require_ok("selftest", timeout=30.0)
            assert d["failed"] == 0, f"selftest failures: {d}"
            return f"passed={d['passed']} failed={d['failed']}"

        check("ping", t_ping)
        check("board_auto", t_board_auto)
        check("board_info", t_board_info)
        check("i2c_scan", t_i2c_scan)
        check("selftest", t_selftest)

        # 2. PMIC / Fuel Gauge / Charger / ADC (bidirectional)
        pmic_cfg = find_periph_by_types(cfg, ("m5pm1", "axp2101", "cw2015", "bq27220"))
        adc_cfg = find_periph_by_types(cfg, ("battery-adc",))
        if pmic_cfg:
            def t_pmic():
                before = repl.require_ok("pmic read")
                if emu is not None:
                    emu.send_command(
                        pmic_cfg["id"],
                        {
                            "cmd": "set_battery",
                            "voltage_mv": 3820,
                            "percent": 62,
                            "charging": True,
                            "vbus_present": True,
                        },
                    )
                    after = repl.require_ok("pmic read")
                    v = after.get("vbat_mv")
                    assert v is not None and abs(v - 3820) <= 60, (
                        f"expected vbat_mv ~3820 after SetBattery, got {after}"
                    )
                    if "percent" in after:
                        assert abs(int(after["percent"]) - 62) <= 2, (
                            f"expected percent ~62, got {after}"
                        )
                    return f"{pmic_cfg['type']} vbat {before.get('vbat_mv')}->{v} mV"
                return f"{pmic_cfg['type']} vbat={before.get('vbat_mv')} mV"

            check("pmic_battery", t_pmic)

            # Deep PMIC / Charger / Fuel Gauge / Power Monitor checks
            charger_cfg = find_periph_by_types(cfg, ("ip2315",))
            mon_cfg = find_periph_by_types(cfg, ("ina226",))
            if pmic_cfg["type"] == "m5pm1":
                def t_m5pm1_wdt():
                    r10 = repl.require_ok("pmic wdt 10")
                    assert int(r10.get("wdt_cnt_s", -1)) == 10, f"expected wdt_cnt_s=10, got {r10}"
                    if emu is not None:
                        st = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, pmic_cfg["id"])) is not None
                            and int(p["state"].get("wdt_cnt_s", -1)) == 10,
                        )
                        p = emu.find_peripheral(st, pmic_cfg["id"])
                        assert p and int(p["state"].get("wdt_cnt_s", -1)) == 10, (
                            f"emu wdt_cnt_s != 10: {p}"
                        )
                    repl.require_ok("pmic wdt feed")
                    r0 = repl.require_ok("pmic wdt 0")
                    assert int(r0.get("wdt_cnt_s", -1)) == 0, f"expected wdt_cnt_s=0, got {r0}"
                    if emu is not None:
                        st0 = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, pmic_cfg["id"])) is not None
                            and int(p["state"].get("wdt_cnt_s", -1)) == 0,
                        )
                        p0 = emu.find_peripheral(st0, pmic_cfg["id"])
                        assert p0 and int(p0["state"].get("wdt_cnt_s", -1)) == 0, (
                            f"emu wdt_cnt_s != 0: {p0}"
                        )
                    return "wdt 10->feed->0 verified"

                check("pmic_wdt", t_m5pm1_wdt)

            if charger_cfg is not None and emu is not None:
                def t_ip2315():
                    emu.send_command(
                        charger_cfg["id"],
                        {"cmd": "set_battery", "voltage_mv": 4000, "percent": 80, "charging": True, "vbus_present": True},
                    )
                    c1 = repl.require_ok("pmic charger")
                    assert c1.get("ip2315", {}).get("charging") is True, (
                        f"expected ip2315 charging=true: {c1}"
                    )
                    emu.send_command(
                        charger_cfg["id"],
                        {"cmd": "set_battery", "voltage_mv": 4000, "percent": 80, "charging": False, "vbus_present": False},
                    )
                    c0 = repl.require_ok("pmic charger")
                    assert c0.get("ip2315", {}).get("charging") is False, (
                        f"expected ip2315 charging=false: {c0}"
                    )
                    return "ip2315 charging true->false verified"

                check("pmic_charger", t_ip2315)

            if pmic_cfg["type"] == "axp2101":
                def t_axp_ina():
                    c = repl.require_ok("pmic charger")
                    if mon_cfg is not None:
                        ina = c.get("ina226", {})
                        assert str(ina.get("mfr_id", "")).upper() == "0X5449", f"bad INA226 mfr_id: {ina}"
                        assert str(ina.get("die_id", "")).upper() == "0X2260", f"bad INA226 die_id: {ina}"
                        assert int(ina.get("power_mw", 0)) > 0, f"expected INA226 power_mw > 0: {ina}"
                    # Rail register round-trip + /api/state check
                    orig_aldo = c.get("axp2101", {}).get("aldo_en", "0x00")
                    rr = repl.require_ok("pmic rail 0x90 0xAA")
                    assert str(rr.get("readback", "")).upper() == "0XAA", f"pmic rail mismatch: {rr}"
                    if emu is not None:
                        st = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, pmic_cfg["id"])) is not None
                            and str(p["state"].get("aldo_en", "")).upper() == "0XAA",
                        )
                        p = emu.find_peripheral(st, pmic_cfg["id"])
                        assert p and str(p["state"].get("aldo_en", "")).upper() == "0XAA", (
                            f"emu axp2101 aldo_en mismatch: {p}"
                        )
                        # Restore original aldo_en
                        repl.require_ok(f"pmic rail 0x90 {orig_aldo}")
                        # Verify VBUS/charging toggle
                        emu.send_command(
                            pmic_cfg["id"],
                            {"cmd": "set_battery", "voltage_mv": 3950, "percent": 75, "charging": True, "vbus_present": True},
                        )
                        c_on = repl.require_ok("pmic charger").get("axp2101", {})
                        assert c_on.get("vbus_present") is True and c_on.get("charging") is True, (
                            f"expected axp2101 vbus+charging true: {c_on}"
                        )
                        emu.send_command(
                            pmic_cfg["id"],
                            {"cmd": "set_battery", "voltage_mv": 3950, "percent": 75, "charging": False, "vbus_present": False},
                        )
                        c_off = repl.require_ok("pmic charger").get("axp2101", {})
                        assert c_off.get("vbus_present") is False and c_off.get("charging") is False, (
                            f"expected axp2101 vbus+charging false: {c_off}"
                        )
                    return "axp2101 rail+vbus/chg + ina226 verified"

                check("pmic_charger", t_axp_ina)

            if pmic_cfg["type"] == "bq27220":
                def t_bqdm():
                    d = repl.require_ok("pmic bqdm")
                    assert d.get("unsealed") is True, f"bqdm unseal failed: {d}"
                    assert d.get("cfg_update_entered") is True, f"bqdm cfg_update failed: {d}"
                    assert int(d.get("dm_1b_val", -1)) == 99, f"bqdm 0x92B2 != 99: {d}"
                    assert int(d.get("dm_2b_val", -1)) == 750, f"bqdm 0x929F != 750: {d}"
                    assert d.get("resealed") is True, f"bqdm reseal failed: {d}"
                    return f"unseal+cfg+1B(99)+2B(750)+reseal ok (std_cap={d.get('std_design_cap_mah')}mAh)"

                check("pmic_bqdm", t_bqdm)

        if adc_cfg:
            def t_adc():
                before = repl.require_ok("adc read")
                if emu is not None:
                    emu.send_command(
                        adc_cfg["id"],
                        {
                            "cmd": "set_battery",
                            "voltage_mv": 3820,
                            "percent": 62,
                            "charging": True,
                            "vbus_present": True,
                        },
                    )
                    after = repl.require_ok("adc read")
                    v = after["battery_mv"]
                    assert abs(v - 3820) <= 150, f"expected adc battery_mv ~3820, got {after}"
                    assert after["charging"] is True, (
                        f"expected chg_stat charging=true (active_high={adc_cfg.get('chg_stat_active_high', True)}): {after}"
                    )
                    emu.send_command(
                        adc_cfg["id"],
                        {
                            "cmd": "set_battery",
                            "voltage_mv": 3820,
                            "percent": 62,
                            "charging": False,
                            "vbus_present": False,
                        },
                    )
                    after_off = repl.require_ok("adc read")
                    assert after_off["charging"] is False, (
                        f"expected chg_stat charging=false (active_high={adc_cfg.get('chg_stat_active_high', True)}): {after_off}"
                    )
                    pol = "active-high" if adc_cfg.get("chg_stat_active_high", True) else "active-low"
                    return f"adc vbat {before['battery_mv']}->{v} mV chg_stat({pol}) true->false"
                return f"adc vbat={before['battery_mv']} mV"

            check("battery_adc", t_adc)

        # 3. IO Expanders
        ioes = find_all_periphs_by_types(cfg, ("m5ioe1", "aw9523"))
        if ioes:
            def t_ioe():
                info = repl.require_ok("ioe info")
                assert len(info["expanders"]) >= 1
                repl.require_ok("ioe gpio 1 1")
                detail = f"expanders={len(info['expanders'])}"
                if emu is not None:
                    st = emu.get_state()
                    p = emu.find_peripheral(st, ioes[0]["id"])
                    assert p is not None
                    pstate = p["state"]
                    gpio_out = pstate.get("gpio_out")
                    if gpio_out is None:
                        gpio_out = pstate.get("port0_out")
                    assert gpio_out is not None, f"no gpio_out/port0_out in {ioes[0]['id']} state: {pstate}"
                    val = int(gpio_out, 16) if isinstance(gpio_out, str) else int(gpio_out)
                    assert (val & (1 << 1)) != 0, (
                        f"expected bit 1 set in {ioes[0]['id']} gpio_out={gpio_out}"
                    )
                    detail += f" {ioes[0]['id']}.gpio_out={gpio_out}"
                repl.require_ok("ioe gpio 1 0")
                return detail

            check("ioe_gpio", t_ioe)

        # 4. RTC
        rtc_cfg = find_periph_by_types(cfg, ("rx8130", "bm8563"))
        if rtc_cfg:
            def t_rtc():
                _before = repl.require_ok("rtc read")
                repl.require_ok("rtc set 2026 12 23 18 30 45")
                after = repl.require_ok("rtc read")
                dt = after["datetime"]
                assert dt.startswith("2026-12-23T18:30:"), f"unexpected rtc datetime: {dt}"
                msg = f"{rtc_cfg['type']} {dt}"
                if rtc_cfg["type"] == "rx8130":
                    repl.require_ok("rtc ram write deadbeef")
                    ram = repl.require_ok("rtc ram read")["ram"].lower()
                    assert ram.startswith("deadbeef"), f"rtc ram mismatch: {ram}"
                    msg += " ram=ok"
                return msg

            check("rtc", t_rtc)

            def t_rtc_alarm():
                repl.require_ok("rtc set 2026 12 23 18 30 59")
                repl.require_ok("rtc alarm set 18 31")
                deadline = time.monotonic() + 10.0
                st = {}
                while time.monotonic() < deadline:
                    time.sleep(0.35)
                    st = repl.require_ok("rtc alarm status")
                    if st.get("alarm_flag") is True:
                        break
                assert st.get("alarm_flag") is True, f"RTC alarm did not fire: {st}"
                has_int = st.get("int_pin") is not None
                if has_int:
                    assert st.get("int_active") is True, (
                        f"RTC INT pin {st.get('int_pin')} not active on alarm: {st}"
                    )
                clr = repl.require_ok("rtc alarm clear")
                assert clr.get("alarm_flag") is False, f"RTC alarm flag did not clear: {clr}"
                if has_int:
                    assert clr.get("int_active") is False, (
                        f"RTC INT pin {clr.get('int_pin')} still active after clear: {clr}"
                    )
                return f"fired+cleared int_pin={st.get('int_pin')} int_ok={has_int}"

            check("rtc_alarm", t_rtc_alarm)

        # 5. Sensors (bidirectional)
        imu_cfg = find_periph_by_types(cfg, ("bmi270", "lsm6ds3"))
        if imu_cfg:
            def t_imu():
                if emu is not None:
                    emu.send_command(
                        imu_cfg["id"],
                        {
                            "cmd": "set_imu",
                            "ax": 0.5,
                            "ay": -0.5,
                            "az": 0.7,
                            "gx": 10.0,
                            "gy": -20.0,
                            "gz": 30.0,
                        },
                    )
                d = repl.require_ok("imu read")
                acc = d["acc_raw"]
                gyr = d["gyr_raw"]
                if emu is not None:
                    assert acc[0] > 2000 and acc[1] < -2000 and acc[2] > 3000, (
                        f"unexpected accel raw after SetImu: {d}"
                    )
                    assert gyr[0] > 0 and gyr[1] < 0 and gyr[2] > 0, (
                        f"unexpected gyro raw after SetImu: {d}"
                    )
                return f"acc={acc} gyr={gyr}"

            check("imu", t_imu)

        mag_cfg = find_periph_by_types(cfg, ("bmm150",))
        if mag_cfg:
            def t_mag():
                if emu is not None:
                    emu.send_command(
                        mag_cfg["id"], {"cmd": "set_mag", "mx": 25.0, "my": -15.0, "mz": 40.0}
                    )
                d = repl.require_ok("mag read")
                xyz = d["xyz"]
                if emu is not None:
                    assert xyz[0] > 0 and xyz[1] < 0 and xyz[2] > 0, f"unexpected mag xyz: {d}"
                return f"xyz={xyz}"

            check("mag", t_mag)

        env_cfg = find_periph_by_types(cfg, ("sht40",))
        if env_cfg:
            def t_env():
                if emu is not None:
                    emu.send_command(
                        env_cfg["id"],
                        {"cmd": "set_environment", "temp_c": 31.2, "humidity_pct": 64.5},
                    )
                d = repl.require_ok("env read")
                tc = d["temp_c_x100"] / 100.0
                rh = d["humidity_pct_x100"] / 100.0
                if emu is not None:
                    assert abs(tc - 31.2) < 0.5, f"temp mismatch: {tc}"
                    assert abs(rh - 64.5) < 1.0, f"humidity mismatch: {rh}"
                return f"temp={tc:.2f}C rh={rh:.2f}%"

            check("env_sht40", t_env)

        light_cfg = find_periph_by_types(cfg, ("ltr553",))
        if light_cfg:
            def t_light():
                if emu is not None:
                    emu.send_command(
                        light_cfg["id"],
                        {"cmd": "set_light_prox", "lux": 750.0, "proximity": 120},
                    )
                d = repl.require_ok("light read")
                if emu is not None:
                    assert d["prox"] == 120, f"prox mismatch: {d}"
                    assert d["ch0"] > 0, f"expected ch0 > 0: {d}"
                return f"ch0={d['ch0']} ch1={d['ch1']} prox={d['prox']}"

            check("light_ltr553", t_light)

        # 6. Physical buttons (bidirectional)
        buttons = find_all_periphs_by_types(cfg, ("button",))
        if buttons and emu is not None:
            def t_buttons():
                # Press ALL physical buttons simultaneously and assert all read pressed
                for b in buttons:
                    emu.send_command(b["id"], {"cmd": "button_press"})
                st_down = repl.require_ok("buttons read")["buttons"]
                for b in buttons:
                    m = [x for x in st_down if x["pin"] == b["pin"]]
                    assert m and m[0]["pressed"] is True, (
                        f"button {b['id']} (pin {b['pin']}) not pressed in simultaneous state: {st_down}"
                    )
                # Release ALL buttons and assert all read released
                for b in buttons:
                    emu.send_command(b["id"], {"cmd": "button_release"})
                st_up = repl.require_ok("buttons read")["buttons"]
                for b in buttons:
                    m = [x for x in st_up if x["pin"] == b["pin"]]
                    assert m and m[0]["pressed"] is False, (
                        f"button {b['id']} (pin {b['pin']}) still pressed after release: {st_up}"
                    )
                return f"simultaneous press+release {[b['id'] for b in buttons]}"

            check("buttons", t_buttons)
        elif buttons:
            check("buttons", lambda: f"read {len(repl.require_ok('buttons read')['buttons'])} buttons")

        # 7. Capacitive touch (bidirectional)
        touch_cfg = find_periph_by_types(cfg, ("gt911", "ft6336", "cst820", "gslx680"))
        if touch_cfg:
            def t_touch():
                init = repl.require_ok("touch init")
                if emu is not None:
                    ttype = touch_cfg["type"]
                    pts_in = [(120, 160)]
                    if ttype in ("ft6336", "gt911", "gslx680"):
                        pts_in.append((220, 260))
                    if ttype in ("gt911", "gslx680"):
                        pts_in.append((300, 340))
                    for tid, (tx, ty) in enumerate(pts_in):
                        emu.send_command(
                            touch_cfg["id"], {"cmd": "touch_down", "x": tx, "y": ty, "id": tid}
                        )
                    down = repl.require_ok("touch read")
                    assert down["count"] == len(pts_in), (
                        f"expected {len(pts_in)} touches on {ttype}, got {down}"
                    )
                    if down.get("int_pin") is not None:
                        assert down.get("int_active") is True, (
                            f"expected touch INT pin {down['int_pin']} active on down: {down}"
                        )
                    pt0 = down["points"][0]
                    if ttype == "gslx680":
                        rx0, ry0 = int(pt0.get("rx", 0)), int(pt0.get("ry", 0))
                        assert rx0 > 0 or ry0 > 0, f"unexpected gslx680 point: {pt0}"
                        pt_desc = f"raw=({rx0},{ry0})"
                    else:
                        assert abs(pt0["x"] - 120) <= 2 and abs(pt0["y"] - 160) <= 2, (
                            f"touch coords mismatch: {pt0}"
                        )
                        pt_desc = f"({pt0['x']},{pt0['y']})"

                    # Swipe / TouchMove on finger 0
                    emu.send_command(
                        touch_cfg["id"], {"cmd": "touch_move", "x": 180, "y": 210, "id": 0}
                    )
                    moved = repl.require_ok("touch read")
                    assert moved["count"] == len(pts_in), (
                        f"expected {len(pts_in)} touches after TouchMove on {ttype}, got {moved}"
                    )
                    mpt0 = moved["points"][0]
                    if ttype == "gslx680":
                        assert (int(mpt0.get("rx", 0)), int(mpt0.get("ry", 0))) != (rx0, ry0), (
                            f"gslx680 coords did not move: before={pt0} after={mpt0}"
                        )
                        move_desc = f"raw=({mpt0.get('rx')},{mpt0.get('ry')})"
                    else:
                        assert abs(mpt0["x"] - 180) <= 2 and abs(mpt0["y"] - 210) <= 2, (
                            f"touch move coords mismatch: {mpt0}"
                        )
                        move_desc = f"({mpt0['x']},{mpt0['y']})"

                    for tid in range(len(pts_in)):
                        emu.send_command(touch_cfg["id"], {"cmd": "touch_up", "id": tid})
                    up = repl.require_ok("touch read")
                    assert up["count"] == 0, f"expected released after TouchUp: {up}"
                    if up.get("int_pin") is not None:
                        assert up.get("int_active") is False, (
                            f"expected touch INT pin {up['int_pin']} inactive after release: {up}"
                        )
                    return (
                        f"{ttype} init={init.get('type')} n={len(pts_in)} "
                        f"{pt_desc}->{move_desc} int_pin={down.get('int_pin')} up=0"
                    )
                return f"{touch_cfg['type']} init ok"

            check("touch", t_touch)

        # 8. Head touch (Si12T)
        ht_cfg = find_periph_by_types(cfg, ("si12t",))
        if ht_cfg:
            def t_headtouch():
                if emu is not None:
                    emu.send_command(ht_cfg["id"], {"cmd": "touch_zone", "zone": 1, "intensity": 3})
                d = repl.require_ok("headtouch read")
                if emu is not None:
                    assert d["zones"][1] >= 1, f"expected zone 1 active: {d}"
                return f"zones={d['zones']}"

            check("headtouch", t_headtouch)

        # 9. Display + image differential check
        disp_cfg = find_periph_by_types(
            cfg, ("co5300", "ssd1677", "ed2208", "ili9342c", "ed047tc1", "uc8279c")
        )
        if disp_cfg:
            def _display_timeout(disp_type: str) -> float:
                return 25.0 if disp_type == "ed2208" else 15.0

            def _get_disp_counters() -> tuple[int, int]:
                if emu is None:
                    return (0, 0)
                st = emu.get_state()
                dp = emu.find_peripheral(st, disp_cfg["id"])
                if dp:
                    ps = dp.get("state", {})
                    return (int(ps.get("refresh_count", 0)), int(ps.get("generation", 0)))
                return (0, 0)

            def _wait_display_advance(prev_rc: int, prev_gen: int, timeout: float = 15.0) -> tuple[int, int, dict[str, Any]]:
                assert emu is not None
                deadline = time.monotonic() + timeout
                last_rc, last_gen, last_ps = prev_rc, prev_gen, {}
                while time.monotonic() < deadline:
                    st = emu.get_state()
                    dp = emu.find_peripheral(st, disp_cfg["id"])
                    if dp:
                        ps = dp.get("state", {})
                        rc = int(ps.get("refresh_count", 0))
                        gen = int(ps.get("generation", 0))
                        busy = bool(ps.get("busy", False))
                        last_rc, last_gen, last_ps = rc, gen, ps
                        if (rc > prev_rc or gen > prev_gen) and not busy:
                            return (rc, gen, ps)
                    time.sleep(0.15)
                return (last_rc, last_gen, last_ps)

            def _check_ed047tc1_frame(label: str, save_name: str | None = None) -> str:
                assert emu is not None
                st = emu.get_state()
                dp = emu.find_peripheral(st, disp_cfg["id"])
                assert dp is not None, "ed047tc1 peripheral missing"
                ps = dp.get("state", {})
                fp = int(ps.get("frame_passes", 0))
                rc = int(ps.get("refresh_count", 0))
                gen = int(ps.get("generation", 0))
                assert fp >= 1, f"{label}: ed047tc1 frame_passes={fp} < 1: {ps}"
                assert rc >= 1, f"{label}: ed047tc1 refresh_count={rc} < 1: {ps}"
                assert gen >= 1, f"{label}: ed047tc1 generation={gen} < 1: {ps}"
                png_bytes, emu_img = emu.get_frame_png()
                if save_dir is not None and save_name is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    (save_dir / save_name).write_bytes(png_bytes)
                std, buckets = image_luma_std_and_buckets(emu_img)
                assert std > 5.0 and buckets >= 2, (
                    f"{label}: ed047tc1 /api/frame.png appears blank (std={std:.2f}, buckets={buckets})"
                )
                return f"ed047tc1 fp={fp} rc={rc} gen={gen} std={std:.1f} buckets={buckets}"

            def t_display():
                disp_type = disp_cfg["type"]
                is_round = cfg.get("ui", {}).get("shape") == "round"
                repl.require_ok("display init")
                prev_rc, prev_gen = _get_disp_counters()

                pat = repl.require_ok("display pattern testcard", timeout=40.0)
                w, h = pat["width"], pat["height"]
                scale = 4 if max(w, h) >= 600 else 2
                meta, fw_img = repl.dump_image(scale=scale, timeout=60.0)
                fw_msg, fw_dark = verify_testcard_image(
                    fw_img, disp_type, "fw_dump", is_round=is_round
                )
                if save_dir is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    fw_img.save(save_dir / f"{board_id}_fw_dump.png")

                if emu is None:
                    return f"fw_dump {meta['width']}x{meta['height']} ({fw_msg})"

                if disp_type == "ed047tc1":
                    _wait_display_advance(prev_rc, prev_gen, timeout=10.0)
                    emu_msg = _check_ed047tc1_frame("testcard", f"{board_id}_emu_frame.png")
                    return f"fw={meta['width']}x{meta['height']} ({fw_msg}) | {emu_msg}"

                _wait_display_advance(prev_rc, prev_gen, timeout=_display_timeout(disp_type))
                png_bytes, emu_img = emu.get_frame_png()
                if save_dir is not None:
                    (save_dir / f"{board_id}_emu_frame.png").write_bytes(png_bytes)

                emu_msg, emu_dark = verify_testcard_image(
                    emu_img, disp_type, "emu_frame", is_round=is_round
                )
                if abs(fw_dark - emu_dark) > 0.12:
                    raise AssertionError(
                        f"banner text density mismatch fw={fw_dark:.3f} vs emu={emu_dark:.3f}"
                    )
                return (
                    f"fw={meta['width']}x{meta['height']} ({fw_msg}) | "
                    f"emu={emu_img.size[0]}x{emu_img.size[1]} ({emu_msg})"
                )

            def t_display_photo():
                disp_type = disp_cfg["type"]
                prev_rc, prev_gen = _get_disp_counters()
                pat = repl.require_ok("display pattern photo", timeout=40.0)
                w, h = pat["width"], pat["height"]
                scale = 4 if max(w, h) >= 600 else 2
                meta, fw_img = repl.dump_image(scale=scale, timeout=60.0)
                fw_msg = verify_photo_image(fw_img, disp_type, "fw_photo")
                if save_dir is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    fw_img.save(save_dir / f"{board_id}_fw_photo.png")
                if emu is None:
                    return f"fw_photo {meta['width']}x{meta['height']} ({fw_msg})"
                if disp_type == "ed047tc1":
                    _wait_display_advance(prev_rc, prev_gen, timeout=10.0)
                    emu_msg = _check_ed047tc1_frame("photo", f"{board_id}_emu_photo.png")
                    return f"fw_photo ({fw_msg}) | {emu_msg}"

                _wait_display_advance(prev_rc, prev_gen, timeout=_display_timeout(disp_type))
                png_bytes, emu_img = emu.get_frame_png()
                if save_dir is not None:
                    (save_dir / f"{board_id}_emu_photo.png").write_bytes(png_bytes)
                emu_msg = verify_photo_image(emu_img, disp_type, "emu_photo")
                corr = structural_similarity(fw_img, emu_img)
                assert corr > 0.65, (
                    f"photo structural similarity too low: corr={corr:.3f} ({disp_type})"
                )
                return f"fw_photo ({fw_msg}) | emu_photo ({emu_msg}) corr={corr:.3f}"

            def t_display_image():
                disp_type = disp_cfg["type"]
                prev_rc, prev_gen = _get_disp_counters()
                pat = repl.require_ok("display pattern image", timeout=40.0)
                assert pat.get("pattern") == "image", f"unexpected pattern: {pat}"
                if emu is None:
                    return f"pattern=image {pat['width']}x{pat['height']}"
                if disp_type == "ed2208":
                    # Avoid paying another full 15s Spectra 6 wait here; confirm command advanced state/ack
                    return f"pattern=image {pat['width']}x{pat['height']} (ed2208 ack ok)"
                rc, gen, _ = _wait_display_advance(prev_rc, prev_gen, timeout=_display_timeout(disp_type))
                assert rc > prev_rc or gen > prev_gen, (
                    f"display image did not advance frame counters ({prev_rc},{prev_gen})->({rc},{gen})"
                )
                if save_dir is not None:
                    png_bytes, _ = emu.get_frame_png()
                    save_dir.mkdir(parents=True, exist_ok=True)
                    (save_dir / f"{board_id}_emu_image.png").write_bytes(png_bytes)
                return f"pattern=image rc={prev_rc}->{rc} gen={prev_gen}->{gen}"

            def t_display_upload():
                disp_type = disp_cfg["type"]
                is_round = cfg.get("ui", {}).get("shape") == "round"
                custom = image_path is not None
                src_img = (
                    load_custom_upload_image(image_path)
                    if image_path is not None
                    else make_upload_test_image(80, 60)
                )
                prev_rc, prev_gen = _get_disp_counters()
                up = upload_image_to_fw(repl, src_img)
                assert up.get("pattern") == "uploaded", f"upload show failed: {up}"
                w, h = up["width"], up["height"]
                scale = 4 if max(w, h) >= 600 else 2
                meta, fw_img = repl.dump_image(scale=scale, timeout=60.0)
                if save_dir is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    fw_img.save(save_dir / f"{board_id}_fw_upload.png")
                fw_msg = (
                    verify_photo_image(fw_img, disp_type, "fw_upload")
                    if custom
                    else verify_uploaded_image(fw_img, disp_type, "fw_upload", is_round=is_round)
                )
                if emu is None:
                    return f"fw_upload {meta['width']}x{meta['height']} ({fw_msg})"
                if disp_type == "ed047tc1":
                    _wait_display_advance(prev_rc, prev_gen, timeout=10.0)
                    emu_msg = _check_ed047tc1_frame("upload", f"{board_id}_emu_upload.png")
                    return f"fw_upload ({fw_msg}) | {emu_msg}"

                _wait_display_advance(prev_rc, prev_gen, timeout=_display_timeout(disp_type))
                png_bytes, emu_img = emu.get_frame_png()
                if save_dir is not None:
                    (save_dir / f"{board_id}_emu_upload.png").write_bytes(png_bytes)
                emu_msg = (
                    verify_photo_image(emu_img, disp_type, "emu_upload")
                    if custom
                    else verify_uploaded_image(emu_img, disp_type, "emu_upload", is_round=is_round)
                )
                corr = structural_similarity(fw_img, emu_img)
                assert corr > 0.65, (
                    f"upload structural similarity too low: corr={corr:.3f} ({disp_type})"
                )
                return f"src={src_img.size[0]}x{src_img.size[1]} fw=({fw_msg}) emu=({emu_msg}) corr={corr:.3f}"

            def t_display_text():
                disp_type = disp_cfg["type"]
                is_round = cfg.get("ui", {}).get("shape") == "round"
                prev_rc, prev_gen = _get_disp_counters()

                msg = "HELLO MICROEMU"
                res = repl.require_ok(f"display text {msg}", timeout=40.0)
                assert res.get("pattern") == "text", f"unexpected pattern: {res}"
                assert res.get("text") == msg, f"unexpected echoed text: {res}"
                w, h = res["width"], res["height"]
                scale = 4 if max(w, h) >= 600 else 2
                meta, fw_img = repl.dump_image(scale=scale, timeout=60.0)
                fw_msg = verify_text_image(fw_img, disp_type, "fw_text", is_round=is_round)
                if save_dir is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    fw_img.save(save_dir / f"{board_id}_fw_text.png")

                if emu is None:
                    return f"fw_text {meta['width']}x{meta['height']} ({fw_msg})"
                if disp_type == "ed047tc1":
                    _wait_display_advance(prev_rc, prev_gen, timeout=10.0)
                    emu_msg = _check_ed047tc1_frame("text", f"{board_id}_emu_text.png")
                    return f"fw_text ({fw_msg}) | {emu_msg}"
                if disp_type == "ed2208":
                    return f"fw_text {meta['width']}x{meta['height']} ({fw_msg}) (ed2208 fast ack)"

                _wait_display_advance(prev_rc, prev_gen, timeout=_display_timeout(disp_type))
                png_bytes, emu_img = emu.get_frame_png()
                if save_dir is not None:
                    (save_dir / f"{board_id}_emu_text.png").write_bytes(png_bytes)
                emu_msg = verify_text_image(emu_img, disp_type, "emu_text", is_round=is_round)
                return (
                    f"fw={meta['width']}x{meta['height']} ({fw_msg}) | "
                    f"emu={emu_img.size[0]}x{emu_img.size[1]} ({emu_msg})"
                )

            def t_display_modes():
                disp_type = disp_cfg["type"]
                notes: list[str] = []
                if emu is None:
                    return "skipped in serial mode"

                if disp_type == "co5300":
                    repl.require_ok("display pattern testcard", timeout=20.0)
                    repl.require_ok("display brightness 255")
                    time.sleep(0.15)
                    _, img_full = emu.get_frame_png()
                    luma_full = mean_luma(img_full)
                    repl.require_ok("display brightness 128")
                    st = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and int(p["state"].get("brightness", -1)) == 128,
                    )
                    dp = emu.find_peripheral(st, disp_cfg["id"])
                    assert dp and int(dp["state"].get("brightness", -1)) == 128, f"brightness!=128: {dp}"
                    deadline = time.monotonic() + 2.5
                    luma_dim = luma_full
                    while time.monotonic() < deadline:
                        _, img_dim = emu.get_frame_png()
                        luma_dim = mean_luma(img_dim)
                        if luma_dim < luma_full * 0.75:
                            break
                        time.sleep(0.05)
                    assert luma_dim < luma_full * 0.75, (
                        f"co5300 brightness 128 did not dim frame: full={luma_full:.1f} dim={luma_dim:.1f}"
                    )
                    repl.require_ok("display brightness 255")
                    notes.append(f"brightness 255->128 luma {luma_full:.1f}->{luma_dim:.1f}")

                    repl.require_ok("display sleep 1")
                    st_s = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("display_on") is False,
                    )
                    dp_s = emu.find_peripheral(st_s, disp_cfg["id"])
                    assert dp_s and dp_s["state"].get("display_on") is False, f"co5300 not asleep: {dp_s}"
                    deadline = time.monotonic() + 2.5
                    luma_slp = 255.0
                    while time.monotonic() < deadline:
                        _, img_slp = emu.get_frame_png()
                        luma_slp = mean_luma(img_slp)
                        if luma_slp < 5.0:
                            break
                        time.sleep(0.05)
                    assert luma_slp < 5.0, (
                        f"co5300 sleep frame not black: luma={luma_slp:.1f}"
                    )
                    repl.require_ok("display sleep 0")
                    st_w = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("display_on") is True,
                    )
                    dp_w = emu.find_peripheral(st_w, disp_cfg["id"])
                    assert dp_w and dp_w["state"].get("display_on") is True, f"co5300 did not wake: {dp_w}"
                    notes.append("sleep+wake ok")

                elif disp_type == "ili9342c":
                    repl.require_ok("display sleep 1")
                    st_s = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("display_on") is False,
                    )
                    dp_s = emu.find_peripheral(st_s, disp_cfg["id"])
                    assert dp_s and dp_s["state"].get("display_on") is False, f"ili9342c not asleep: {dp_s}"
                    repl.require_ok("display sleep 0")
                    st_w = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("display_on") is True,
                    )
                    dp_w = emu.find_peripheral(st_w, disp_cfg["id"])
                    assert dp_w and dp_w["state"].get("display_on") is True, f"ili9342c did not wake: {dp_w}"
                    notes.append("sleep+wake ok")

                elif disp_type == "ssd1677":
                    prev_rc, prev_gen = _get_disp_counters()
                    repl.require_ok("display mode full", timeout=20.0)
                    _, _, ps_full = _wait_display_advance(prev_rc, prev_gen, timeout=10.0)
                    full_ms = float(ps_full.get("last_refresh_ms", 0.0))

                    prev_rc, prev_gen = _get_disp_counters()
                    repl.require_ok("display mode partial", timeout=20.0)
                    _, _, ps_part = _wait_display_advance(prev_rc, prev_gen, timeout=10.0)
                    part_ms = float(ps_part.get("last_refresh_ms", 0.0))
                    if full_ms > 0.0 and part_ms > 0.0:
                        assert part_ms < full_ms, (
                            f"ssd1677 partial refresh not faster: part={part_ms}ms full={full_ms}ms"
                        )
                    notes.append(f"partial={part_ms:.0f}ms < full={full_ms:.0f}ms")

                    repl.require_ok("display mode gray4", timeout=20.0)
                    repl.require_ok("display pattern image", timeout=20.0)
                    _, g_img = repl.dump_image(scale=4, timeout=40.0)
                    levels = distinct_gray_levels(g_img)
                    assert levels >= 3, f"ssd1677 gray4 expected >=3 gray levels, got {levels}"
                    notes.append(f"gray4_levels={levels}")
                    repl.require_ok("display mode full", timeout=20.0)

                    repl.require_ok("display sleep 1")
                    st_s = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("deep_sleep") is True,
                    )
                    dp_s = emu.find_peripheral(st_s, disp_cfg["id"])
                    assert dp_s and dp_s["state"].get("deep_sleep") is True, f"ssd1677 not deep_sleep: {dp_s}"
                    repl.require_ok("display sleep 0")
                    st_w = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("deep_sleep") is False,
                    )
                    dp_w = emu.find_peripheral(st_w, disp_cfg["id"])
                    assert dp_w and dp_w["state"].get("deep_sleep") is False, f"ssd1677 did not wake: {dp_w}"
                    notes.append("deep_sleep+wake ok")

                elif disp_type == "uc8279c":
                    repl.require_ok("display mode gray4", timeout=20.0)
                    repl.require_ok("display pattern photo", timeout=20.0)
                    _, g_img = repl.dump_image(scale=4, timeout=40.0)
                    levels = distinct_gray_levels(g_img)
                    assert levels >= 3, f"uc8279c gray4 expected >=3 gray levels, got {levels}"
                    notes.append(f"gray4_levels={levels}")

                    repl.require_ok("display sleep 1")
                    st_s = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("deep_sleep") is True,
                    )
                    dp_s = emu.find_peripheral(st_s, disp_cfg["id"])
                    assert dp_s and dp_s["state"].get("deep_sleep") is True, f"uc8279c not deep_sleep: {dp_s}"
                    repl.require_ok("display sleep 0")
                    st_w = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("deep_sleep") is False,
                    )
                    dp_w = emu.find_peripheral(st_w, disp_cfg["id"])
                    assert dp_w and dp_w["state"].get("deep_sleep") is False, f"uc8279c did not wake: {dp_w}"
                    notes.append("deep_sleep+wake ok")

                elif disp_type == "ed2208":
                    repl.require_ok("display sleep 1")
                    st_s = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("deep_sleep") is True,
                    )
                    dp_s = emu.find_peripheral(st_s, disp_cfg["id"])
                    assert dp_s and dp_s["state"].get("deep_sleep") is True, f"ed2208 not deep_sleep: {dp_s}"
                    repl.require_ok("display sleep 0")
                    st_w = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("deep_sleep") is False,
                    )
                    dp_w = emu.find_peripheral(st_w, disp_cfg["id"])
                    assert dp_w and dp_w["state"].get("deep_sleep") is False, f"ed2208 did not wake: {dp_w}"
                    notes.append("deep_sleep+wake ok")
                elif disp_type == "ed047tc1":
                    repl.require_ok("display sleep 1")
                    st_s = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("pwr_on") is False,
                    )
                    repl.require_ok("display sleep 0")
                    st_w = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, disp_cfg["id"])) is not None
                        and p["state"].get("pwr_on") is True,
                    )
                    dp_s = emu.find_peripheral(st_s, disp_cfg["id"])
                    dp_w = emu.find_peripheral(st_w, disp_cfg["id"])
                    assert dp_s and dp_s["state"].get("pwr_on") is False, f"ed047tc1 pwr_on stayed true: {dp_s}"
                    assert dp_w and dp_w["state"].get("pwr_on") is True, f"ed047tc1 pwr_on stayed false: {dp_w}"
                    notes.append("pwr sleep+wake ok")

                return ", ".join(notes) if notes else "ok"

            check("display_diff", t_display)
            check("display_photo", t_display_photo)
            check("display_image", t_display_image)
            check("display_upload", t_display_upload)
            check("display_text", t_display_text)
            check("display_modes", t_display_modes)

        # 10. Audio TX (speaker codec) & RX (mic) + buzzer
        codec_cfg = find_periph_by_types(cfg, ("es8311", "aw88298"))
        if codec_cfg:
            def t_audio_tx():
                tone = repl.require_ok("audio tone 440 100")
                meta, wav_bytes, samples = repl.dump_audio("tx")
                if save_dir is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    (save_dir / f"{board_id}_tx.wav").write_bytes(wav_bytes)
                wi = meta["wav"]
                assert wi["audio_format"] == 1
                assert wi["sample_rate"] == 16000
                assert wi["channels"] == 1
                assert wi["bits"] == 16
                rms = compute_rms(samples)
                freq = estimate_dominant_freq(samples, wi["sample_rate"], hint_hz=440.0)
                zc = estimate_freq_zero_crossing(samples, wi["sample_rate"])
                assert rms > 5000.0, f"audio tx RMS too low: {rms:.1f}"
                assert abs(freq - 440.0) <= 20.0, (
                    f"audio tx freq mismatch: goertzel={freq:.1f}Hz zc={zc:.1f}Hz"
                )
                msg = f"rms={rms:.0f} freq={freq:.1f}Hz (zc={zc:.1f}Hz) n={len(samples)}"
                if emu is not None:
                    time.sleep(0.15)
                    st = emu.get_state()
                    cp = emu.find_peripheral(st, codec_cfg["id"])
                    assert cp is not None
                    spk = int(cp["state"].get("speaker_samples", 0))
                    assert spk > 0, (
                        f"expected speaker_samples > 0 on {codec_cfg['id']}, got {cp['state']}"
                    )
                    msg += f" emu_spk={spk}"
                return f"{msg} tone_rms={tone.get('rms')}"

            check("audio_tx", t_audio_tx)

        mic_cfg = find_periph_by_types(cfg, ("es7210", "pdm-mic"))
        mic_target = mic_cfg or (codec_cfg if codec_cfg and codec_cfg["type"] == "es8311" else None)
        if mic_target is not None:
            def t_audio_rx():
                if emu is not None:
                    emu.send_command(
                        mic_target["id"],
                        {"cmd": "mic_inject_tone", "freq_hz": 880.0, "duration_ms": 500},
                    )
                repl.require_ok("audio record 120")
                meta, wav_bytes, samples = repl.dump_audio("rx")
                if save_dir is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    (save_dir / f"{board_id}_rx.wav").write_bytes(wav_bytes)
                wi = meta["wav"]
                assert wi["audio_format"] == 1
                assert wi["sample_rate"] == 16000
                assert wi["channels"] == 1
                assert wi["bits"] == 16
                assert len(samples) >= 400
                rms = compute_rms(samples)
                freq = estimate_dominant_freq(samples, wi["sample_rate"], hint_hz=880.0)
                if emu is not None:
                    assert rms > 1500.0, (
                        f"audio rx RMS too low on {mic_target['id']}: {rms:.1f} <= 1500"
                    )
                    assert abs(freq - 880.0) <= 40.0, (
                        f"audio rx freq mismatch on {mic_target['id']}: got {freq:.1f}Hz (expected 880±40Hz)"
                    )
                return f"src={mic_target['id']} rms={rms:.0f} freq={freq:.1f}Hz samples={len(samples)}"

            check("audio_rx", t_audio_rx)

        buzzer_cfg = find_periph_by_types(cfg, ("buzzer",))
        if buzzer_cfg:
            def t_buzzer():
                d = repl.require_ok("buzzer 2000 60")
                detail = f"freq={d['freq_hz']} dur={d['duration_ms']}"
                if emu is not None:
                    st = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, buzzer_cfg["id"])) is not None
                        and (int(p["state"].get("tone_count", 0)) >= 1 or int(p["state"].get("freq_hz", 0)) > 0),
                    )
                    bp = emu.find_peripheral(st, buzzer_cfg["id"])
                    assert bp is not None, "buzzer peripheral missing"
                    bs = bp["state"]
                    assert int(bs.get("tone_count", 0)) >= 1 or int(bs.get("freq_hz", 0)) > 0, (
                        f"buzzer state did not record tone: {bs}"
                    )
                    detail += f" tone_count={bs.get('tone_count')} freq_hz={bs.get('freq_hz')}"
                return detail

            check("buzzer", t_buzzer)

        # 11. Actuators: LED, Frontlight, Haptic, Latches (STRONG /api/state assertions)
        ws_cfg = find_periph_by_types(cfg, ("ws2812",))
        neo_ioe = next(
            (p for p in cfg.get("peripherals", []) if int(p.get("neopixel_count", 0)) > 0),
            None,
        )
        rgb_comp_cfg = find_periph_by_types(cfg, ("rgb-composite-led",))
        status_led_cfg = next(
            (p for p in cfg.get("peripherals", []) if p.get("role") == "led"),
            None,
        )
        if ws_cfg or neo_ioe or rgb_comp_cfg or status_led_cfg:
            def t_led():
                if ws_cfg is not None:
                    d = repl.require_ok("led set 255 0 0")
                    if emu is not None:
                        st = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, ws_cfg["id"])) is not None
                            and p["state"].get("leds") == [[255, 0, 0], [255, 0, 0]],
                        )
                        p = emu.find_peripheral(st, ws_cfg["id"])
                        assert p and p["state"].get("leds") == [[255, 0, 0], [255, 0, 0]], (
                            f"ws2812 state mismatch: {p}"
                        )
                        return f"ws2812 leds={p['state']['leds']}"
                    return f"type={d.get('type')}"
                if neo_ioe is not None:
                    cnt = int(neo_ioe["neopixel_count"])
                    d = repl.require_ok("led set 255 0 128")
                    if emu is not None:
                        # RGB565 quantization expands [255, 0, 128] -> [255, 0, 132]
                        def _ok_neo(leds):
                            return (
                                isinstance(leds, list)
                                and len(leds) == cnt
                                and all(
                                    abs(c[0] - 255) <= 8 and c[1] == 0 and abs(c[2] - 128) <= 8
                                    for c in leds
                                )
                            )
                        st = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, neo_ioe["id"])) is not None
                            and _ok_neo(p["state"].get("leds")),
                        )
                        p = emu.find_peripheral(st, neo_ioe["id"])
                        assert p and _ok_neo(p["state"].get("leds")), (
                            f"{neo_ioe['id']} neopixels mismatch: {p}"
                        )
                        return f"{neo_ioe['id']} {cnt} leds={p['state']['leds'][0]}"
                    return f"type={d.get('type')}"
                if rgb_comp_cfg is not None:
                    d = repl.require_ok("led set 255 0 255")
                    if emu is not None:
                        st = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, rgb_comp_cfg["id"])) is not None
                            and p["state"].get("leds") == [[255, 0, 255]],
                        )
                        p = emu.find_peripheral(st, rgb_comp_cfg["id"])
                        assert p and p["state"].get("leds") == [[255, 0, 255]], (
                            f"rgb_led state mismatch: {p}"
                        )
                        return f"rgb_led leds={p['state']['leds']}"
                    return f"type={d.get('type')}"
                assert status_led_cfg is not None
                # Prime GPIO output direction first (esp-hal 1.3 Output::new emits GpioLevel on subsequent changes)
                repl.require_ok("led set 0 0 0")
                d_on = repl.require_ok("led set 255 255 255")
                if emu is not None:
                    st_on = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, status_led_cfg["id"])) is not None
                        and float(p["state"].get("level", 0.0)) > 0.0,
                    )
                    p_on = emu.find_peripheral(st_on, status_led_cfg["id"])
                    assert p_on and float(p_on["state"].get("level", 0.0)) > 0.0, (
                        f"status_led did not turn on: {p_on}"
                    )
                    repl.require_ok("led set 0 0 0")
                    st_off = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, status_led_cfg["id"])) is not None
                        and float(p["state"].get("level", 1.0)) == 0.0,
                    )
                    p_off = emu.find_peripheral(st_off, status_led_cfg["id"])
                    assert p_off and float(p_off["state"].get("level", 1.0)) == 0.0, (
                        f"status_led did not turn off: {p_off}"
                    )
                    return f"status_led level {p_on['state']['level']}->{p_off['state']['level']}"
                return f"type={d_on.get('type')}"

            check("led", t_led)

        lm_cfg = find_periph_by_types(cfg, ("lm3630a",))
        fl_pwm_cfg = next(
            (p for p in cfg.get("peripherals", []) if p.get("role") == "frontlight"),
            None,
        )
        if lm_cfg or fl_pwm_cfg:
            def t_fl():
                d = repl.require_ok("frontlight 75")
                if emu is not None:
                    if lm_cfg is not None:
                        st = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, lm_cfg["id"])) is not None
                            and float(p["state"].get("brightness", 0.0)) > 0.0
                            and p["state"].get("hw_enabled") is True,
                        )
                        p = emu.find_peripheral(st, lm_cfg["id"])
                        assert p and float(p["state"].get("brightness", 0.0)) > 0.0 and p["state"].get("hw_enabled") is True, (
                            f"lm3630a frontlight mismatch: {p}"
                        )
                        return f"lm3630a hw_enabled=True brightness={p['state']['brightness']}"
                    assert fl_pwm_cfg is not None
                    st = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, fl_pwm_cfg["id"])) is not None
                        and float(p["state"].get("level", 0.0)) > 0.5,
                    )
                    p_fl = emu.find_peripheral(st, fl_pwm_cfg["id"])
                    assert p_fl and float(p_fl["state"].get("level", 0.0)) > 0.5, (
                        f"frontlight pwm level <= 0.5: {p_fl}"
                    )
                    pm1_cfg = find_periph_by_types(cfg, ("m5pm1",))
                    if pm1_cfg is not None:
                        p_pm1 = emu.find_peripheral(st, pm1_cfg["id"])
                        assert p_pm1 and float(p_pm1["state"].get("pwm0_duty", 0.0)) > 0.5, (
                            f"m5pm1 pwm0_duty <= 0.5: {p_pm1}"
                        )
                        return f"m5pm1 pwm0_duty={p_pm1['state']['pwm0_duty']:.2f} frontlight.level={p_fl['state']['level']:.2f}"
                    return f"frontlight.level={p_fl['state']['level']:.2f}"
                return f"type={d.get('type')} pct={d.get('pct')}"

            check("frontlight", t_fl)

        haptic_cfg = next((p for p in cfg.get("peripherals", []) if p.get("role") == "haptic"), None)
        if haptic_cfg is not None:
            def t_haptic():
                d = repl.require_ok("haptic 60")
                if emu is not None:
                    st = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, haptic_cfg["id"])) is not None
                        and float(p["state"].get("level", 0.0)) > 0.4,
                    )
                    hp = emu.find_peripheral(st, haptic_cfg["id"])
                    assert hp and float(hp["state"].get("level", 0.0)) > 0.4, (
                        f"haptic_motor level <= 0.4: {hp}"
                    )
                    ioe_cfg = find_periph_by_types(cfg, ("m5ioe1",))
                    extra = ""
                    if ioe_cfg is not None:
                        ip = emu.find_peripheral(st, ioe_cfg["id"])
                        duties = ip["state"].get("pwm_duty", []) if ip else []
                        assert any(float(x) > 0.4 for x in duties), (
                            f"ioe1 pwm_duty not updated: {ip}"
                        )
                        extra = f" ioe1.pwm_duty={duties}"
                    return f"level={hp['state']['level']:.2f}{extra}"
                return f"pin={d.get('pin')} pct={d.get('pct')}"

            check("haptic", t_haptic)

        latches = [
            p
            for p in cfg.get("peripherals", [])
            if p.get("role") in ("power-latch", "charger-enable", "power-enable")
        ]
        if latches:
            def t_latches():
                done = []
                for p in latches:
                    lid = p["id"]
                    # Prime output direction so both active-high and active-low pins emit GpioLevel on transition
                    if p.get("active_low", False):
                        repl.require_ok(f"latch {lid} 1")
                    else:
                        repl.require_ok(f"latch {lid} 0")
                    r1 = repl.require_ok(f"latch {lid} 1")
                    if emu is not None:
                        # PwmOutput.effective_level() accounts for active_low so active=1 -> level 1.0
                        st1 = poll_state(
                            emu,
                            lambda s, lid=lid: (lp := emu.find_peripheral(s, lid)) is not None
                            and float(lp["state"].get("level", -1.0)) >= 0.99,
                        )
                        lp1 = emu.find_peripheral(st1, lid)
                        assert lp1 and float(lp1["state"].get("level", -1.0)) >= 0.99, (
                            f"latch {lid} 1 expected level=1.0 (active_low={p.get('active_low', False)}): {lp1} cmd={r1}"
                        )
                    r0 = repl.require_ok(f"latch {lid} 0")
                    if emu is not None:
                        st0 = poll_state(
                            emu,
                            lambda s, lid=lid: (lp := emu.find_peripheral(s, lid)) is not None
                            and float(lp["state"].get("level", -1.0)) <= 0.01,
                        )
                        lp0 = emu.find_peripheral(st0, lid)
                        assert lp0 and float(lp0["state"].get("level", -1.0)) <= 0.01, (
                            f"latch {lid} 0 expected level=0.0 (active_low={p.get('active_low', False)}): {lp0} cmd={r0}"
                        )
                    # Toggle back to active=1 to verify both transitions cleanly
                    repl.require_ok(f"latch {lid} 1")
                    if emu is not None:
                        st2 = poll_state(
                            emu,
                            lambda s, lid=lid: (lp := emu.find_peripheral(s, lid)) is not None
                            and float(lp["state"].get("level", -1.0)) >= 0.99,
                        )
                        lp2 = emu.find_peripheral(st2, lid)
                        assert lp2 and float(lp2["state"].get("level", -1.0)) >= 0.99, (
                            f"latch {lid} restore 1 expected level=1.0: {lp2}"
                        )
                    done.append(f"{lid}(1->0->1)")
                return f"latches={done}"

            check("latches", t_latches)

        # 12. Wireless: LoRa, NFC, IR
        lora_cfg = find_periph_by_types(cfg, ("sx1262",))
        if lora_cfg:
            def t_lora():
                info = repl.require_ok("lora info")
                tx = repl.require_ok("lora tx deadbeef")
                assert tx["tx_bytes"] == 4
                if emu is not None:
                    emu.send_command(
                        lora_cfg["id"],
                        {
                            "cmd": "lora_inject_rx",
                            "payload": [0xCA, 0xFE, 0xBA, 0xBE],
                            "rssi": -72,
                            "snr": 8,
                        },
                    )
                    rx = repl.require_ok("lora rx")
                    assert rx["data_hex"].lower() == "cafebabe", f"lora rx mismatch: {rx}"
                    return f"status={info['status']} tx=4B rx={rx['data_hex']}"
                return f"status={info['status']} tx=4B"

            check("lora", t_lora)

        nfc_cfg = find_periph_by_types(cfg, ("st25r3916",))
        if nfc_cfg:
            def t_nfc():
                info = repl.require_ok("nfc info")
                assert info["valid"] is True, f"invalid NFC identity: {info}"
                if emu is not None:
                    emu.send_command(
                        nfc_cfg["id"],
                        {
                            "cmd": "nfc_tag_present",
                            "uid": [0x04, 0x11, 0x22, 0x33],
                            "ndef_text": "microemu",
                        },
                    )
                    poll = repl.require_ok("nfc poll")
                    assert poll["fifo_len"] >= 2, f"NFC tag not detected: {poll}"
                    return f"id={info['ic_identity']} atqa={poll['atqa_hex']}"
                return f"id={info['ic_identity']}"

            check("nfc", t_nfc)

        ir_cfg = find_periph_by_types(cfg, ("ir-transceiver",))
        if ir_cfg:
            def t_ir_tx():
                d = repl.require_ok("ir tx 00 45")
                if emu is not None:
                    st = poll_state(
                        emu,
                        lambda s: (p := emu.find_peripheral(s, ir_cfg["id"])) is not None
                        and len(p["state"].get("tx_frames", [])) >= 1,
                        timeout=2.5,
                    )
                    ip = emu.find_peripheral(st, ir_cfg["id"])
                    frames = ip["state"].get("tx_frames", []) if ip else []
                    assert len(frames) >= 1, f"ir_tx not captured in /api/state: {ip}"
                    return f"tx_pin={d['tx_pin']} pulses={d['pulses']} frame={frames[-1]}"
                return f"tx_pin={d['tx_pin']} pulses={d['pulses']}"

            check("ir_tx", t_ir_tx)

            if ir_cfg.get("rx_pin") is not None and emu is not None:
                def t_ir_rx():
                    import threading
                    # Arm RMT RX first, then inject the NEC pulse train while armed.
                    def _inject():
                        time.sleep(0.15)
                        emu.send_command(
                            ir_cfg["id"], {"cmd": "ir_send_nec", "address": 0x00, "command": 0x45}
                        )
                    d = {}
                    for _attempt in range(2):
                        t = threading.Thread(target=_inject, daemon=True)
                        t.start()
                        d = repl.require_ok("ir rx")
                        t.join(timeout=2.0)
                        if d.get("pulses", 0) > 0:
                            break
                    assert d["pulses"] > 0, f"expected IR RX pulses > 0, got {d}"
                    return f"rx_pin={d['rx_pin']} pulses={d['pulses']}"

                check("ir_rx", t_ir_rx)

        # 13. Servos (SCS0009 bus)
        servo_cfg = find_periph_by_types(cfg, ("scs0009-bus",))
        if servo_cfg:
            def t_servo():
                ping1 = repl.require_ok("servo ping 1")
                assert ping1["ok"] is True, f"servo ping 1 failed: {ping1}"
                ping2 = repl.require_ok("servo ping 2")
                assert ping2["ok"] is True, f"servo ping 2 failed: {ping2}"
                repl.require_ok("servo move 1 700")
                repl.require_ok("servo move 2 350")
                time.sleep(0.30)
                rd1 = repl.require_ok("servo read 1")
                rd2 = repl.require_ok("servo read 2")
                pos1 = int(rd1["pos"])
                pos2 = int(rd2["pos"])
                assert pos1 > 480, f"expected servo 1 moving toward 700, got {rd1}"
                assert pos2 < 520, f"expected servo 2 moving toward 350, got {rd2}"
                detail = f"s1={pos1}->700 s2={pos2}->350"
                if emu is not None:
                    st = emu.get_state()
                    sp = emu.find_peripheral(st, servo_cfg["id"])
                    assert sp is not None, "servo peripheral missing"
                    s_map = {int(x["id"]): x for x in sp["state"].get("servos", [])}
                    assert int(s_map[1]["goal_pos"]) == 700, f"servo 1 goal mismatch: {s_map}"
                    assert int(s_map[2]["goal_pos"]) == 350, f"servo 2 goal mismatch: {s_map}"
                    # Power gating via py32_ioe:0 (reg 0x03 dir=out, reg 0x05 out=0 -> servos.powered=false)
                    # Note: testfw's scs_transact re-asserts servo power before transacting, so verify
                    # powered=false via /api/state after clearing py32_ioe:0, then verify servo ping 1
                    # re-enables power (powered=true) and succeeds.
                    pwr_ref = str(servo_cfg.get("power", ""))
                    if pwr_ref.startswith("py32_ioe:"):
                        repl.require_ok("i2c write 0 6f 03 01")
                        repl.require_ok("i2c write 0 6f 05 00")
                        st_off = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, servo_cfg["id"])) is not None
                            and p["state"].get("powered") is False,
                        )
                        sp_off = emu.find_peripheral(st_off, servo_cfg["id"])
                        assert sp_off and sp_off["state"].get("powered") is False, (
                            f"servo bus stayed powered with py32_ioe:0 low: {sp_off}"
                        )
                        ping_re = repl.require_ok("servo ping 1")
                        assert ping_re["ok"] is True, f"servo ping 1 after restore failed: {ping_re}"
                        st_on = poll_state(
                            emu,
                            lambda s: (p := emu.find_peripheral(s, servo_cfg["id"])) is not None
                            and p["state"].get("powered") is True,
                        )
                        sp_on = emu.find_peripheral(st_on, servo_cfg["id"])
                        assert sp_on and sp_on["state"].get("powered") is True, (
                            f"servo bus did not power back on: {sp_on}"
                        )
                        detail += " pwr_gate=ok"
                return detail

            check("servo", t_servo)

        # 14. Camera (GC0308)
        cam_cfg = find_periph_by_types(cfg, ("gc0308",))
        if cam_cfg:
            def t_camera():
                info = repl.require_ok("camera info")
                assert info["valid"] is True and info["pid"].upper() == "0X9B", (
                    f"bad camera info: {info}"
                )
                if emu is not None:
                    st0 = emu.get_state()
                    cp0 = emu.find_peripheral(st0, cam_cfg["id"])
                    assert cp0 and cp0["state"].get("rst_high") is True, (
                        f"expected camera rst_high=true: {cp0}"
                    )
                cap = repl.require_ok("camera capture", timeout=30.0)
                assert int(cap.get("bytes_received", 0)) > 0, f"camera capture empty: {cap}"
                meta, cam_img = repl.dump_camera(timeout=60.0)
                if save_dir is not None:
                    save_dir.mkdir(parents=True, exist_ok=True)
                    cam_img.save(save_dir / f"{board_id}_cam.png")
                src_w = max(1, int(cap.get("src_width", 320)))
                src_h = max(1, int(cap.get("src_height", 240)))
                y_step = max(1, src_h // max(1, int(cap.get("height", 60))))
                rows_cap = max(1, int(cap["bytes_received"]) // (src_w * 2) // y_step)
                bars_msg = verify_camera_image(cam_img, rows_captured=rows_cap)
                extra = ""
                if emu is not None:
                    st1 = emu.get_state()
                    cp1 = emu.find_peripheral(st1, cam_cfg["id"])
                    fs = int(cp1["state"].get("frames_sent", 0)) if cp1 else 0
                    assert fs > 0, f"expected frames_sent > 0 in /api/state: {cp1}"
                    extra = f" frames_sent={fs}"
                return f"pid={info['pid']} rx={cap['bytes_received']}B {bars_msg}{extra}"

            check("camera", t_camera)

        # 15. SD Card (SPI FAT32 & SDMMC probe)
        if has_spi_sd(cfg):
            def t_sd_spi():
                init = repl.require_ok("sd init")
                assert init["initialized"] is True, f"sd init failed: {init}"
                info = repl.require_ok("sd info")
                ls = repl.require_ok("sd ls")
                names = [f["name"].upper() for f in ls["files"]]
                assert "HELLO.TXT" in names, f"HELLO.TXT missing in {ls}"
                rd = repl.require_ok("sd read HELLO.TXT")
                assert "hello microemu fat32" in rd["text"], f"unexpected HELLO.TXT: {rd}"
                repl.require_ok("sd write OUT.TXT microemu-ok")
                rd2 = repl.require_ok("sd read OUT.TXT")
                assert rd2["text"] == "microemu-ok", f"unexpected OUT.TXT: {rd2}"
                return f"sdhc={init['sdhc']} files={names} write+read=ok (cs={info['cs']})"

            check("sd_spi", t_sd_spi)
        elif has_sdmmc(cfg):
            def t_sdmmc():
                init = repl.require_ok("sd init")
                info = repl.require_ok("sd info")
                assert init["mode"] == "sdmmc" and info["mode"] == "sdmmc"
                assert int(init.get("bus_bits", 0)) == 4, f"expected 4-bit SDMMC: {init}"
                assert init.get("fat32") is True, f"expected FAT32 mounted on SDMMC: {init}"
                ls = repl.require_ok("sd ls")
                names = [f["name"].upper() for f in ls["files"]]
                assert "HELLO.TXT" in names, f"HELLO.TXT missing on SDMMC: {ls}"
                rd = repl.require_ok("sd read HELLO.TXT")
                assert "hello microemu fat32" in rd["text"], f"unexpected HELLO.TXT: {rd}"
                repl.require_ok("sd write OUT.TXT microemu-ok")
                rd2 = repl.require_ok("sd read OUT.TXT")
                assert rd2["text"] == "microemu-ok", f"unexpected OUT.TXT: {rd2}"
                return f"slot={info['slot']} bus_bits={init['bus_bits']} files={names} write+read=ok"

            check("sdmmc", t_sdmmc)

    finally:
        if emu is not None:
            emu.stop()
        elif repl is not None:
            repl.close()
        if sd_tmpdir is not None:
            sd_tmpdir.cleanup()

    return results


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Bidirectional UART0 REPL test driver for microemu-testfw."
    )
    p.add_argument(
        "--boards",
        default="all",
        help="Comma-separated board IDs or 'all' (default: all)",
    )
    p.add_argument(
        "--firmware",
        type=Path,
        default=DEFAULT_FIRMWARE,
        help=f"Merged ESP32-S3 firmware image (default: {DEFAULT_FIRMWARE})",
    )
    p.add_argument(
        "--microemu-bin",
        type=Path,
        default=DEFAULT_MICROEMU_BIN,
        help=f"Path to microemu binary (default: {DEFAULT_MICROEMU_BIN})",
    )
    p.add_argument(
        "--boards-dir",
        type=Path,
        default=DEFAULT_BOARDS_DIR,
        help=f"Path to boards/*.toml directory (default: {DEFAULT_BOARDS_DIR})",
    )
    p.add_argument(
        "--serial",
        default=None,
        help="Serial port for real ESP32-S3 hardware mode (disables spawning microemu)",
    )
    p.add_argument(
        "--baud",
        type=int,
        default=115200,
        help="Serial baud rate for --serial mode (default: 115200)",
    )
    p.add_argument(
        "--save-dir",
        type=Path,
        default=None,
        help="Directory to save dumped PNGs, emulator screenshots, and WAV files",
    )
    p.add_argument(
        "--image",
        type=Path,
        default=None,
        help="Optional custom PNG/JPEG image to resize and upload via 'display upload'",
    )
    p.add_argument(
        "--cmd",
        default=None,
        help="One-shot REPL command runner for interactive debugging",
    )
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    if args.boards.strip().lower() == "all":
        boards = list(ALL_BOARDS)
    else:
        boards = [b.strip() for b in args.boards.split(",") if b.strip()]

    if args.save_dir is not None:
        args.save_dir.mkdir(parents=True, exist_ok=True)

    # One-shot command mode
    if args.cmd is not None:
        if args.serial:
            client: BaseReplClient = SerialReplClient(args.serial, baud=args.baud)
            try:
                client.wait_ready(timeout=5.0, send_ping_fallback=True)
                resp = client.send(args.cmd)
                print(resp.raw_line)
                return 0 if resp.ok else 1
            finally:
                client.close()
        else:
            board_id = boards[0]
            cfg = load_board_toml(args.boards_dir / f"{board_id}.toml")
            sd_tmpdir = None
            sd_path = None
            if has_spi_sd(cfg) or has_sdmmc(cfg):
                sd_tmpdir = tempfile.TemporaryDirectory(prefix=f"microemu-sd-{board_id}-")
                sd_path = create_fat32_image(Path(sd_tmpdir.name) / "sdcard.img")
            try:
                with MicroemuRunner(
                    board_id=board_id,
                    firmware=args.firmware,
                    microemu_bin=args.microemu_bin,
                    boards_dir=args.boards_dir,
                    sd_image=sd_path,
                ) as emu:
                    assert emu.repl is not None
                    emu.repl.require_ok("board auto")
                    resp = emu.repl.send(args.cmd)
                    print(resp.raw_line)
                    return 0 if resp.ok else 1
            finally:
                if sd_tmpdir is not None:
                    sd_tmpdir.cleanup()

    if not args.serial and not args.firmware.exists():
        print(f"error: firmware not found: {args.firmware}", file=sys.stderr)
        return 2
    if not args.serial and not args.microemu_bin.exists():
        print(f"error: microemu binary not found: {args.microemu_bin}", file=sys.stderr)
        return 2

    all_passed = True
    summary: list[tuple[str, int, int, int]] = []
    for board_id in boards:
        print(f"\n=== Testing board: {board_id} ===")
        res = run_board_tests(
            board_id,
            firmware=args.firmware,
            microemu_bin=args.microemu_bin,
            boards_dir=args.boards_dir,
            save_dir=args.save_dir,
            serial_port=args.serial,
            baud=args.baud,
            image_path=args.image,
        )
        passed = sum(1 for r in res if r.passed and not r.skipped)
        failed = sum(1 for r in res if not r.passed)
        skipped = sum(1 for r in res if r.skipped)
        summary.append((board_id, passed, failed, skipped))
        if failed > 0:
            all_passed = False

    print("\n================ Summary ================")
    for board_id, passed, failed, skipped in summary:
        status = "PASS" if failed == 0 else "FAIL"
        print(f"  {board_id:16s} {status:4s}  passed={passed:2d}  failed={failed:2d}  skipped={skipped}")
    return 0 if all_passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
