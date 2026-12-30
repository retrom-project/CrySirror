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
- Universal Retrom `RTXTTHK1` text-hook translation tables (`options.textHook`, shared parser in
  `crates/crysirror-translation/src/retrom_text_hook.rs`) are validated fail-fast
  (`QLIE_TEXT_HOOK_INVALID`), cloned before Worker transfer so caller buffers are never neutered,
  and mounted across QLIE scenario expansion (`by_id`, `speakers`, `by_text`, `^select` choices),
  display messages (`msg`/`btn`/`sbtn` `\o`/`\t` preserving `[f,...]`/`[s,...]`/`[c,...]`/`[pc,...]`/
  `[rb,...]`/`[n]`/`[w,...]` markup), backlog (`log \a`/`\o`/`\s` without breaking voice columns or
  `cfg \?cv*` character voice lookup), save-slot previews (`sys \n`/`\n2`), modal dialogs (`dlgs`),
  and window captions (`sys \tc`).
  - Canonical `by_id` keys use `<canonical_script>#<line>` or `<canonical_script>\0<line>` (1-based
    script line number, plus `:<choice_index>` for multi-choice `^select` lines); bare sequential
    IDs and `.json` file paths are rejected from scoped `by_id` lookups to prevent MTool/GalTransl
    collisions.
  - When the `RTXTTHK1` `FONT_PRIORITY` flag (`1 << 0`) is set, `"default"` (`overlayFontPath` if
    configured, otherwise Retrom's bundled Pan-CJK SC `font.ttf`) takes priority ahead of
    game-bundled JP fonts (`ExtFont[n]` / `fontdata.txt` / loose `.ttf`) so Chinese glyphs never
    render as tofu.
  - Runtime diagnostics expose `textHookLoaded`, `textHookFontPriority`, `textHookExtCjk`, and
    `textHookHits`.
- Audio streams interleaved stereo 48 kHz f32 PCM from the Worker directly to
  `audio-worklet.mjs`.
- CJK IME text input and `FileDialog` prompts render strictly inside the canvas container
  without blocking Retrom's top-bar controls or invoking native browser dialogs.

## Build candidate

```sh
.github/rpg-runtime/build-candidate.sh /absolute/empty/output
```
