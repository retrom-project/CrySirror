// SPDX-License-Identifier: MPL-2.0
// Headless Chromium smoke test for the built QLIE candidate/release bundle.
// Builds a minimal synthetic FilePackVer1.0 fixture in memory (no checked-in binary assets),
// boots `qlie.mjs` + `qlie-worker.mjs` + `qlie_bg.wasm` on WebGPU/WebGL2, verifies frame
// presentation, screenshot, pause/resume, save error semantics, and clean close.

import assert from "node:assert/strict";
import { constants as fsConstants } from "node:fs";
import { access, readFile } from "node:fs/promises";
import http from "node:http";
import path from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";

const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(TEST_DIR, "../../..");

const WEBGPU_ERROR_RE =
  /Error while parsing WGSL|Invalid ShaderModule|Invalid RenderPipeline|Invalid CommandBuffer/i;

async function attachCdpWebGpuErrorMonitor(page) {
  const errors = [];
  const cdp = await page.context().newCDPSession(page);
  const attachSession = async (sessionId) => {
    const send = (method, params = {}) =>
      sessionId ? cdp.send(method, params, sessionId) : cdp.send(method, params);
    try {
      await send("Log.enable");
    } catch {
      // Some target types do not expose the Log domain.
    }
    try {
      await send("Target.setAutoAttach", {
        autoAttach: true,
        waitForDebuggerOnStart: false,
        flatten: true,
      });
    } catch {
      // Ignore targets that do not support nested auto-attach.
    }
  };
  cdp.on("Log.entryAdded", (evt) => {
    const text = String(evt?.entry?.text ?? "");
    if (WEBGPU_ERROR_RE.test(text)) {
      errors.push(text);
    }
  });
  cdp.on("Target.attachedToTarget", (evt) => {
    if (evt?.sessionId) {
      void attachSession(evt.sessionId);
    }
  });
  await attachSession(null);
  return {
    errors,
    close: async () => {
      try {
        await cdp.detach();
      } catch {
        // Ignore already-closed sessions.
      }
    },
  };
}

async function loadQlie2dShaderCases() {
  const shadersDir = path.join(REPO_ROOT, "crates/crysirror-shaders/wgsl");
  const wgpuSrcDir = path.join(REPO_ROOT, "crates/crysirror-wgpu/src");
  const readUtf8 = (p) => readFile(p, "utf8");
  const [
    compositeWgsl,
    wipeWgsl,
    compositeFilterWgsl,
    meshWgsl,
    orderedDitherWgsl,
    presentWgsl,
    quadV2Wgsl,
    backdropMipsRs,
    compositeFilterRs,
    wgpuLibRs,
  ] = await Promise.all([
    readUtf8(path.join(shadersDir, "composite.wgsl")),
    readUtf8(path.join(shadersDir, "wipe.wgsl")),
    readUtf8(path.join(shadersDir, "composite_filter.wgsl")),
    readUtf8(path.join(shadersDir, "mesh.wgsl")),
    readUtf8(path.join(shadersDir, "ordered_dither.wgsl")),
    readUtf8(path.join(shadersDir, "present.wgsl")),
    readUtf8(path.join(shadersDir, "quad_v2.wgsl")),
    readUtf8(path.join(wgpuSrcDir, "backdrop_mips.rs")),
    readUtf8(path.join(wgpuSrcDir, "composite_filter.rs")),
    readUtf8(path.join(wgpuSrcDir, "lib.rs")),
  ]);
  const backdropShader = backdropMipsRs.match(/const SHADER:\s*&str\s*=\s*"([\s\S]*?)";/)?.[1];
  const fragFilterShader = compositeFilterRs.match(
    /const FRAGMENT_FILTER_WGSL:\s*&str\s*=\s*r#"([\s\S]*?)"#;/,
  )?.[1];
  const filterLutDecl = wgpuLibRs
    .match(/const FILTER_LUT_DECL:\s*&str\s*=\s*"([\s\S]*?)";/)?.[1]
    ?.replace(/^\\\r?\n/, "");
  assert.ok(backdropShader, "failed to extract backdrop_mips.rs::SHADER");
  assert.ok(fragFilterShader, "failed to extract composite_filter.rs::FRAGMENT_FILTER_WGSL");
  assert.ok(filterLutDecl, "failed to extract crysirror-wgpu/src/lib.rs::FILTER_LUT_DECL");

  const quadV2Lut = quadV2Wgsl
    .replace(
      "@group(1) @binding(0) var<storage, read> filters: array<LayerFilter>;",
      filterLutDecl,
    )
    .replaceAll("filters[in.filter_index]", "load_filter(in.filter_index)");

  return [
    { name: "composite.wgsl", code: compositeWgsl },
    { name: "wipe.wgsl", code: wipeWgsl },
    {
      name: "composite_filter.wgsl (rgba32float)",
      code: compositeFilterWgsl.replaceAll("__OUTPUT_FORMAT__", "rgba32float"),
    },
    {
      name: "composite_filter.wgsl (rgba16float)",
      code: compositeFilterWgsl.replaceAll("__OUTPUT_FORMAT__", "rgba16float"),
    },
    {
      name: "composite_filter.wgsl (rgba8unorm)",
      code: compositeFilterWgsl.replaceAll("__OUTPUT_FORMAT__", "rgba8unorm"),
    },
    { name: "mesh.wgsl", code: meshWgsl },
    { name: "ordered_dither.wgsl", code: orderedDitherWgsl },
    { name: "present.wgsl", code: presentWgsl },
    { name: "quad_v2.wgsl (storage)", code: quadV2Wgsl },
    { name: "quad_v2.wgsl (texture-lut)", code: quadV2Lut },
    { name: "inline: backdrop_mips.rs::SHADER", code: backdropShader },
    { name: "inline: composite_filter.rs::FRAGMENT_FILTER_WGSL", code: fragFilterShader },
  ];
}

