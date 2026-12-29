# Retrom browser integration (QLIE)

`main` mirrors upstream `xmoezzz/CrySirror`. Retrom maintains `retrom/g673bb4977612`,
based on upstream commit `673bb4977612b3da4fb4f4c6055700b96e8900dc`.
Use `feat/*`, `fix/*`, `build/*`, or `sync/upstream-*` branches for changes.
The authoritative baseline, ABI, and immutable release names are in `retrom-fork.json`.

## Architecture

- `crates/crysirror-qlie-web` compiles CrySirror's QLIE adapter, slim runtime, slim wgpu 2D
  renderer (WebGPU + WebGL2 fallback), Ogg/Theora + IMOAVI cooperative media decoders, and
  Vorbis/WAV software audio mixer to `wasm32-unknown-unknown` using `wasm-bindgen 0.2.129`
  and `wasm-opt` (Binaryen 134).
- All upstream crates retain their original default features; slim web builds opt in to
  feature gates (`qlie-shaders`, `qlie-2d`, `qlie`, `video-theora`, `video-imoavi`) so the
  fork remains sync-friendly with upstream CrySirror.
- Game files arrive on demand over Retrom Public Content I/O (`SYNC_WORKER` with
  `SharedArrayBuffer` + `Atomics.wait` fallback) via `WebAssetReader` (`is_immutable() -> true`),
  mounting `FilePack` 1.0–3.1 and `EVB` containers directly with zero whole-pack buffering.
- Native QLIE saves (`IMOSAVE110` slots vs deferred `SystemData.dat` / `Config.txt`) synchronize
  through `SaveStore` using lowercase sorted paths for Retrom `GAME_SAVE` checkpoints.
- Overlay patches (`overlayRoots`, `overlayFontPath`, `textEncoding`, `gbkWrappers`,
  `relaxedRuby`) are applied with strict `.retrom/` isolation outside active overlay roots.
- Audio streams interleaved stereo 48 kHz f32 PCM from the Worker directly to
  `audio-worklet.mjs`.
- CJK IME text input and `FileDialog` prompts render strictly inside the canvas container
  without blocking Retrom's top-bar controls or invoking native browser dialogs.

## Build candidate

```sh
.github/rpg-runtime/build-candidate.sh /absolute/empty/output
```
