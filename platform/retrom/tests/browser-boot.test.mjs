// SPDX-License-Identifier: MPL-2.0
// Headless Chromium smoke test for the built QLIE candidate/release bundle.
// Builds a minimal synthetic FilePackVer1.0 fixture in memory (no checked-in binary assets),
// boots `qlie.mjs` + `qlie-worker.mjs` + `qlie_bg.wasm` on WebGPU/WebGL2, verifies frame
// presentation, screenshot, pause/resume, save error semantics, and clean close.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import http from "node:http";
import path from "node:path";
import { after, before, test } from "node:test";
import { chromium } from "playwright-core";

const releaseDir = process.env.QLIE_RELEASE_DIR
  ? path.resolve(process.env.QLIE_RELEASE_DIR)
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
  assert.ok(releaseDir, "QLIE_RELEASE_DIR must point to a built candidate/release directory");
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
    args: ["--enable-unsafe-swiftshader"],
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
  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    const result = await page.evaluate((files) => globalThis.__bootTest(files), fixtureFiles);
    assert.equal(result.abi, "qlie-host-v1");
    assert.equal(result.crossOriginIsolated, true);
    assert.deepEqual(result.errors, []);
    assert.deepEqual(pageErrors, []);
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
    await page.close();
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