const releaseDir = process.env.CRYSIRROR_RELEASE_DIR || process.env.QLIE_RELEASE_DIR
  ? path.resolve(process.env.CRYSIRROR_RELEASE_DIR || process.env.QLIE_RELEASE_DIR)
  : null;

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".wasm": "application/wasm",
  ".ttf": "font/ttf",
};

// Build a valid unencrypted FilePackVer1.0 archive in pure JS (flags = 0, compress = 0).
function buildSyntheticPack(entries) {
  const encoder = new TextEncoder();
  const payloadChunks = [];
  const tableChunks = [];
  let offset = 0;

  for (const [name, content] of entries) {
    const nameBytes = encoder.encode(name);
    const dataBytes = typeof content === "string" ? encoder.encode(content) : content;

    const encName = new Uint8Array(nameBytes.length);
    const seed = ((0xc4 ^ 0x3e) + nameBytes.length) & 0xff;
    for (let idx = 0; idx < nameBytes.length; idx += 1) {
      const i = (idx + 1) & 0xff;
      encName[idx] = nameBytes[idx] ^ (((i ^ seed) + i) & 0xff);
    }

    const row = new Uint8Array(2 + encName.length + 8 + 20);
    const dv = new DataView(row.buffer);
    dv.setUint16(0, encName.length, true);
    row.set(encName, 2);
    const base = 2 + encName.length;
    dv.setBigUint64(base, BigInt(offset), true);
    dv.setUint32(base + 8, dataBytes.length, true);
    dv.setUint32(base + 12, dataBytes.length, true);
    dv.setUint32(base + 16, 0, true); // compressed = 0
    dv.setUint32(base + 20, 0, true); // encrypted = 0
    dv.setUint32(base + 24, 0, true); // hash = 0
    tableChunks.push(row);

    payloadChunks.push(dataBytes);
    offset += dataBytes.length;
  }

  const indexOffset = offset;
  const footer = new Uint8Array(28);
  const fdv = new DataView(footer.buffer);
  const magic = encoder.encode("FilePackVer1.0\0\0");
  footer.set(magic, 0);
  fdv.setUint32(16, entries.length, true);
  fdv.setBigUint64(20, BigInt(indexOffset), true);

  const totalLen =
    payloadChunks.reduce((s, c) => s + c.length, 0) +
    tableChunks.reduce((s, c) => s + c.length, 0) +
    footer.length;
  const out = new Uint8Array(totalLen);
  let pos = 0;
  for (const chunk of payloadChunks) {
    out.set(chunk, pos);
    pos += chunk.length;
  }
  for (const chunk of tableChunks) {
    out.set(chunk, pos);
    pos += chunk.length;
  }
  out.set(footer, pos);
  return out;
}

  // Build a valid PCM16 stereo WAV sine tone in pure JS.
function buildSineWav(sampleRate, freqHz, durationSec, amp = 0.5) {
  const frames = Math.floor(sampleRate * durationSec);
  const dataBytes = frames * 4; // stereo 16-bit
  const out = new Uint8Array(44 + dataBytes);
  const dv = new DataView(out.buffer);
  const enc = new TextEncoder();
  out.set(enc.encode("RIFF"), 0);
  dv.setUint32(4, 36 + dataBytes, true);
  out.set(enc.encode("WAVEfmt "), 8);
  dv.setUint32(16, 16, true);
  dv.setUint16(20, 1, true); // PCM
  dv.setUint16(22, 2, true); // stereo
  dv.setUint32(24, sampleRate, true);
  dv.setUint32(28, sampleRate * 4, true);
  dv.setUint16(32, 4, true);
  dv.setUint16(34, 16, true);
  out.set(enc.encode("data"), 36);
  dv.setUint32(40, dataBytes, true);
  let pos = 44;
  for (let i = 0; i < frames; i += 1) {
    const s = Math.max(
      -32768,
      Math.min(32767, Math.round(Math.sin((2 * Math.PI * freqHz * i) / sampleRate) * amp * 32767)),
    );
    dv.setInt16(pos, s, true);
    dv.setInt16(pos + 2, s, true);
    pos += 4;
  }
  return out;
}

