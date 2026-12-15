/**
 * microemu — Zero-dependency Web Serial ESP32 ROM Bootloader Flasher,
 * Serial Monitor, and Serial SD Card Bridge (microemu-sd & MicroPython Raw REPL).
 * Exposed on window.EspWebFlasher (and module.exports in Node for testing).
 */
(function (root) {
  'use strict';

  // ---- SLIP Framing Constants ----
  const SLIP_END = 0xC0;
  const SLIP_ESC = 0xDB;
  const SLIP_ESC_END = 0xDC;
  const SLIP_ESC_ESC = 0xDD;

  // ---- ESP32 ROM Bootloader Command Opcodes ----
  const ESP_FLASH_BEGIN = 0x02;
  const ESP_FLASH_DATA = 0x03;
  const ESP_FLASH_END = 0x04;
  const ESP_SYNC = 0x08;
  const ESP_READ_REG = 0x0A;
  const ESP_SPI_SET_PARAMS = 0x0B;
  const ESP_SPI_ATTACH = 0x0D;
  const ESP_CHANGE_BAUDRATE = 0x0F;
  const ESP_FLASH_DEFL_BEGIN = 0x10;
  const ESP_FLASH_DEFL_DATA = 0x11;
  const ESP_FLASH_DEFL_END = 0x12;

  const ESP_CHECKSUM_MAGIC = 0xEF;
  const CHIP_DETECT_MAGIC_REG_ADDR = 0x40001000;
  const FLASH_WRITE_SIZE = 0x400;       // 1 KB for uncompressed ROM
  const FLASH_DEFL_WRITE_SIZE = 0x400;  // 1 KB ROM-safe SLIP packet size (without RAM stub)
  const ESPRESSIF_USB_VID = 0x303A;

  const CHIP_TABLE = {
    0x00F01D83: { name: 'ESP32',    statusBytes: 2, usesEncryptedWord: false },
    0x000007C6: { name: 'ESP32-S2', statusBytes: 4, usesEncryptedWord: true },
    0x00000009: { name: 'ESP32-S3', statusBytes: 4, usesEncryptedWord: true },
    0x6921506F: { name: 'ESP32-C3', statusBytes: 4, usesEncryptedWord: true },
    0x1B31506F: { name: 'ESP32-C3', statusBytes: 4, usesEncryptedWord: true },
    0x4881606F: { name: 'ESP32-C3', statusBytes: 4, usesEncryptedWord: true },
    0x4361606F: { name: 'ESP32-C3', statusBytes: 4, usesEncryptedWord: true },
    0x2CE0806F: { name: 'ESP32-C6', statusBytes: 4, usesEncryptedWord: true },
    0xD7B73E80: { name: 'ESP32-H2', statusBytes: 4, usesEncryptedWord: true },
  };

  const FLASH_SIZE_MAP = {
    '1MB':  1 * 1024 * 1024,
    '2MB':  2 * 1024 * 1024,
    '4MB':  4 * 1024 * 1024,
    '8MB':  8 * 1024 * 1024,
    '16MB': 16 * 1024 * 1024,
    '32MB': 32 * 1024 * 1024,
  };

  const ROM_ERROR_NAMES = {
    0x05: 'Received message is invalid',
    0x06: 'Failed to act on received message',
    0x07: 'Invalid CRC in message',
    0x08: 'Flash write error',
    0x09: 'Flash read error',
    0x0A: 'Flash read length error',
    0x0B: 'Deflate error',
  };

  function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  function hex32(n) {
    return '0x' + ((n >>> 0).toString(16).padStart(8, '0'));
  }

  function hex8(n) {
    return '0x' + ((n & 0xFF).toString(16).padStart(2, '0'));
  }

  function packU32LE(words) {
    const out = new Uint8Array(words.length * 4);
    const dv = new DataView(out.buffer);
    for (let i = 0; i < words.length; i++) {
      dv.setUint32(i * 4, words[i] >>> 0, true);
    }
    return out;
  }

  function concatBytes(...arrays) {
    let total = 0;
    for (const a of arrays) total += a.length;
    const out = new Uint8Array(total);
    let pos = 0;
    for (const a of arrays) {
      out.set(a, pos);
      pos += a.length;
    }
    return out;
  }

  // ---- Safe Base64 Helpers (chunked, browser + Node compatible) ----
  function bytesToBase64(bytes) {
    const u8 = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
    if (typeof Buffer !== 'undefined' && typeof btoa === 'undefined') {
      return Buffer.from(u8.buffer, u8.byteOffset, u8.byteLength).toString('base64');
    }
    let bin = '';
    const step = 0x8000;
    for (let i = 0; i < u8.length; i += step) {
      bin += String.fromCharCode.apply(null, u8.subarray(i, Math.min(u8.length, i + step)));
    }
    return btoa(bin);
  }

  function base64ToBytes(b64) {
    const clean = String(b64 || '').replace(/\s+/g, '');
    if (!clean) return new Uint8Array(0);
    if (typeof Buffer !== 'undefined' && typeof atob === 'undefined') {
      const buf = Buffer.from(clean, 'base64');
      return new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
    }
    const bin = atob(clean);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) {
      out[i] = bin.charCodeAt(i);
    }
    return out;
  }

  function resolveFlashSizeBytes(size) {
    if (typeof size === 'number' && Number.isFinite(size) && size > 0) {
      return size >>> 0;
    }
    if (typeof size === 'string') {
      const key = size.trim().toUpperCase();
      if (FLASH_SIZE_MAP[key]) return FLASH_SIZE_MAP[key];
      const m = key.match(/^(\d+)\s*MB?$/);
      if (m) return parseInt(m[1], 10) * 1024 * 1024;
    }
    return FLASH_SIZE_MAP['16MB'];
  }

  // ---- Intel HEX Parser ----
  function isIntelHex(input) {
    if (typeof input === 'string') {
      const trimmed = input.trimStart();
      return trimmed.startsWith(':') && /^:[0-9a-fA-F]{10,}/.test(trimmed);
    }
    if (input instanceof Uint8Array && input.length >= 11) {
      let i = 0;
      while (i < input.length && (input[i] === 0x20 || input[i] === 0x09 || input[i] === 0x0A || input[i] === 0x0D)) {
        i++;
      }
      if (i >= input.length || input[i] !== 0x3A) return false;
      const sample = new TextDecoder('ascii', { fatal: false }).decode(input.subarray(i, Math.min(input.length, i + 64)));
      return /^:[0-9a-fA-F]{10,}/.test(sample);
    }
    return false;
  }

  /**
   * Parse Intel HEX text into sorted contiguous { address: number, data: Uint8Array } segments.
   * Supports record types: 00 (data), 01 (EOF), 02 (ext segment addr), 04 (ext linear addr),
   * and ignores 03/05 (start address records).
   */
  function parseIntelHex(text) {
    if (typeof text !== 'string') {
      throw new Error('parseIntelHex expects a string');
    }
    const lines = text.split(/\r?\n/);
    let baseAddr = 0;
    const rawChunks = [];
    let sawEof = false;

    for (let lineNo = 0; lineNo < lines.length; lineNo++) {
      const line = lines[lineNo].trim();
      if (!line) continue;
      if (!line.startsWith(':')) {
        throw new Error(`Intel HEX line ${lineNo + 1}: missing leading ':'`);
      }
      const hex = line.slice(1);
      if (hex.length < 10 || hex.length % 2 !== 0 || !/^[0-9a-fA-F]+$/.test(hex)) {
        throw new Error(`Intel HEX line ${lineNo + 1}: invalid hex record`);
      }

      const byteCount = parseInt(hex.slice(0, 2), 16);
      const expectedHexLen = (byteCount + 5) * 2;
      if (hex.length !== expectedHexLen) {
        throw new Error(`Intel HEX line ${lineNo + 1}: length mismatch (expected ${expectedHexLen} hex chars, got ${hex.length})`);
      }

      let sum = 0;
      const bytes = new Uint8Array(byteCount + 5);
      for (let i = 0; i < bytes.length; i++) {
        const b = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
        bytes[i] = b;
        sum = (sum + b) & 0xFF;
      }
      if (sum !== 0) {
        throw new Error(`Intel HEX line ${lineNo + 1}: checksum mismatch`);
      }

      const addr16 = (bytes[1] << 8) | bytes[2];
      const recType = bytes[3];
      const data = bytes.subarray(4, 4 + byteCount);

      if (recType === 0x00) {
        if (byteCount > 0) {
          const absAddr = (baseAddr + addr16) >>> 0;
          rawChunks.push({ address: absAddr, data: new Uint8Array(data) });
        }
      } else if (recType === 0x01) {
        sawEof = true;
        break;
      } else if (recType === 0x02) {
        if (byteCount !== 2) {
          throw new Error(`Intel HEX line ${lineNo + 1}: invalid type 02 length ${byteCount}`);
        }
        baseAddr = (((data[0] << 8) | data[1]) << 4) >>> 0;
      } else if (recType === 0x04) {
        if (byteCount !== 2) {
          throw new Error(`Intel HEX line ${lineNo + 1}: invalid type 04 length ${byteCount}`);
        }
        baseAddr = (((data[0] << 8) | data[1]) << 16) >>> 0;
      } else if (recType === 0x03 || recType === 0x05) {
        // Start segment / linear address — ignore
      } else {
        throw new Error(`Intel HEX line ${lineNo + 1}: unsupported record type 0x${recType.toString(16)}`);
      }
    }

    if (rawChunks.length === 0) {
      throw new Error(sawEof ? 'Intel HEX file contains no data records' : 'No valid Intel HEX data found');
    }

    rawChunks.sort((a, b) => a.address - b.address);

    const segments = [];
    let groupStart = rawChunks[0].address;
    let groupParts = [rawChunks[0].data];
    let groupEnd = groupStart + rawChunks[0].data.length;

    for (let i = 1; i < rawChunks.length; i++) {
      const c = rawChunks[i];
      if (c.address === groupEnd) {
        groupParts.push(c.data);
        groupEnd += c.data.length;
      } else if (c.address < groupEnd) {
        const merged = concatBytes(...groupParts);
        const rel = c.address - groupStart;
        const needed = Math.max(merged.length, rel + c.data.length);
        const nextBuf = new Uint8Array(needed);
        nextBuf.set(merged, 0);
        nextBuf.set(c.data, rel);
        groupParts = [nextBuf];
        groupEnd = groupStart + nextBuf.length;
      } else {
        segments.push({ address: groupStart, data: concatBytes(...groupParts) });
        groupStart = c.address;
        groupParts = [c.data];
        groupEnd = groupStart + c.data.length;
      }
    }
    segments.push({ address: groupStart, data: concatBytes(...groupParts) });
    return segments;
  }

  // ---- SLIP Framing ----
  function slipEncode(payload) {
    const out = new Uint8Array(payload.length * 2 + 2);
    let p = 0;
    out[p++] = SLIP_END;
    for (let i = 0; i < payload.length; i++) {
      const b = payload[i];
      if (b === SLIP_END) {
        out[p++] = SLIP_ESC;
        out[p++] = SLIP_ESC_END;
      } else if (b === SLIP_ESC) {
        out[p++] = SLIP_ESC;
        out[p++] = SLIP_ESC_ESC;
      } else {
        out[p++] = b;
      }
    }
    out[p++] = SLIP_END;
    return out.subarray(0, p);
  }

  class SlipDecoder {
    constructor() {
      this.reset();
    }

    reset() {
      this._inFrame = false;
      this._escaping = false;
      this._buf = [];
    }

    push(chunk) {
      const frames = [];
      for (let i = 0; i < chunk.length; i++) {
        const b = chunk[i];
        if (b === SLIP_END) {
          if (this._inFrame && this._buf.length > 0) {
            frames.push(new Uint8Array(this._buf));
          }
          this._buf = [];
          this._escaping = false;
          this._inFrame = true;
          continue;
        }
        if (!this._inFrame) continue;
        if (this._escaping) {
          this._escaping = false;
          if (b === SLIP_ESC_END) {
            this._buf.push(SLIP_END);
          } else if (b === SLIP_ESC_ESC) {
            this._buf.push(SLIP_ESC);
          } else {
            this._buf = [];
            this._inFrame = false;
          }
        } else if (b === SLIP_ESC) {
          this._escaping = true;
        } else {
          this._buf.push(b);
        }
      }
      return frames;
    }
  }

  // ---- ESP ROM Packet & Checksum ----
  function espChecksum(data) {
    let cksum = ESP_CHECKSUM_MAGIC;
    for (let i = 0; i < data.length; i++) {
      cksum ^= data[i];
    }
    return cksum >>> 0;
  }

  function buildPacket(op, payload, checksum = 0) {
    const data = payload || new Uint8Array(0);
    const pkt = new Uint8Array(8 + data.length);
    const dv = new DataView(pkt.buffer);
    pkt[0] = 0x00;
    pkt[1] = op & 0xFF;
    dv.setUint16(2, data.length, true);
    dv.setUint32(4, checksum >>> 0, true);
    if (data.length > 0) pkt.set(data, 8);
    return pkt;
  }

  function parseResponse(frame, statusBytes = 4) {
    if (!frame || frame.length < 8) return null;
    if (frame[0] !== 0x01) return null;
    const dv = new DataView(frame.buffer, frame.byteOffset, frame.byteLength);
    const op = frame[1];
    const size = dv.getUint16(2, true);
    const value = dv.getUint32(4, true);
    const body = frame.subarray(8, Math.min(frame.length, 8 + size));

    const sb = body.length >= statusBytes ? statusBytes : (body.length >= 2 ? 2 : 0);
    let status = 0;
    let error = 0;
    let data = body;
    if (sb >= 2) {
      const idx = body.length - sb;
      status = body[idx];
      error = body[idx + 1];
      data = body.subarray(0, idx);
    }
    return { op, size, value, data, status, error, rawBody: body };
  }

  async function deflateZlib(bytes) {
    if (typeof CompressionStream === 'undefined') {
      throw new Error('CompressionStream is not available in this browser');
    }
    const cs = new CompressionStream('deflate');
    const writer = cs.writable.getWriter();
    const writePromise = writer.write(bytes).then(() => writer.close());
    const readPromise = new Response(cs.readable).arrayBuffer();
    const [, compressedBuf] = await Promise.all([writePromise, readPromise]);
    return new Uint8Array(compressedBuf);
  }

  // ---- Serial SD Bridge Protocol Parsers ----
  function parseMicroemuSdLine(line) {
    if (typeof line !== 'string') return null;
    const idx = line.indexOf('@SD ');
    if (idx === -1) return null;
    const jsonText = line.slice(idx + 4).trim();
    if (!jsonText.startsWith('{')) return null;
    try {
      return JSON.parse(jsonText);
    } catch (_) {
      return null;
    }
  }

  function parseMicroPythonRawOutput(rawText) {
    // Expected format: OK<stdout>\x04<stderr>\x04>
    const okIdx = rawText.indexOf('OK');
    if (okIdx === -1) {
      throw new Error('MicroPython Raw REPL did not return OK acknowledgement');
    }
    const rest = rawText.slice(okIdx + 2);
    const eot1 = rest.indexOf('\x04');
    if (eot1 === -1) {
      throw new Error('Incomplete MicroPython Raw REPL stdout response');
    }
    const stdout = rest.slice(0, eot1);
    const afterStdout = rest.slice(eot1 + 1);
    const eot2 = afterStdout.indexOf('\x04');
    const stderr = eot2 === -1 ? afterStdout : afterStdout.slice(0, eot2);
    if (stderr.trim()) {
      throw new Error(`MicroPython error: ${stderr.trim()}`);
    }
    return stdout;
  }

  function sanitizeSdPath(p) {
    let s = String(p || '/').trim();
    if (!s.startsWith('/')) s = '/' + s;
    s = s.replace(/\/+/g, '/');
    if (s.length > 1 && s.endsWith('/')) s = s.slice(0, -1);
    return s;
  }

  // ---- Exclusive Stream Helper for Serial SD Transactions ----
  class ExclusiveSerialSession {
    constructor(client) {
      this.client = client;
      this._reader = null;
      this._decoder = new TextDecoder('utf-8', { fatal: false });
      this._textBuf = '';
      this._closed = false;
    }

    start() {
      if (!this.client.port || !this.client.port.readable) {
        throw new Error('Serial port is not readable');
      }
      this._reader = this.client.port.readable.getReader();
    }

    async stop() {
      this._closed = true;
      if (this._reader) {
        const r = this._reader;
        this._reader = null;
        try { await r.cancel(); } catch (_) {}
        try { r.releaseLock(); } catch (_) {}
      }
    }

    async writeText(str) {
      return this.client.writeText(str);
    }

    async writeBytes(u8) {
      return this.client.writeBytes(u8);
    }

    async _readChunkWithTimeout(timeoutMs) {
      if (!this._reader || this._closed) {
        throw new Error('Serial session closed');
      }
      let timer = null;
      try {
        const res = await Promise.race([
          this._reader.read(),
          new Promise((_, reject) => {
            timer = setTimeout(() => reject(new Error(`Serial timeout (${timeoutMs} ms)`)), timeoutMs);
          }),
        ]);
        if (res.done) throw new Error('Serial stream ended');
        return res.value || new Uint8Array(0);
      } finally {
        if (timer) clearTimeout(timer);
      }
    }

    async drain(quietMs = 80) {
      this._textBuf = '';
      const deadline = Date.now() + quietMs;
      while (Date.now() < deadline) {
        const rem = Math.max(15, deadline - Date.now());
        try {
          await this._readChunkWithTimeout(rem);
        } catch (_) {
          break;
        }
      }
      this._textBuf = '';
    }

    async readUntil(marker, timeoutMs = 4000) {
      const deadline = Date.now() + timeoutMs;
      while (true) {
        const idx = this._textBuf.indexOf(marker);
        if (idx !== -1) {
          const end = idx + marker.length;
          const out = this._textBuf.slice(0, end);
          this._textBuf = this._textBuf.slice(end);
          return out;
        }
        const rem = deadline - Date.now();
        if (rem <= 0) {
          throw new Error(`Timed out waiting for "${marker.replace(/\x04/g, '<EOT>')}"`);
        }
        const chunk = await this._readChunkWithTimeout(rem);
        this._textBuf += this._decoder.decode(chunk, { stream: true });
      }
    }

    async readLine(timeoutMs = 4000) {
      const deadline = Date.now() + timeoutMs;
      while (true) {
        const m = this._textBuf.match(/\r\n|\n|\r/);
        if (m) {
          const line = this._textBuf.slice(0, m.index);
          this._textBuf = this._textBuf.slice(m.index + m[0].length);
          return line;
        }
        const rem = deadline - Date.now();
        if (rem <= 0) {
          throw new Error(`Timed out waiting for serial line (${timeoutMs} ms)`);
        }
        const chunk = await this._readChunkWithTimeout(rem);
        this._textBuf += this._decoder.decode(chunk, { stream: true });
      }
    }
  }

  // ---- Main Web Serial Flasher, Monitor & SD Bridge Controller ----
  class EspSerialClient {
    constructor(options = {}) {
      this.port = null;
      this.isOpen = false;
      this.currentBaud = 115200;
      this.chip = null;
      this.mode = 'idle'; // 'idle' | 'flashing' | 'monitoring' | 'sd-bridge'

      this._reader = null;
      this._readLoopPromise = null;
      this._stopMonitorFlag = false;
      this._writeChain = Promise.resolve();
      this._slipDecoder = new SlipDecoder();
      this._frameQueue = [];
      this._frameWaiter = null;
      this._sdLock = Promise.resolve();

      this.onLog = options.onLog || (() => {});
      this.onProgress = options.onProgress || (() => {});
      this.onSerialData = options.onSerialData || (() => {});
      this.onSerialLine = options.onSerialLine || (() => {});
      this.onStateChange = options.onStateChange || (() => {});
    }

    static isSupported() {
      return typeof navigator !== 'undefined' && 'serial' in navigator;
    }

    _emitState() {
      try {
        this.onStateChange({
          connected: !!this.port,
          open: this.isOpen,
          mode: this.mode,
          baud: this.currentBaud,
          chip: this.chip ? this.chip.name : null,
          info: this.getPortInfo(),
        });
      } catch (_) {}
    }

    getPortInfo() {
      if (!this.port || typeof this.port.getInfo !== 'function') return null;
      try {
        return this.port.getInfo() || {};
      } catch (_) {
        return {};
      }
    }

    isNativeUsbJtag() {
      const info = this.getPortInfo();
      return info && info.usbVendorId === ESPRESSIF_USB_VID;
    }

    async requestPort() {
      if (!EspSerialClient.isSupported()) {
        throw new Error('Web Serial API is not supported in this browser. Use Chrome/Edge over localhost or HTTPS.');
      }
      if (this.port) {
        await this.disconnect();
      }
      const port = await navigator.serial.requestPort();
      this.port = port;
      this.chip = null;
      const info = this.getPortInfo();
      const vidPid = info && info.usbVendorId
        ? `VID:0x${info.usbVendorId.toString(16).padStart(4, '0')} PID:0x${(info.usbProductId || 0).toString(16).padStart(4, '0')}`
        : 'Serial Port';
      this.onLog(`Selected port (${vidPid}${this.isNativeUsbJtag() ? ' — Espressif USB-Serial/JTAG' : ''})`);
      this._emitState();
      return port;
    }

    async openPort(baudRate = 115200) {
      if (!this.port) {
        throw new Error('No serial port selected');
      }
      if (this.isOpen && this.currentBaud === baudRate) {
        return;
      }
      if (this.isOpen) {
        await this.closePort();
      }
      await this.port.open({ baudRate, bufferSize: 65536 });
      this.isOpen = true;
      this.currentBaud = baudRate;
      this._emitState();
    }

    async _releaseReader() {
      this._stopMonitorFlag = true;
      const reader = this._reader;
      if (reader) {
        try {
          await reader.cancel();
        } catch (_) {}
      }
      if (this._readLoopPromise) {
        try {
          await this._readLoopPromise;
        } catch (_) {}
        this._readLoopPromise = null;
      }
      if (this._reader) {
        try {
          this._reader.releaseLock();
        } catch (_) {}
        this._reader = null;
      }
      if (this._frameWaiter) {
        const w = this._frameWaiter;
        this._frameWaiter = null;
        w.reject(new Error('Serial reader closed'));
      }
      this._frameQueue = [];
      this._slipDecoder.reset();
    }

    async closePort() {
      await this._releaseReader();
      await this._writeChain.catch(() => {});
      if (this.port && this.isOpen) {
        try {
          await this.port.close();
        } catch (err) {
          this.onLog(`Port close note: ${err.message || err}`);
        }
      }
      this.isOpen = false;
      this.mode = 'idle';
      this._emitState();
    }

    async reopenPort(baudRate) {
      await this.closePort();
      await sleep(50);
      await this.openPort(baudRate);
    }

    async disconnect() {
      await this.closePort();
      this.port = null;
      this.chip = null;
      this.mode = 'idle';
      this._emitState();
    }

    async writeBytes(u8) {
      if (!this.port || !this.isOpen || !this.port.writable) {
        throw new Error('Serial port is not open for writing');
      }
      const data = u8 instanceof Uint8Array ? u8 : new Uint8Array(u8);
      const task = this._writeChain.then(async () => {
        if (!this.port || !this.isOpen || !this.port.writable) {
          throw new Error('Serial port closed before write');
        }
        const writer = this.port.writable.getWriter();
        try {
          await writer.write(data);
        } finally {
          try {
            writer.releaseLock();
          } catch (_) {}
        }
      });
      this._writeChain = task.catch(() => {});
      return task;
    }

    async writeText(str) {
      return this.writeBytes(new TextEncoder().encode(str));
    }

    // ---- Reset Strategies ----
    async _setSignals(dtr, rts) {
      if (!this.port || !this.isOpen) return;
      await this.port.setSignals({
        dataTerminalReady: !!dtr,
        requestToSend: !!rts,
      });
    }

    async enterBootloader(resetMode = 'auto') {
      let mode = resetMode || 'auto';
      if (mode === 'auto') {
        mode = this.isNativeUsbJtag() ? 'usb-jtag' : 'classic';
      }
      this.onLog(`Entering ROM bootloader (reset strategy: ${mode})...`);

      if (mode === 'manual') {
        this.onLog('Manual mode: ensure BOOT button is held while resetting the chip.');
        return;
      }

      if (mode === 'usb-jtag') {
        await this._setSignals(false, false);
        await sleep(100);
        await this._setSignals(true, false);
        await sleep(100);
        await this._setSignals(false, true);
        await sleep(100);
        await this._setSignals(false, false);
        await sleep(50);
      } else {
        await this._setSignals(false, true);
        await sleep(100);
        await this._setSignals(true, false);
        await sleep(50);
        await this._setSignals(false, false);
        await sleep(50);
      }
    }

    async hardReset(baudRate) {
      if (!this.port) throw new Error('No serial port connected');
      if (!this.isOpen) {
        await this.openPort(baudRate || this.currentBaud || 115200);
      }
      this.onLog('Performing hard reset (DTR=0, RTS=1 -> RTS=0)...');
      await this._setSignals(false, true);
      await sleep(100);
      await this._setSignals(false, false);
      await sleep(50);
    }

    // ---- SLIP Frame Reader Loop (for Bootloader Mode) ----
    _startSlipReader() {
      if (!this.port || !this.port.readable) {
        throw new Error('Serial port is not readable');
      }
      this._slipDecoder.reset();
      this._frameQueue = [];
      this._stopMonitorFlag = false;

      const reader = this.port.readable.getReader();
      this._reader = reader;

      this._readLoopPromise = (async () => {
        try {
          while (!this._stopMonitorFlag) {
            const { value, done } = await reader.read();
            if (done) break;
            if (value && value.length > 0) {
              const frames = this._slipDecoder.push(value);
              for (const f of frames) {
                if (this._frameWaiter) {
                  const w = this._frameWaiter;
                  this._frameWaiter = null;
                  w.resolve(f);
                } else {
                  this._frameQueue.push(f);
                }
              }
            }
          }
        } catch (err) {
          if (!this._stopMonitorFlag && this._frameWaiter) {
            const w = this._frameWaiter;
            this._frameWaiter = null;
            w.reject(err);
          }
        } finally {
          try {
            reader.releaseLock();
          } catch (_) {}
          if (this._reader === reader) {
            this._reader = null;
          }
        }
      })();
    }

    _readSlipFrame(timeoutMs) {
      if (this._frameQueue.length > 0) {
        return Promise.resolve(this._frameQueue.shift());
      }
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          if (this._frameWaiter === waiter) {
            this._frameWaiter = null;
          }
          reject(new Error(`Timed out waiting for ROM response (${timeoutMs} ms)`));
        }, timeoutMs);

        const waiter = {
          resolve: (frame) => {
            clearTimeout(timer);
            resolve(frame);
          },
          reject: (err) => {
            clearTimeout(timer);
            reject(err);
          },
        };
        this._frameWaiter = waiter;
      });
    }

    async _sendCommand(op, payload, checksum = 0, timeoutMs = 3000) {
      const pkt = buildPacket(op, payload, checksum);
      const encoded = slipEncode(pkt);
      await this.writeBytes(encoded);

      const statusBytes = this.chip ? this.chip.statusBytes : 4;
      const deadline = Date.now() + timeoutMs;

      while (true) {
        const remaining = deadline - Date.now();
        if (remaining <= 0) {
          throw new Error(`Timed out waiting for response to opcode ${hex8(op)}`);
        }
        const frame = await this._readSlipFrame(remaining);
        const resp = parseResponse(frame, statusBytes);
        if (!resp) continue;
        if (resp.op !== op) continue;
        if (op !== ESP_SYNC && resp.status !== 0) {
          const errMsg = ROM_ERROR_NAMES[resp.error] || `code ${hex8(resp.error)}`;
          throw new Error(`ROM command ${hex8(op)} failed: ${errMsg} (status=${hex8(resp.status)})`);
        }
        return resp;
      }
    }

    async _sync(resetMode = 'auto') {
      const syncPayload = new Uint8Array(36);
      syncPayload[0] = 0x07;
      syncPayload[1] = 0x07;
      syncPayload[2] = 0x12;
      syncPayload[3] = 0x20;
      syncPayload.fill(0x55, 4);

      const maxAttempts = 12;
      let lastErr = null;

      for (let attempt = 1; attempt <= maxAttempts; attempt++) {
        this._frameQueue = [];
        try {
          this.onProgress({
            phase: 'sync',
            percent: Math.round((attempt / maxAttempts) * 10),
            writtenBytes: 0,
            totalBytes: 0,
            message: `Syncing with ESP32 ROM bootloader (${attempt}/${maxAttempts})...`,
          });
          await this._sendCommand(ESP_SYNC, syncPayload, 0, 250);
          for (let d = 0; d < 7; d++) {
            try {
              await this._readSlipFrame(60);
            } catch (_) {
              break;
            }
          }
          this._frameQueue = [];
          this.onLog(`ROM bootloader synced on attempt ${attempt}.`);
          return;
        } catch (err) {
          lastErr = err;
          if (attempt === 6 && resetMode !== 'manual') {
            this.onLog('Retrying bootloader reset pulse...');
            await this.enterBootloader(resetMode);
          } else {
            await sleep(80);
          }
        }
      }
      throw new Error(`Failed to sync with ESP32 ROM bootloader after ${maxAttempts} attempts: ${lastErr ? lastErr.message : 'no response'}`);
    }

    async _detectChip() {
      const resp = await this._sendCommand(ESP_READ_REG, packU32LE([CHIP_DETECT_MAGIC_REG_ADDR]), 0, 2000);
      const magic = resp.value >>> 0;
      const known = CHIP_TABLE[magic];
      if (known) {
        this.chip = { ...known, magic };
      } else {
        this.chip = {
          name: `ESP32-Family (${hex32(magic)})`,
          statusBytes: 4,
          usesEncryptedWord: true,
          magic,
        };
      }
      this.onLog(`Detected chip: ${this.chip.name} (magic=${hex32(magic)})`);
      this._emitState();
      return this.chip;
    }

    async _spiAttachAndConfig(flashSize) {
      await this._sendCommand(ESP_SPI_ATTACH, new Uint8Array(8), 0, 3000);
      const totalBytes = resolveFlashSizeBytes(flashSize);
      const params = packU32LE([0, totalBytes, 65536, 4096, 256, 0xFFFF]);
      await this._sendCommand(ESP_SPI_SET_PARAMS, params, 0, 3000);
      this.onLog(`Configured SPI flash: ${(totalBytes / (1024 * 1024)).toFixed(0)} MB`);
    }

    async _changeBaudrate(newBaud) {
      if (!newBaud || newBaud === this.currentBaud) return;
      if (this.isNativeUsbJtag()) {
        this.onLog('Native USB-Serial/JTAG detected; skipping UART baud switch (full USB speed active).');
        return;
      }
      this.onLog(`Switching flash baud rate: ${this.currentBaud} -> ${newBaud}...`);
      await this._sendCommand(ESP_CHANGE_BAUDRATE, packU32LE([newBaud, 0]), 0, 2000);
      await sleep(50);
      await this.reopenPort(newBaud);
      await sleep(50);
      this._startSlipReader();
      this.onLog(`Baud rate switched to ${newBaud}.`);
    }

    async _flashSegmentCompressed(segment, segIndex, segCount, progressCtx) {
      const { address, data } = segment;
      this.onLog(`Compressing segment ${segIndex + 1}/${segCount} (${data.length} bytes @ ${hex32(address)})...`);
      const compressed = await deflateZlib(data);
      const ratio = ((1 - compressed.length / Math.max(1, data.length)) * 100).toFixed(1);
      this.onLog(`Compressed ${data.length} -> ${compressed.length} bytes (${ratio}% smaller)`);

      const blockSize = FLASH_DEFL_WRITE_SIZE;
      const numBlocks = Math.ceil(compressed.length / blockSize);
      const eraseSize = Math.ceil(data.length / blockSize) * blockSize;

      const beginWords = this.chip && this.chip.usesEncryptedWord
        ? [eraseSize, numBlocks, blockSize, address, 0]
        : [eraseSize, numBlocks, blockSize, address];

      const eraseTimeoutMs = Math.min(90000, Math.max(15000, Math.ceil(eraseSize / 1024) * 25));
      this.onProgress({
        phase: 'erase',
        percent: Math.round(10 + (progressCtx.writtenBytes / Math.max(1, progressCtx.totalBytes)) * 85),
        writtenBytes: progressCtx.writtenBytes,
        totalBytes: progressCtx.totalBytes,
        message: `Erasing flash at ${hex32(address)} (${(eraseSize / 1024).toFixed(1)} KB)...`,
      });
      await this._sendCommand(ESP_FLASH_DEFL_BEGIN, packU32LE(beginWords), 0, eraseTimeoutMs);

      const startMs = performance.now();
      let segWireSent = 0;

      for (let seq = 0; seq < numBlocks; seq++) {
        const start = seq * blockSize;
        const end = Math.min(start + blockSize, compressed.length);
        const chunk = compressed.subarray(start, end);
        const header = packU32LE([chunk.length, seq, 0, 0]);
        const payload = concatBytes(header, chunk);
        const cksum = espChecksum(chunk);

        await this._sendCommand(ESP_FLASH_DEFL_DATA, payload, cksum, 8000);
        segWireSent += chunk.length;

        const approxUncompressed = Math.min(
          data.length,
          Math.round((segWireSent / Math.max(1, compressed.length)) * data.length)
        );
        const overallWritten = progressCtx.writtenBytes + approxUncompressed;
        const elapsedSec = Math.max(0.001, (performance.now() - startMs) / 1000);
        const kbps = (segWireSent / 1024 / elapsedSec).toFixed(1);
        const pct = Math.min(98, Math.round(10 + (overallWritten / Math.max(1, progressCtx.totalBytes)) * 86));

        this.onProgress({
          phase: 'flash',
          percent: pct,
          writtenBytes: overallWritten,
          totalBytes: progressCtx.totalBytes,
          speedKbps: parseFloat(kbps),
          message: `Flashing compressed seg ${segIndex + 1}/${segCount} (${seq + 1}/${numBlocks}) — ${kbps} KB/s`,
        });
      }

      progressCtx.writtenBytes += data.length;
    }

    async _flashSegmentUncompressed(segment, segIndex, segCount, progressCtx) {
      const { address, data } = segment;
      const blockSize = FLASH_WRITE_SIZE;
      const paddedLen = Math.ceil(data.length / blockSize) * blockSize;
      const padded = new Uint8Array(paddedLen);
      padded.fill(0xFF);
      padded.set(data, 0);

      const numBlocks = paddedLen / blockSize;
      const beginWords = this.chip && this.chip.usesEncryptedWord
        ? [paddedLen, numBlocks, blockSize, address, 0]
        : [paddedLen, numBlocks, blockSize, address];

      const eraseTimeoutMs = Math.min(90000, Math.max(15000, Math.ceil(paddedLen / 1024) * 25));
      this.onProgress({
        phase: 'erase',
        percent: Math.round(10 + (progressCtx.writtenBytes / Math.max(1, progressCtx.totalBytes)) * 85),
        writtenBytes: progressCtx.writtenBytes,
        totalBytes: progressCtx.totalBytes,
        message: `Erasing flash at ${hex32(address)} (${(paddedLen / 1024).toFixed(1)} KB)...`,
      });
      await this._sendCommand(ESP_FLASH_BEGIN, packU32LE(beginWords), 0, eraseTimeoutMs);

      const startMs = performance.now();
      for (let seq = 0; seq < numBlocks; seq++) {
        const start = seq * blockSize;
        const chunk = padded.subarray(start, start + blockSize);
        const header = packU32LE([chunk.length, seq, 0, 0]);
        const payload = concatBytes(header, chunk);
        const cksum = espChecksum(chunk);

        await this._sendCommand(ESP_FLASH_DATA, payload, cksum, 8000);

        const segWritten = Math.min(data.length, (seq + 1) * blockSize);
        const overallWritten = progressCtx.writtenBytes + segWritten;
        const elapsedSec = Math.max(0.001, (performance.now() - startMs) / 1000);
        const kbps = (((seq + 1) * blockSize) / 1024 / elapsedSec).toFixed(1);
        const pct = Math.min(98, Math.round(10 + (overallWritten / Math.max(1, progressCtx.totalBytes)) * 86));

        this.onProgress({
          phase: 'flash',
          percent: pct,
          writtenBytes: overallWritten,
          totalBytes: progressCtx.totalBytes,
          speedKbps: parseFloat(kbps),
          message: `Flashing raw seg ${segIndex + 1}/${segCount} (${seq + 1}/${numBlocks}) — ${kbps} KB/s`,
        });
      }

      progressCtx.writtenBytes += data.length;
    }

    async flash(opts = {}) {
      if (!this.port) {
        throw new Error('No serial port connected. Connect a port first.');
      }

      let segments = opts.segments;
      if (!segments) {
        if (opts.firmware === undefined || opts.firmware === null) {
          throw new Error('No firmware data provided');
        }
        if (typeof opts.firmware === 'string') {
          segments = parseIntelHex(opts.firmware);
        } else {
          const bytes = opts.firmware instanceof Uint8Array
            ? opts.firmware
            : new Uint8Array(opts.firmware);
          if (isIntelHex(bytes)) {
            segments = parseIntelHex(new TextDecoder('utf-8').decode(bytes));
          } else {
            segments = [{ address: (opts.offset || 0) >>> 0, data: bytes }];
          }
        }
      }

      if (!segments.length) {
        throw new Error('Firmware contains no segments to flash');
      }

      const resetMode = opts.resetMode || 'auto';
      const flashSize = opts.flashSize || '16MB';
      const flashBaud = opts.flashBaud || 460800;
      const canCompress = typeof CompressionStream !== 'undefined';
      const useCompress = (opts.compress !== false) && canCompress;
      const resetAfter = opts.resetAfter !== false;

      if (opts.compress !== false && !canCompress) {
        this.onLog('CompressionStream unavailable; falling back to uncompressed ROM flashing.');
      }

      await this.stopMonitor();

      this.mode = 'flashing';
      this._emitState();

      const totalBytes = segments.reduce((acc, s) => acc + s.data.length, 0);
      const t0 = performance.now();

      try {
        this.onProgress({
          phase: 'connect',
          percent: 2,
          writtenBytes: 0,
          totalBytes,
          message: 'Opening serial port at 115200 baud...',
        });

        if (!this.isOpen || this.currentBaud !== 115200) {
          await this.reopenPort(115200);
        }

        await this.enterBootloader(resetMode);
        this._startSlipReader();

        await this._sync(resetMode);
        await this._detectChip();
        await this._spiAttachAndConfig(flashSize);

        if (flashBaud && flashBaud !== 115200) {
          await this._changeBaudrate(flashBaud);
        }

        const progressCtx = { writtenBytes: 0, totalBytes };
        for (let i = 0; i < segments.length; i++) {
          if (useCompress) {
            await this._flashSegmentCompressed(segments[i], i, segments.length, progressCtx);
          } else {
            await this._flashSegmentUncompressed(segments[i], i, segments.length, progressCtx);
          }
        }

        this.onProgress({
          phase: 'finish',
          percent: 99,
          writtenBytes: totalBytes,
          totalBytes,
          message: 'Finalizing flash write...',
        });
        const endOp = useCompress ? ESP_FLASH_DEFL_END : ESP_FLASH_END;
        try {
          await this._sendCommand(endOp, packU32LE([1]), 0, 3000);
        } catch (err) {
          this.onLog(`FLASH_END note: ${err.message}`);
        }

        await this._releaseReader();

        if (resetAfter) {
          await this.hardReset();
        }

        const elapsed = ((performance.now() - t0) / 1000).toFixed(2);
        this.onLog(`Flash complete: ${(totalBytes / 1024).toFixed(1)} KB in ${elapsed}s.`);
        this.onProgress({
          phase: 'done',
          percent: 100,
          writtenBytes: totalBytes,
          totalBytes,
          message: `Flashed ${(totalBytes / 1024).toFixed(1)} KB in ${elapsed}s`,
        });

        this.mode = 'idle';
        this._emitState();
        return { chip: this.chip, totalBytes, elapsedSec: parseFloat(elapsed) };
      } catch (err) {
        await this._releaseReader();
        this.mode = 'idle';
        this._emitState();
        this.onProgress({
          phase: 'error',
          percent: 0,
          writtenBytes: 0,
          totalBytes,
          message: `Flash error: ${err.message || err}`,
        });
        throw err;
      }
    }

    // ---- Serial Monitor (UTF-8 Streaming Reader) ----
    async startMonitor(baudRate = 115200) {
      if (!this.port) {
        throw new Error('No serial port connected');
      }
      await this.stopMonitor();

      if (!this.isOpen || this.currentBaud !== baudRate) {
        await this.reopenPort(baudRate);
      }

      if (!this.port.readable) {
        throw new Error('Serial port is not readable');
      }

      this._stopMonitorFlag = false;
      this.mode = 'monitoring';
      this._emitState();
      this.onLog(`Serial monitor started at ${baudRate} baud.`);

      const reader = this.port.readable.getReader();
      this._reader = reader;
      const decoder = new TextDecoder('utf-8', { fatal: false });
      let lineBuf = '';

      this._readLoopPromise = (async () => {
        try {
          while (!this._stopMonitorFlag) {
            const { value, done } = await reader.read();
            if (done) break;
            if (!value || value.length === 0) continue;

            const text = decoder.decode(value, { stream: true });
            if (text) {
              try { this.onSerialData(text); } catch (_) {}

              lineBuf += text;
              const parts = lineBuf.split(/\r\n|\n|\r/);
              lineBuf = parts.pop() || '';
              for (const line of parts) {
                try { this.onSerialLine(line); } catch (_) {}
              }
            }
          }
          const tail = decoder.decode();
          if (tail) lineBuf += tail;
          if (lineBuf.length > 0) {
            try { this.onSerialLine(lineBuf); } catch (_) {}
          }
        } catch (err) {
          if (!this._stopMonitorFlag) {
            this.onLog(`Serial monitor read error: ${err.message || err}`);
          }
        } finally {
          try { reader.releaseLock(); } catch (_) {}
          if (this._reader === reader) {
            this._reader = null;
          }
          if (this.mode === 'monitoring') {
            this.mode = 'idle';
            this._emitState();
          }
        }
      })();
    }

    async stopMonitor() {
      if (this._reader || this._readLoopPromise) {
        await this._releaseReader();
      }
      if (this.mode === 'monitoring') {
        this.mode = 'idle';
        this._emitState();
        this.onLog('Serial monitor stopped.');
      }
    }

    // ---- Exclusive Serial Transaction (Safely Pauses/Resumes Monitor) ----
    async runSerialTransaction(fn, baudRate) {
      if (!this.port) {
        throw new Error('Connect a Web Serial port first.');
      }
      if (this.mode === 'flashing') {
        throw new Error('Cannot access SD bridge while flashing.');
      }

      const prevLock = this._sdLock;
      let releaseLock;
      this._sdLock = new Promise((r) => { releaseLock = r; });
      await prevLock.catch(() => {});

      const wasMonitoring = (this.mode === 'monitoring');
      const targetBaud = baudRate || this.currentBaud || 115200;
      const session = new ExclusiveSerialSession(this);

      try {
        if (wasMonitoring) {
          await this._releaseReader();
        }
        if (!this.isOpen) {
          await this.openPort(targetBaud);
        }
        this.mode = 'sd-bridge';
        this._emitState();

        session.start();
        return await fn(session);
      } finally {
        await session.stop();
        this.mode = 'idle';
        this._emitState();
        if (wasMonitoring && this.port && this.isOpen) {
          try {
            await this.startMonitor(this.currentBaud);
          } catch (err) {
            this.onLog(`Failed to resume monitor: ${err.message || err}`);
          }
        }
        releaseLock();
      }
    }

    // ---- Serial SD Bridge: microemu-sd JSON-line protocol ----
    async _sdMicroemuRpc(session, cmdLine, timeoutMs = 6000) {
      await session.writeText(cmdLine + '\n');
      const deadline = Date.now() + timeoutMs;
      while (true) {
        const rem = deadline - Date.now();
        if (rem <= 0) {
          throw new Error(`No @SD JSON reply for "${cmdLine.split(' ').slice(0, 3).join(' ')}". Ensure firmware supports microemu-sd protocol.`);
        }
        const line = await session.readLine(rem);
        const parsed = parseMicroemuSdLine(line);
        if (parsed) return parsed;
        // Forward non-@SD firmware log lines to monitor callback so nothing is lost
        if (line.trim()) {
          try { this.onSerialLine(line); } catch (_) {}
        }
      }
    }

    // ---- Serial SD Bridge: MicroPython Raw REPL helpers ----
    async _mpyEnterRawRepl(session) {
      // Interrupt running program (Ctrl-C x2) and enter raw REPL (Ctrl-A)
      await session.writeBytes(new Uint8Array([0x03, 0x03]));
      await sleep(120);
      await session.drain(80);
      await session.writeBytes(new Uint8Array([0x01]));
      await session.readUntil('raw REPL; CTRL-B to exit\r\n>', 3000);
    }

    async _mpyExec(session, pyCode, timeoutMs = 8000) {
      await session.writeText(pyCode);
      await session.writeBytes(new Uint8Array([0x04])); // Ctrl-D executes
      const raw = await session.readUntil('\x04>', timeoutMs);
      return parseMicroPythonRawOutput(raw);
    }

    async _mpyExitRawRepl(session) {
      try {
        await session.writeBytes(new Uint8Array([0x02])); // Ctrl-B returns to friendly REPL
        await sleep(40);
      } catch (_) {}
    }

    // ---- Unified Serial SD Operations (protocol: 'microemu-sd' | 'micropython') ----
    async sdList(protocol, path, baudRate) {
      const target = sanitizeSdPath(path);
      return this.runSerialTransaction(async (session) => {
        if (protocol === 'micropython') {
          await this._mpyEnterRawRepl(session);
          try {
            const py = `import os,json\np=${JSON.stringify(target)}\nout=[]\nfor n in sorted(os.listdir(p)):\n fp=(p.rstrip('/')+'/'+n)\n st=os.stat(fp)\n isd=(st[0]&0x4000)!=0\n out.append({'name':n,'path':fp,'is_dir':isd,'size':0 if isd else st[6]})\nprint(json.dumps(out))`;
            const stdout = await this._mpyExec(session, py, 8000);
            const entries = JSON.parse(stdout.trim() || '[]');
            return { path: target, entries };
          } finally {
            await this._mpyExitRawRepl(session);
          }
        }
        // microemu-sd JSON-line protocol
        await session.drain(40);
        const resp = await this._sdMicroemuRpc(session, `sd ls ${target}`, 6000);
        if (!resp.ok) throw new Error(resp.error || 'sd ls failed');
        const entries = (Array.isArray(resp.entries) ? resp.entries : []).map((e) => ({
          name: e.name,
          path: e.path || (target === '/' ? '/' + e.name : target + '/' + e.name),
          is_dir: !!e.is_dir,
          size: e.size || 0,
        }));
        return { path: target, entries };
      }, baudRate);
    }

    async sdStat(protocol, path, baudRate) {
      const target = sanitizeSdPath(path);
      return this.runSerialTransaction(async (session) => {
        if (protocol === 'micropython') {
          await this._mpyEnterRawRepl(session);
          try {
            const py = `import os,json\ntry:\n st=os.stat(${JSON.stringify(target)})\n isd=(st[0]&0x4000)!=0\n print(json.dumps({'ok':True,'exists':True,'is_dir':isd,'size':0 if isd else st[6]}))\nexcept OSError:\n print(json.dumps({'ok':True,'exists':False}))`;
            return JSON.parse((await this._mpyExec(session, py, 5000)).trim());
          } finally {
            await this._mpyExitRawRepl(session);
          }
        }
        await session.drain(40);
        const resp = await this._sdMicroemuRpc(session, `sd stat ${target}`, 5000);
        if (!resp.ok) throw new Error(resp.error || 'sd stat failed');
        return resp;
      }, baudRate);
    }

    async sdMkdir(protocol, path, baudRate) {
      const target = sanitizeSdPath(path);
      return this.runSerialTransaction(async (session) => {
        if (protocol === 'micropython') {
          await this._mpyEnterRawRepl(session);
          try {
            const py = `import os\nos.mkdir(${JSON.stringify(target)})\nprint('OK')`;
            await this._mpyExec(session, py, 5000);
            return { ok: true };
          } finally {
            await this._mpyExitRawRepl(session);
          }
        }
        await session.drain(40);
        const resp = await this._sdMicroemuRpc(session, `sd mkdir ${target}`, 5000);
        if (!resp.ok) throw new Error(resp.error || 'sd mkdir failed');
        return resp;
      }, baudRate);
    }

    async sdDelete(protocol, path, baudRate) {
      const target = sanitizeSdPath(path);
      return this.runSerialTransaction(async (session) => {
        if (protocol === 'micropython') {
          await this._mpyEnterRawRepl(session);
          try {
            const py = `import os\ndef rm(p):\n st=os.stat(p)\n if (st[0]&0x4000)!=0:\n  for n in os.listdir(p): rm(p.rstrip('/')+'/'+n)\n  os.rmdir(p)\n else:\n  os.remove(p)\nrm(${JSON.stringify(target)})\nprint('OK')`;
            await this._mpyExec(session, py, 8000);
            return { ok: true };
          } finally {
            await this._mpyExitRawRepl(session);
          }
        }
        await session.drain(40);
        const resp = await this._sdMicroemuRpc(session, `sd rm ${target}`, 6000);
        if (!resp.ok) throw new Error(resp.error || 'sd rm failed');
        return resp;
      }, baudRate);
    }

    async sdGet(protocol, path, onProgress, baudRate) {
      const target = sanitizeSdPath(path);
      return this.runSerialTransaction(async (session) => {
        if (protocol === 'micropython') {
          await this._mpyEnterRawRepl(session);
          try {
            const py = `import os\ntry:\n import ubinascii as b64\nexcept ImportError:\n import binascii as b64\nf=open(${JSON.stringify(target)},'rb')\nwhile True:\n d=f.read(512)\n if not d: break\n print(b64.b2a_base64(d).decode().strip())\nf.close()`;
            const stdout = await this._mpyExec(session, py, 30000);
            const chunks = stdout.split(/\r?\n/).map((l) => l.trim()).filter(Boolean).map(base64ToBytes);
            const result = concatBytes(...chunks);
            if (onProgress) onProgress(100, result.length, result.length);
            return result;
          } finally {
            await this._mpyExitRawRepl(session);
          }
        }
        // microemu-sd JSON-line protocol: supports single-shot {ok:true, data:"..."} OR streamed {ok:true, chunk:"...", eof:bool}
        await session.drain(40);
        await session.writeText(`sd get ${target}\n`);
        const parts = [];
        let gotBytes = 0;
        const deadline = Date.now() + 30000;
        while (true) {
          const rem = deadline - Date.now();
          if (rem <= 0) throw new Error('Timed out receiving sd get data');
          const line = await session.readLine(rem);
          const resp = parseMicroemuSdLine(line);
          if (!resp) continue;
          if (!resp.ok) throw new Error(resp.error || 'sd get failed');
          if (typeof resp.data === 'string') {
            const bytes = base64ToBytes(resp.data);
            if (onProgress) onProgress(100, bytes.length, bytes.length);
            return bytes;
          }
          if (typeof resp.chunk === 'string' && resp.chunk.length > 0) {
            const bytes = base64ToBytes(resp.chunk);
            parts.push(bytes);
            gotBytes += bytes.length;
            if (onProgress) {
              const total = resp.total || gotBytes;
              onProgress(Math.min(99, Math.round((gotBytes / Math.max(1, total)) * 100)), gotBytes, total);
            }
          }
          if (resp.eof) {
            const out = concatBytes(...parts);
            if (onProgress) onProgress(100, out.length, out.length);
            return out;
          }
        }
      }, baudRate);
    }

    async sdPut(protocol, path, dataBytes, onProgress, baudRate) {
      const target = sanitizeSdPath(path);
      const u8 = dataBytes instanceof Uint8Array ? dataBytes : new Uint8Array(dataBytes);
      return this.runSerialTransaction(async (session) => {
        if (protocol === 'micropython') {
          await this._mpyEnterRawRepl(session);
          try {
            const initPy = `try:\n import ubinascii as _b64\nexcept ImportError:\n import binascii as _b64\n_f=open(${JSON.stringify(target)},'wb')`;
            await this._mpyExec(session, initPy, 5000);
            const chunkSize = 768;
            let sent = 0;
            for (let off = 0; off < u8.length; off += chunkSize) {
              const slice = u8.subarray(off, Math.min(u8.length, off + chunkSize));
              const b64 = bytesToBase64(slice);
              await this._mpyExec(session, `_f.write(_b64.a2b_base64(${JSON.stringify(b64)}))`, 8000);
              sent += slice.length;
              if (onProgress) onProgress(Math.round((sent / Math.max(1, u8.length)) * 100), sent, u8.length);
            }
            await this._mpyExec(session, `_f.close()\nprint('OK')`, 5000);
            if (onProgress) onProgress(100, u8.length, u8.length);
            return { ok: true, size: u8.length };
          } finally {
            try { await this._mpyExec(session, `try:\n _f.close()\nexcept:\n pass`, 2000); } catch (_) {}
            await this._mpyExitRawRepl(session);
          }
        }
        // microemu-sd JSON-line protocol:
        // First chunk: `sd put <path> <base64>` (creates/truncates), subsequent chunks: `sd put <path> +<base64>` (appends)
        await session.drain(40);
        if (u8.length === 0) {
          const resp = await this._sdMicroemuRpc(session, `sd put ${target} -`, 6000);
          if (!resp.ok) throw new Error(resp.error || 'sd put failed');
          if (onProgress) onProgress(100, 0, 0);
          return { ok: true, size: 0 };
        }
        const chunkSize = 512; // 684 base64 chars — fits safely in a 1 KB UART line buffer
        let sent = 0;
        for (let off = 0; off < u8.length; off += chunkSize) {
          const slice = u8.subarray(off, Math.min(u8.length, off + chunkSize));
          const b64 = bytesToBase64(slice);
          const prefix = off === 0 ? '' : '+';
          const resp = await this._sdMicroemuRpc(session, `sd put ${target} ${prefix}${b64}`, 8000);
          if (!resp.ok) throw new Error(resp.error || 'sd put chunk failed');
          sent += slice.length;
          if (onProgress) onProgress(Math.round((sent / u8.length) * 100), sent, u8.length);
        }
        return { ok: true, size: u8.length };
      }, baudRate);
    }
  }

  const api = {
    EspSerialClient,
    parseIntelHex,
    isIntelHex,
    slipEncode,
    SlipDecoder,
    espChecksum,
    buildPacket,
    parseResponse,
    deflateZlib,
    resolveFlashSizeBytes,
    bytesToBase64,
    base64ToBytes,
    parseMicroemuSdLine,
    parseMicroPythonRawOutput,
    sanitizeSdPath,
    CHIP_TABLE,
    FLASH_SIZE_MAP,
    OPCODES: {
      ESP_FLASH_BEGIN,
      ESP_FLASH_DATA,
      ESP_FLASH_END,
      ESP_SYNC,
      ESP_READ_REG,
      ESP_SPI_SET_PARAMS,
      ESP_SPI_ATTACH,
      ESP_CHANGE_BAUDRATE,
      ESP_FLASH_DEFL_BEGIN,
      ESP_FLASH_DEFL_DATA,
      ESP_FLASH_DEFL_END,
    },
  };

  if (typeof window !== 'undefined') {
    window.EspWebFlasher = api;
  }
  if (typeof module !== 'undefined' && module.exports) {
    module.exports = api;
  }
})(typeof globalThis !== 'undefined' ? globalThis : this);
