# Retrom browser integration (QLIE & N2System)

`main` mirrors upstream `xmoezzz/CrySirror`. Retrom maintains `retrom/g673bb4977612`,
based on upstream commit `673bb4977612b3da4fb4f4c6055700b96e8900dc`.
Use `feat/*`, `fix/*`, `build/*`, or `sync/upstream-*` branches for changes.
The authoritative baseline, ABI, and immutable release names are in `retrom-fork.json`.

## Architecture

- `crates/crysirror-retrom-web` provides the shared browser web host (`WebAssetReader` with
  root and mount-prefix `AssetLayer::archive_at`, `WebDesktopProvider`, safe WebGPU -> WebGL2
  `BrowserGpuSurface`, cooperative `WebSessionCore<H>`, soft-limited 48 kHz PCM audio mixing,
  CJK IME / `TextField` dispatch, font registration, and `RTXTTHK1` text-hook parsing).
- `crates/crysirror-qlie-web` (`qlie.mjs` / `qlie-worker.mjs` / `qlie_bg.wasm`, `qlie-host-v1`)
  compiles CrySirror's QLIE adapter (`FilePack` 1.0–3.1 + `EVB`), Ogg/Theora + IMOAVI decoders,
  and Vorbis/WAV mixer to `wasm32-unknown-unknown`.
- `crates/crysirror-n2system-web` (`n2system.mjs` / `n2system-worker.mjs` / `n2system_bg.wasm`,
  `n2system-host-v1`) compiles CrySirror's N2System adapter (`NPA\x01`, `NPK2`, `NPA-SG`, `PAK`,
  unpacked `nss/`), generic zero-whitelist two-tier PE + known-header NPA key extraction,
  dynamic NTFS-order bank-prefixed archive mounting, MPEG-1/2 + Theora + WMV decoders, TGA/DDS
  image support, and Vorbis/WAV/MP3 audio mixing to `wasm32-unknown-unknown`.
- Both targets share `audio-worklet.mjs` (`crysirror-output` processor) and pinned Pan-CJK SC
  `font.ttf` (`NotoSansCJKsc-Regular.otf`) inside one unified `crysirror` release (`crysirror-host-v1`),
  built with `wasm-bindgen 0.2.129` and `wasm-opt` (Binaryen 134).
- All upstream crates retain their original default features; slim web builds opt in to
  feature gates (`vn-shaders`, `vn-2d`, `qlie`, `n2system`, `aes`, `tga`, `dds`, `mp3`,
  `video-theora`, `video-imoavi`, `video-mpeg`, `video-wmv`) so the fork remains sync-friendly
  with upstream CrySirror.
- Game files arrive on demand over Retrom Public Content I/O (`SYNC_WORKER` with
  `SharedArrayBuffer` + `Atomics.wait` fallback) via `WebAssetReader` (`is_immutable() -> true`),
  with zero whole-archive buffering.
- Native saves synchronize through `SaveStoreBase` using lowercase sorted paths for Retrom
  `GAME_SAVE` checkpoints:
  - **QLIE** (`qlie-save-files-v1`): classifies `IMOSAVE110` slots vs deferred `SystemData.dat` / `Config.txt`.
  - **N2System** (`n2system-save-files-v1`): classifies validated `n2system-v1/slots/0001..9998.json`
    (`format: "n2system-slot"`, `schema: 1`, matching `slot`) as real progress saves while deferring
    `n2system-v1/common.json`, `common/val.npf`, transient auto-suspend slot `9999`, `thum.npf`,
    and `WriteFile` paths (`triggerSync: false`, exit flush with `screenshotUnchanged: true`).
- Overlay patches (`overlayRoots`, `overlayFontPath`, `textEncoding`, plus QLIE `gbkWrappers` /
  `relaxedRuby`) are applied with strict `.retrom/` isolation outside active overlay roots.
- Universal Retrom `RTXTTHK1` text-hook translation tables (`options.textHook`, shared parser in
  `crates/crysirror-translation/src/retrom_text_hook.rs`) are validated fail-fast
  (`QLIE_TEXT_HOOK_INVALID` / `N2SYSTEM_TEXT_HOOK_INVALID`), cloned before Worker transfer so
  caller buffers are never neutered, preserve engine markup, and enforce CJK `"default"` font
  priority when `FONT_PRIORITY` is set.
- Audio streams interleaved stereo 48 kHz f32 PCM from the Worker directly to
  `audio-worklet.mjs`.
- CJK IME text input and `FileDialog` prompts render strictly inside the canvas container
  without blocking Retrom's top-bar controls or invoking native browser dialogs.

## Build candidate

```sh
.github/rpg-runtime/build-candidate.sh /absolute/empty/output
```