// Build a valid RTXTTHK1 binary translation table in pure JS.
function buildTextHook({ flags = 0, speakers = [], byId = [], byText = [] }) {
  const enc = new TextEncoder();
  const chunks = [];
  const u32 = (n) => {
    const b = new Uint8Array(4);
    new DataView(b.buffer).setUint32(0, n >>> 0, true);
    return b;
  };
  chunks.push(enc.encode("RTXTTHK1"), u32(1), u32(flags));
  for (const entries of [speakers, byId, byText]) {
    chunks.push(u32(entries.length));
    for (const [k, v] of entries) {
      const kb = enc.encode(k);
      const vb = enc.encode(v);
      chunks.push(u32(kb.length), kb, u32(vb.length), vb);
    }
  }
  const total = chunks.reduce((s, c) => s + c.length, 0);
  const out = new Uint8Array(total);
  let pos = 0;
  for (const c of chunks) {
    out.set(c, pos);
    pos += c.length;
  }
  return out;
}

const HARNESS_HTML = `<!doctype html>
<html>
<head><meta charset="utf-8"></head>
<body style="margin:0;background:#000">
<div id="host" style="position:relative;width:640px;height:480px">
  <canvas id="screen" width="640" height="480"></canvas>
</div>
<script type="module">
import { abi, create } from "/release/qlie.mjs";
const fromB64 = (b64) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
globalThis.__bootTest = async (fixtureFiles, extraOptions = {}) => {
  const errors = [];
  const canvas = document.getElementById("screen");
  const bytesMap = new Map(
    fixtureFiles.map((f) => [f.path, fromB64(f.base64)]),
  );
  const files = fixtureFiles.map((f) => ({ path: f.path, sizeBytes: bytesMap.get(f.path).length }));
  const opts = { ...extraOptions };
  const waitForTextHookHits = Number(opts.waitForTextHookHits ?? 0);
  delete opts.waitForTextHookHits;
  if (typeof opts.textHookBase64 === "string") {
    opts.textHook = fromB64(opts.textHookBase64);
    delete opts.textHookBase64;
  }
  const instance = await create({
    canvas,
    files,
    readFile: async (filePath, offset, length) => {
      const buf = bytesMap.get(filePath);
      if (!buf) throw new Error("MISSING_FILE:" + filePath);
      return buf.slice(offset, offset + length);
    },
    workerURL: "/release/qlie-worker.mjs",
    wasmURL: "/release/qlie_bg.wasm",
    audioWorkletURL: "/release/audio-worklet.mjs",
    fontURL: "/release/font.ttf",
    identity: "browser-boot-qlie-fixture",
    onFailure: (err) => errors.push(String(err)),
    onExit: () => {},
    ...opts,
  });
  const deadline = performance.now() + 12000;
  let diagnostics = null;
  while (performance.now() < deadline) {
    if (instance.frames() >= 2) {
      diagnostics = await instance.refreshDiagnostics();
      if (!waitForTextHookHits || (diagnostics?.textHookHits ?? 0) >= waitForTextHookHits) {
        break;
      }
    }
    await new Promise((r) => setTimeout(r, 30));
  }
  const frames = instance.frames();
  const size = instance.size();
  const status = instance.status();
  diagnostics = await instance.refreshDiagnostics();
  const shot = await instance.screenshot();
  await instance.pause();
  await instance.resume();
  instance.setVideoMode("original");
  instance.setVideoMode("smooth");
  let exportError = null;
  try {
    await instance.export();
  } catch (err) {
    exportError = String(err?.message ?? err);
  }
  await instance.close();
  return {
    abi,
    crossOriginIsolated: globalThis.crossOriginIsolated,
    frames,
    size,
    status,
    diagnostics,
    shotSize: shot?.size ?? shot?.byteLength ?? 0,
    exportError,
    errors,
  };
};
</script>
</body>
</html>`;

let server;
let baseUrl;
let browser;

