# TweenGlass — roadmap

## Phase 0: validation (Python probe, throwaway)
`tools/phase0/probe.py`: portal window capture → PipeWire → `vulkansink`, with lsfg-vk on.

Exit criteria:
- [x] DRM video (Widevine in Chrome) appears in the capture, not a black frame. Netflix itself is untested.
- [x] The cadence of unique frames is close to the content fps (≈24 for films, ≈60 for 60 fps YouTube), with a low interval stdev.
- [x] lsfg-vk logs `Using profile ... (environment)` and initializes a swapchain with no errors.
- [ ] Visually, the interpolated output looks smoother than the source.
- [x] The same checks pass on the dGPU (RTX 3050 laptop), not only on the iGPU.

## Phase 1: renderer MVP (Rust)
Started 2026-11-29 (`renderer/`), in two stages so the Python path stays the fallback until parity:
- **Stage A — frame path in Rust.** `probe.py` keeps the KDE-specific orchestration that already works (portal with forged restore token, KWin shortcut/window scripts, A/V sync, UI IPC) and hands the PipeWire fd + node serial to `tweenglass-renderer`, which replaces GStreamer + `overlay.py`. Milestones: (1) capture ✅ 2026-11-29 — steady 60 fps from a 1440p60 window; (2) layer-shell + Vulkan presenter on the dGPU (lsfg-vk hooks it) ✅ 2026-11-29 — 60 → 120 fps in 5/5 runs, ~2 ms per present, 0/20 torn screenshots; (3) dma-buf import on the presenting GPU ✅ 2026-11-29 — KWin's linear buffer is imported as a VkBuffer and copied on the GPU (~1.4 ms) after waiting for its implicit fence (KWin hands buffers over ~10 ms before the iGPU finishes them: without the wait we copied half-drawn frames); duplicates are detected from 4096 samples the GPU copies out (CPU reads of a dma-buf cost ~9 ms); falls back to shared memory if the import fails; (4) filters as Vulkan shaders on the presenting GPU ✅ 2026-11-29 — generated from `filters.py` by `renderer/shaders/gen.py`; all 7 filters hold 60 → 120 fps at 1440p, 1:1 and 2.67× upscale, <1 ms per present (the GL path on the iGPU ran at 13–16 fps, 60–95 ms/frame); (5) probe.py/UI integration with the Python path as fallback ✅ 2026-11-30 — `RustSink` in probe.py runs one renderer per stream (stdin: filter/hud/quit, stdout: stats/format events); live filter switch, 14 px fps counter, resize reconnect (~200 ms), capture-mode switch, deactivate/reactivate/quit without leftovers, automatic fallback to Python when the binary is missing or dies at start; Diagnostics shows the renderer.
- **Stage B — orchestration in Rust** ✅ 2026-11-30 — `tweenglass-backend` (portal over zbus with the forged KDE token, KWin scripts and shortcut conflicts, A/V sync, diagnostics, the same JSON-lines protocol and command line as probe.py) drives one renderer per cast; the Electron app starts it. Verified against probe.py (identical diagnostics, byte-identical KDE token, same session behaviour), then `tools/phase0` (probe.py, overlay.py, audio_sync.py) was retired; the filter GLSL moved to `renderer/shaders/filters.py`.

- `ashpd` portal session with a restore token, and `pipewire-rs` stream (SHM first, then DMA-BUF import with an SHM fallback).
- Vulkan presenter with `ash`, FIFO present, **presenting only when a new unique frame arrives**.
- Wayland `zwlr_layer_shell_v1` overlay: fullscreen on the source's output, empty input region (click-through), native pixels under fractional scaling (`wp_fractional_scale_v1` + `wp_viewporter`).
- Refresh rate auto-detected from `wl_output`, and content fps measured live → multiplier suggestion.
- GPU selection: pin to the dGPU on hybrid laptops (lsfg-vk must run on the presenting GPU).
- JSON-over-stdio control protocol (start/stop/settings/stats).

## Phase 2: UI (Electron + React + shadcn/ui) — first version done (2026-11-17)
Built on the Python backend (`probe.py --ipc`) until the Rust renderer exists: tray, window list with icons (activate = focus the window + forged portal restore token, no dialog), live base/output fps, live settings (lsfg settings restart the presenter on the same window), shortcut recorder with conflict warning, first-run doctor, pt-BR/en. Still open: thumbnails, presets, GlobalShortcuts portal outside KDE.
- 2026-11-17: A/V sync (app audio through a `pw-loopback --delay` of `1 frame + 5 ms + filter time`), GPU filters (FSR 1, SGSR, BCAS, bicubic, sharp bilinear, integer, nearest). Next filters: NIS, Anime4K (multi-pass, needs named intermediate textures), xBR. The Rust renderer should run the filters in Vulkan on the presenting GPU to drop the GL upload/download (~4 ms).

- Window picker (portal) with a live thumbnail, one large **Activate** button, and a global shortcut (GlobalShortcuts portal).
- Presets: Film/series, YouTube 60, Game; auto-suggested from measured fps and display Hz.
- Advanced: multiplier, flow scale, performance mode, GPU, on-screen FPS counter.
- Tray icon.
- First-run doctor: lsfg-vk layer present? Lossless.dll found in **any** Steam library (parse `libraryfolders.vdf`)? Which GPU? Is the driver healthy?

## Phase 3: reach
- "Follow window" mode (KWin script reports window geometry).
- GNOME fallback (XWayland always-on-top window plus an XShape input pass-through).
- MAKO backend (adaptive target fps, e.g. 24 → 120 Hz).
- Packaging: AppImage, .deb, .rpm, AUR (no Flatpak at first: the sandbox hides host Vulkan layers).

## Hard rules
- Never bundle or redistribute lsfg-vk (CC BY-NC-ND 4.0) or any Lossless Scaling file.
- Never edit the user's `~/.config/lsfg-vk/conf.toml`. Use per-process env vars (`LSFGVK_ENV=1`, `LSFGVK_MULTIPLIER`, `LSFGVK_FLOW_SCALE`, `LSFGVK_PERFORMANCE_MODE`, `LSFGVK_DLL_PATH`) or a private `LSFGVK_CONFIG`.