before(async () => {
  assert.ok(releaseDir, "CRYSIRROR_RELEASE_DIR / QLIE_RELEASE_DIR must point to a built candidate/release directory");
  server = http.createServer(async (req, res) => {
    const urlPath = (req.url || "/").split("?")[0];
    res.setHeader("Cross-Origin-Opener-Policy", "same-origin");
    res.setHeader("Cross-Origin-Embedder-Policy", "require-corp");
    res.setHeader("Cross-Origin-Resource-Policy", "same-origin");
    if (urlPath === "/") {
      res.writeHead(200, { "Content-Type": MIME[".html"] });
      res.end(HARNESS_HTML);
      return;
    }
    if (urlPath.startsWith("/release/")) {
      const rel = path.posix.normalize(urlPath.slice("/release/".length));
      if (rel.startsWith("..") || rel.includes("/")) {
        res.writeHead(403);
        res.end();
        return;
      }
      try {
        const data = await readFile(path.join(releaseDir, rel));
        res.writeHead(200, { "Content-Type": MIME[path.extname(rel)] || "application/octet-stream" });
        res.end(data);
      } catch {
        res.writeHead(404);
        res.end();
      }
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  baseUrl = `http://127.0.0.1:${port}`;
  browser = await chromium.launch({
    headless: true,
    ...(process.env.CHROME_BIN ? { executablePath: process.env.CHROME_BIN } : {}),
    args: ["--enable-unsafe-swiftshader", "--autoplay-policy=no-user-gesture-required"],
  });
});

after(async () => {
  await browser?.close();
  if (server) {
    await new Promise((resolve) => server.close(resolve));
  }
});

test("boots built QLIE WebGPU/WebGL2 worker on synthetic FilePackVer1.0 fixture", async () => {
  const pack = buildSyntheticPack([
    ["startup.s", "@@loop\r\n\\clk,100\r\n\\jmp,@@loop\r\n"],
    ["system/etc/game.txt", "ScreenWidth=640\r\nScreenHeight=480\r\n"],
  ]);
  const fixtureFiles = [
    { path: "GameData/data0.pack", base64: Buffer.from(pack).toString("base64") },
  ];
  const page = await browser.newPage();
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  const cdpMonitor = await attachCdpWebGpuErrorMonitor(page);
  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const result = await page.evaluate((files) => globalThis.__bootTest(files), fixtureFiles);
    assert.equal(result.abi, "qlie-host-v1");
    assert.equal(result.crossOriginIsolated, true);
    assert.deepEqual(result.errors, []);
    assert.deepEqual(pageErrors, []);
    assert.deepEqual(cdpMonitor.errors, []);
    assert.ok(result.frames >= 2, `expected >= 2 rendered frames, got ${result.frames}`);
    assert.deepEqual(result.size, { width: 640, height: 480 });
    assert.ok(result.shotSize > 0, `expected non-empty PNG screenshot, got ${result.shotSize}`);
    assert.equal(result.status.progress, false);
    assert.equal(result.exportError, "QLIE_NO_SAVE");
    assert.ok(
      result.diagnostics?.backend === "webgpu" || result.diagnostics?.backend === "webgl2",
      `unexpected GPU backend: ${JSON.stringify(result.diagnostics)}`,
    );
    assert.equal(result.diagnostics?.textHookLoaded, false);
    assert.equal(result.diagnostics?.textHookHits, 0);
  } finally {
    await cdpMonitor.close();
    await page.close();
  }
});

test("compiles all QLIE-2D WGSL shaders cleanly under WebGPU Tint when navigator.gpu is available", async () => {
  const shaderCases = await loadQlie2dShaderCases();
  let hasDri = false;
  try {
    await access("/dev/dri/renderD128", fsConstants.R_OK | fsConstants.W_OK);
    hasDri = true;
  } catch {
    hasDri = false;
  }

  let gpuBrowser = null;
  try {
    if (hasDri) {
      try {
        gpuBrowser = await chromium.launch({
          headless: true,
          ...(process.env.CHROME_BIN ? { executablePath: process.env.CHROME_BIN } : {}),
          args: [
            "--ignore-gpu-blocklist",
            "--use-gl=angle",
            "--use-angle=vulkan",
            "--enable-features=Vulkan",
            "--enable-webgl",
            "--autoplay-policy=no-user-gesture-required",
          ],
        });
      } catch {
        gpuBrowser = null;
      }
    }
    const targetBrowser = gpuBrowser ?? browser;
    const page = await targetBrowser.newPage();
    try {
      await page.goto(baseUrl, { waitUntil: "networkidle" });
      const report = await page.evaluate(async (cases) => {
        if (!navigator.gpu) {
          return { available: false, reason: "navigator.gpu unavailable", results: [] };
        }
        const adapter = await navigator.gpu.requestAdapter();
        if (!adapter) {
          return { available: false, reason: "no WebGPU adapter", results: [] };
        }
        const device = await adapter.requestDevice();
        const results = [];
        try {
          for (const c of cases) {
            device.pushErrorScope("validation");
            const mod = device.createShaderModule({ label: c.name, code: c.code });
            const info = await mod.getCompilationInfo();
            const validationError = await device.popErrorScope();
            const errors = info.messages
              .filter((m) => m.type === "error")
              .map((m) => `L${m.lineNum}:${m.linePos} ${m.message}`);
            results.push({
              name: c.name,
              errors,
              validationError: validationError ? validationError.message : null,
            });
          }
        } finally {
          device.destroy();
        }
        return { available: true, reason: null, results };
      }, shaderCases);

      if (!report.available) {
        return;
      }
      assert.equal(report.results.length, shaderCases.length);
      for (const r of report.results) {
        assert.deepEqual(
          r.errors,
          [],
          `WebGPU Tint compilation error(s) in ${r.name}: ${r.errors.join("; ")}`,
        );
        assert.equal(
          r.validationError,
          null,
          `WebGPU validation error in ${r.name}: ${r.validationError}`,
        );
      }
    } finally {
      await page.close();
    }
  } finally {
    await gpuBrowser?.close();
  }
});

test("mounts RTXTTHK1 textHook with fontPriority, intercepts QLIE text, and fails fast on malformed payload", async () => {
  const startupScript = [
    "\uFEFF@@top",
    "\\var,msg,m",
    "\\scp,m",
    "\\ts,0,0,600,400",
    "\\o,\"[f,0][s,24,24][c,$FFFFFFFF]【アリス】[n]おはよう。\"",
    "@@loop",
    "\\clk,100",
    "\\jmp,@@loop",
    "",
  ].join("\r\n");
  const pack = buildSyntheticPack([
    ["startup.s", startupScript],
    ["system/etc/game.txt", "ScreenWidth=640\r\nScreenHeight=480\r\n"],
  ]);
  const fixtureFiles = [
    { path: "GameData/data0.pack", base64: Buffer.from(pack).toString("base64") },
  ];
  const validHook = buildTextHook({
    flags: 1, // FONT_PRIORITY
    speakers: [["アリス", "爱丽丝"]],
    byId: [],
    byText: [["おはよう。", "早上好。"]],
  });

  const page = await browser.newPage();
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const result = await page.evaluate(
      ({ files, textHookBase64 }) =>
        globalThis.__bootTest(files, { textHookBase64, waitForTextHookHits: 1 }),
      { files: fixtureFiles, textHookBase64: Buffer.from(validHook).toString("base64") },
    );
    assert.deepEqual(result.errors, []);
    assert.deepEqual(pageErrors, []);
    assert.ok(result.frames >= 2, `expected >= 2 rendered frames, got ${result.frames}`);
    assert.equal(result.diagnostics?.textHookLoaded, true);
    assert.equal(result.diagnostics?.textHookFontPriority, true);
    assert.ok(
      (result.diagnostics?.textHookHits ?? 0) >= 1,
      `expected textHookHits >= 1, got ${JSON.stringify(result.diagnostics)}`,
    );

    // Malformed RTXTTHK1 payload must fail fast with QLIE_TEXT_HOOK_INVALID.
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const badErr = await page.evaluate(
      async ({ files, textHookBase64 }) => {
        try {
          await globalThis.__bootTest(files, { textHookBase64 });
          return null;
        } catch (err) {
          return String(err?.message ?? err);
        }
      },
      {
        files: fixtureFiles,
        textHookBase64: Buffer.from("BAD_MAGIC_PAYLOAD_BYTES_1234567890").toString("base64"),
      },
    );
    assert.match(String(badErr), /QLIE_TEXT_HOOK_INVALID/);
  } finally {
    await page.close();
  }
});

test("streams continuous click-free 440 Hz WAV audio through QLIE WASM + Worker + AudioWorklet without 2x pitch shift or dropouts", async () => {
  const wav = buildSineWav(44100, 440, 3.0, 0.5);
  const startupScript = [
    "@@top",
    "\\var,snd,bgm",
    "\\scp,bgm",
    "\\l,\"tone.wav\"",
    "\\p,1",
    "@@loop",
    "\\clk,100",
    "\\jmp,@@loop",
    "",
  ].join("\r\n");
  const pack = buildSyntheticPack([
    ["startup.s", startupScript],
    ["system/etc/game.txt", "ScreenWidth=640\r\nScreenHeight=480\r\n"],
    ["tone.wav", wav],
  ]);
  const fixtureFiles = [
    { path: "GameData/data0.pack", base64: Buffer.from(pack).toString("base64") },
  ];

  const page = await browser.newPage();
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  await page.addInitScript(() => {
    const chunks = [];
    let sampleRate = 48000;
    const OrigAC = window.AudioContext;
    const OrigAWN = window.AudioWorkletNode;
    const origConnect = AudioNode.prototype.connect;
    const ctxMap = new WeakMap();
    const TAP_CODE = `
      class TestTap extends AudioWorkletProcessor {
        constructor() { super(); this.buf = new Float32Array(2048); this.pos = 0; }
        process(inputs) {
          const inp = inputs[0]?.[0];
          if (!inp) return true;
          for (let i = 0; i < inp.length; i++) {
            this.buf[this.pos++] = inp[i];
            if (this.pos >= this.buf.length) {
              const out = this.buf;
              this.port.postMessage(out, [out.buffer]);
              this.buf = new Float32Array(2048);
              this.pos = 0;
            }
          }
          return true;
        }
      }
      registerProcessor("test-tap", TestTap);
    `;
    window.AudioContext = function (...args) {
      const ctx = new OrigAC(...args);
      sampleRate = ctx.sampleRate;
      const meta = { tap: null, ready: null };
      ctxMap.set(ctx, meta);
      const url = URL.createObjectURL(new Blob([TAP_CODE], { type: "application/javascript" }));
      meta.ready = ctx.audioWorklet.addModule(url).then(() => {
        URL.revokeObjectURL(url);
        const tap = new OrigAWN(ctx, "test-tap", { numberOfInputs: 1, numberOfOutputs: 1 });
        tap.port.onmessage = (e) => { if (e.data instanceof Float32Array) chunks.push(e.data); };
        const z = ctx.createGain();
        z.gain.value = 0;
        origConnect.call(tap, z);
        origConnect.call(z, ctx.destination);
        meta.tap = tap;
        return tap;
      });
      return ctx;
    };
    window.AudioContext.prototype = OrigAC.prototype;
    AudioNode.prototype.connect = function (dest, ...rest) {
      const res = origConnect.call(this, dest, ...rest);
      if (dest && this.context && dest === this.context.destination) {
        const meta = ctxMap.get(this.context);
        if (meta && !meta.tapped) {
          meta.tapped = true;
          if (meta.tap) origConnect.call(this, meta.tap);
          else meta.ready?.then((t) => { if (t) origConnect.call(this, t); });
        }
      }
      return res;
    };
    window.__collectAudioMetrics = () => {
      const total = chunks.reduce((s, c) => s + c.length, 0);
      const flat = new Float32Array(total);
      let off = 0;
      for (const c of chunks) { flat.set(c, off); off += c.length; }
      let first = -1;
      let last = -1;
      for (let i = 0; i < flat.length; i++) {
        if (Math.abs(flat[i]) > 0.01) {
          if (first < 0) first = i;
          last = i;
        }
      }
      if (first < 0 || last - first < sampleRate * 0.5) {
        return { sampleRate, total, activeFrames: Math.max(0, last - first), silent: true };
      }
      // Trim 200ms fade-in/lead-in and 100ms tail for steady-state analysis
      const s0 = Math.min(last, first + Math.floor(sampleRate * 0.2));
      const s1 = Math.max(s0, last - Math.floor(sampleRate * 0.1));
      let maxAbs = 0;
      let maxD1 = 0;
      let zeroRuns = 0;
      let curZero = 0;
      let crossings = 0;
      let sumSq = 0;
      for (let i = s0; i < s1; i++) {
        const v = flat[i];
        const av = Math.abs(v);
        if (av > maxAbs) maxAbs = av;
        sumSq += v * v;
        if (v === 0) {
          curZero += 1;
        } else {
          if (curZero >= 4) zeroRuns += 1;
          curZero = 0;
        }
        if (i > s0) {
          const d = Math.abs(v - flat[i - 1]);
          if (d > maxD1) maxD1 = d;
          if ((flat[i - 1] < 0) !== (v < 0)) crossings += 1;
        }
      }
      const len = Math.max(1, s1 - s0);
      return {
        sampleRate,
        total,
        activeFrames: len,
        silent: false,
        rms: Math.sqrt(sumSq / len),
        maxAbs,
        maxD1,
        zeroRuns,
        measuredHz: crossings / 2 / (len / sampleRate),
      };
    };
  });

  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const res = await page.evaluate(async (files) => {
      const { create } = await import("/release/qlie.mjs");
      const fromB64 = (b64) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      const bytesMap = new Map(files.map((f) => [f.path, fromB64(f.base64)]));
      const instance = await create({
        canvas: document.getElementById("screen"),
        files: files.map((f) => ({ path: f.path, sizeBytes: bytesMap.get(f.path).length })),
        readFile: async (p, o, l) => bytesMap.get(p).slice(o, o + l),
        workerURL: "/release/qlie-worker.mjs",
        wasmURL: "/release/qlie_bg.wasm",
        audioWorkletURL: "/release/audio-worklet.mjs",
        fontURL: "/release/font.ttf",
        identity: "browser-boot-qlie-audio",
      });
      await new Promise((r) => setTimeout(r, 2000));
      const diagnostics = await instance.refreshDiagnostics();
      const metrics = window.__collectAudioMetrics();
      await instance.close();
      return { diagnostics, metrics };
    }, fixtureFiles);

    assert.deepEqual(pageErrors, []);
    assert.equal(res.metrics.silent, false, `expected audible PCM: ${JSON.stringify(res.metrics)}`);
    assert.ok(res.metrics.rms > 0.1, `expected rms > 0.1, got ${res.metrics.rms}`);
    assert.ok(res.metrics.maxAbs <= 1.0, `clipping detected: maxAbs=${res.metrics.maxAbs}`);
    assert.equal(res.metrics.zeroRuns, 0, `unexpected zero-run dropouts: ${JSON.stringify(res.metrics)}`);
    assert.ok(
      res.metrics.maxD1 < 0.08,
      `phase discontinuity detected: maxD1=${res.metrics.maxD1} (${JSON.stringify(res.metrics)})`,
    );
    assert.ok(
      Math.abs(res.metrics.measuredHz - 440) < 15,
      `pitch/tempo mismatch: expected ~440 Hz, got ${res.metrics.measuredHz.toFixed(2)} Hz`,
    );
    assert.equal(res.diagnostics?.audioMixerUnderrunFrames, 0);
  } finally {
    await page.close();
  }
});

// Build a valid unencrypted NPA\x01 archive in pure JS (compressed = 0, encrypted = 0).
function buildSyntheticNpa(entries, k1 = 11, k2 = 13) {
  const enc = new TextEncoder();
  const nk = Math.imul(k1, k2) >>> 0;
  const tableChunks = [];
  const payloadChunks = [];
  let offset = 0;

  for (let i = 0; i < entries.length; i += 1) {
    const [name, content] = entries[i];
    const nameBytes = enc.encode(name);
    const dataBytes = typeof content === "string" ? enc.encode(content) : content;
    const encName = new Uint8Array(nameBytes.length);
    for (let j = 0; j < nameBytes.length; j += 1) {
      const key =
        (Math.imul(j, 0xfc) -
          ((nk >>> 24) & 0xff) -
          ((nk >>> 16) & 0xff) -
          ((nk >>> 8) & 0xff) -
          (nk & 0xff) -
          ((i >>> 24) & 0xff) -
          ((i >>> 16) & 0xff) -
          ((i >>> 8) & 0xff) -
          (i & 0xff)) &
        0xff;
      encName[j] = (nameBytes[j] - key) & 0xff;
    }
    const row = new Uint8Array(4 + encName.length + 1 + 16);
    const dv = new DataView(row.buffer);
    dv.setUint32(0, encName.length, true);
    row.set(encName, 4);
    const base = 4 + encName.length;
    row[base] = 2; // file
    dv.setUint32(base + 1, i, true);
    dv.setUint32(base + 5, offset, true);
    dv.setUint32(base + 9, dataBytes.length, true);
    dv.setUint32(base + 13, dataBytes.length, true);
    tableChunks.push(row);
    payloadChunks.push(dataBytes);
    offset += dataBytes.length;
  }

  const tableSize = tableChunks.reduce((s, c) => s + c.length, 0);
  const payloadSize = payloadChunks.reduce((s, c) => s + c.length, 0);
  const out = new Uint8Array(41 + tableSize + payloadSize);
  out.set([0x4e, 0x50, 0x41, 0x01, 0x00, 0x00, 0x00], 0);
  const hdv = new DataView(out.buffer);
  hdv.setUint32(7, k1, true);
  hdv.setUint32(11, k2, true);
  out[15] = 0; // compressed = 0
  out[16] = 0; // encrypted = 0
  hdv.setUint32(17, entries.length, true);
  hdv.setUint32(21, 0, true);
  hdv.setUint32(25, entries.length, true);
  hdv.setUint32(29, 0, true);
  hdv.setUint32(33, 0, true);
  hdv.setUint32(37, tableSize, true);

  let pos = 41;
  for (const c of tableChunks) {
    out.set(c, pos);
    pos += c.length;
  }
  for (const c of payloadChunks) {
    out.set(c, pos);
    pos += c.length;
  }
  return out;
}

test("boots synthetic N2System NPA project on WebGPU/WebGL2, verifies RTXTTHK1 textHook, screenshot, pause/resume, and N2SYSTEM_NO_SAVE", async () => {
  const bootNss = [
    "chapter main {",
    '  CreateColor("BG", 100, 0, 0, 1024, 576, "#224466");',
    '  Fade("BG", 0, 1000, null, true);',
    "  while (true) {",
    "    Wait(100);",
    "  }",
    "}",
    "",
  ].join("\r\n");
  const systemIni = "[script]\r\nstart=nss/0_boot.nss\r\n";
  const nssNpa = buildSyntheticNpa([["0_boot.nss", bootNss]], 11, 13);
  const sysNpa = buildSyntheticNpa([["system.ini", systemIni]], 17, 19);
  const textHook = buildTextHook({
    flags: 1,
    byText: [["テスト", "测试文本"]],
  });
  const fixtureFiles = [
    { path: "nss.npa", base64: Buffer.from(nssNpa).toString("base64") },
    { path: "system.npa", base64: Buffer.from(sysNpa).toString("base64") },
  ];

  const page = await browser.newPage();
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  const webgpuMonitor = await attachCdpWebGpuErrorMonitor(page);

  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const res = await page.evaluate(
      async ({ files, hookB64 }) => {
        const { create } = await import("/release/n2system.mjs");
        const fromB64 = (b64) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
        const bytesMap = new Map(files.map((f) => [f.path, fromB64(f.base64)]));
        const hookBytes = fromB64(hookB64);
        const instance = await create({
          canvas: document.getElementById("screen"),
          files: files.map((f) => ({ path: f.path, sizeBytes: bytesMap.get(f.path).length })),
          readFile: async (p, o, l) => bytesMap.get(p).slice(o, o + l),
          workerURL: "/release/n2system-worker.mjs",
          wasmURL: "/release/n2system_bg.wasm",
          audioWorkletURL: "/release/audio-worklet.mjs",
          fontURL: "/release/font.ttf",
          identity: "browser-boot-n2system",
          textHook: hookBytes,
        });
        await new Promise((r) => setTimeout(r, 400));
        const diagnostics = await instance.refreshDiagnostics();
        const frames = instance.frames();
        const size = instance.size();
        const shot = await instance.screenshot();
        await instance.pause();
        await instance.resume();
        let noSaveError = null;
        try {
          await instance.export();
        } catch (err) {
          noSaveError = String(err?.message || err);
        }
        await instance.close();
        return {
          abi: window.retromN2System?.abi,
          hookIntactLen: hookBytes.byteLength,
          diagnostics,
          frames,
          size,
          shotSize: shot?.size ?? 0,
          shotType: shot?.type ?? "",
          noSaveError,
        };
      },
      { files: fixtureFiles, hookB64: Buffer.from(textHook).toString("base64") },
    );

    assert.deepEqual(pageErrors, []);
    assert.deepEqual(webgpuMonitor.errors, []);
    assert.equal(res.abi, "n2system-host-v1");
    assert.equal(res.hookIntactLen, textHook.byteLength);
    assert.equal(res.diagnostics?.core, "n2system");
    assert.deepEqual(res.size, { width: 1024, height: 576 });
    assert.equal(res.diagnostics?.textHookLoaded, true);
    assert.ok(res.frames >= 1, `expected presented frames >= 1, got ${res.frames}`);
    assert.ok(res.shotSize > 100, `expected non-empty PNG screenshot, got ${res.shotSize}`);
    assert.equal(res.shotType, "image/png");
    assert.match(res.noSaveError || "", /N2SYSTEM_NO_SAVE/);
  } finally {
    await webgpuMonitor.close();
    await page.close();
  }
});

test("rejects malformed N2System textHook fail-fast with N2SYSTEM_TEXT_HOOK_INVALID", async () => {
  const nssNpa = buildSyntheticNpa([["0_boot.nss", "chapter main { Wait(16); }\r\n"]], 11, 13);
  const sysNpa = buildSyntheticNpa([["system.ini", "[script]\r\nstart=nss/0_boot.nss\r\n"]], 17, 19);
  const fixtureFiles = [
    { path: "nss.npa", base64: Buffer.from(nssNpa).toString("base64") },
    { path: "system.npa", base64: Buffer.from(sysNpa).toString("base64") },
  ];
  const page = await browser.newPage();
  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const errText = await page.evaluate(async (files) => {
      const { create } = await import("/release/n2system.mjs");
      const fromB64 = (b64) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      const bytesMap = new Map(files.map((f) => [f.path, fromB64(f.base64)]));
      try {
        await create({
          canvas: document.getElementById("screen"),
          files: files.map((f) => ({ path: f.path, sizeBytes: bytesMap.get(f.path).length })),
          readFile: async (p, o, l) => bytesMap.get(p).slice(o, o + l),
          workerURL: "/release/n2system-worker.mjs",
          wasmURL: "/release/n2system_bg.wasm",
          fontURL: "/release/font.ttf",
          identity: "browser-boot-n2system-bad-hook",
          textHook: new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]),
        });
        return null;
      } catch (err) {
        return String(err?.message || err);
      }
    }, fixtureFiles);
    assert.match(errText || "", /N2SYSTEM_TEXT_HOOK_INVALID/);
  } finally {
    await page.close();
  }
});

test("decodes MPEG-1 PS CreateMovie video + audio natively on wasm32 inside N2System worker", async () => {
  const mpgPath = path.resolve(
    import.meta.dirname,
    "../../../crates/crysirror-video/tests/fixtures/media_av.mpg",
  );
  const mpgBytes = await readFile(mpgPath);
  const bootNss = [
    "chapter main {",
    '  CreateColor("BG", 10, 0, 0, 320, 240, "#000000");',
    '  CreateMovie("MV", 100, 0, 0, true, false, "movie/media_av.mpg");',
    '  Fade("MV", 0, 1000, null, true);',
    "  while (true) {",
    "    Wait(50);",
    "  }",
    "}",
    "",
  ].join("\r\n");
  const systemIni = "[script]\r\nstart=nss/0_boot.nss\r\n";
  const nssNpa = buildSyntheticNpa([["0_boot.nss", bootNss]], 23, 29);
  const sysNpa = buildSyntheticNpa([["system.ini", systemIni]], 31, 37);
  const fixtureFiles = [
    { path: "nss.npa", base64: Buffer.from(nssNpa).toString("base64") },
    { path: "system.npa", base64: Buffer.from(sysNpa).toString("base64") },
    { path: "movie/media_av.mpg", base64: Buffer.from(mpgBytes).toString("base64") },
  ];

  const page = await browser.newPage();
  const pageErrors = [];
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  const webgpuMonitor = await attachCdpWebGpuErrorMonitor(page);

  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const res = await page.evaluate(async (files) => {
      const { create } = await import("/release/n2system.mjs");
      const fromB64 = (b64) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      const bytesMap = new Map(files.map((f) => [f.path, fromB64(f.base64)]));
      const failures = [];
      const instance = await create({
        canvas: document.getElementById("screen"),
        files: files.map((f) => ({ path: f.path, sizeBytes: bytesMap.get(f.path).length })),
        readFile: async (p, o, l) => bytesMap.get(p).slice(o, o + l),
        workerURL: "/release/n2system-worker.mjs",
        wasmURL: "/release/n2system_bg.wasm",
        audioWorkletURL: "/release/audio-worklet.mjs",
        fontURL: "/release/font.ttf",
        identity: "browser-boot-n2system-mpeg",
        onFailure: (err) => failures.push(String(err)),
      });
      await new Promise((r) => setTimeout(r, 600));
      const diagnostics = await instance.refreshDiagnostics();
      const frames = instance.frames();
      const shot = await instance.screenshot();
      await instance.close();
      return {
        failures,
        diagnostics,
        frames,
        shotSize: shot?.size ?? 0,
      };
    }, fixtureFiles);

    assert.deepEqual(pageErrors, []);
    assert.deepEqual(webgpuMonitor.errors, []);
    assert.deepEqual(res.failures, []);
    assert.equal(res.diagnostics?.vmError ?? null, null);
    assert.ok(
      (res.diagnostics?.vmEntities ?? 0) >= 2,
      `expected CreateMovie entity to remain live (not failed/cleaned), got vmEntities=${res.diagnostics?.vmEntities}`,
    );
    assert.ok(res.frames >= 2, `expected presented frames >= 2, got ${res.frames}`);
    assert.ok(res.shotSize > 100, `expected non-empty movie PNG screenshot, got ${res.shotSize}`);
  } finally {
    await webgpuMonitor.close();
    await page.close();
  }
});
