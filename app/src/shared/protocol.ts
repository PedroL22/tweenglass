// SPDX-License-Identifier: GPL-3.0-or-later
// JSON-over-stdio protocol between the UI and the capture backend
// (renderer/: tweenglass-backend --ipc). One JSON object per line in each direction.

export const FILTERS = ["off", "fsr", "sgsr", "bcas", "bicubic", "sharp_bilinear", "integer", "nearest"] as const;
export type FilterId = (typeof FILTERS)[number];
/** Filters whose result depends on the sharpness setting. */
export const SHARPNESS_FILTERS: readonly FilterId[] = ["fsr", "sgsr", "bcas"];

export interface Settings {
  multiplier: 2 | 3 | 4;
  flow_scale: number; // 0.25 – 1.0
  performance: boolean;
  hud: boolean;
  gpu: number | null; // Vulkan device index, null = discrete GPU
  toggle_keys: string; // KDE shortcut, e.g. "Ctrl+Alt+S"
  filter: FilterId;
  sharpness: number; // 0 – 1
  audio_sync: boolean; // delay the app's audio by the overlay's video latency
  audio_offset_ms: number; // added to the automatic delay
  gpu_capture: boolean; // zero-copy capture (dma-buf straight to the overlay)
}

export const DEFAULT_SETTINGS: Settings = {
  multiplier: 2,
  flow_scale: 1,
  performance: false,
  hud: true,
  gpu: null,
  toggle_keys: "Ctrl+Alt+S",
  filter: "off",
  sharpness: 0.5,
  audio_sync: true,
  audio_offset_ms: 0,
  gpu_capture: false,
};

/** UI theme. A UI-only preference: it never goes to the backend. */
export const THEMES = ["system", "light", "dark"] as const;
export type ThemePref = (typeof THEMES)[number];

export interface WindowInfo {
  id: string;
  app_id: string;
  title: string;
  fullscreen: boolean;
  minimized: boolean;
  active: boolean;
  pid?: number;
  /** data: URL resolved by the main process from the app's .desktop file */
  icon?: string | null;
}

export interface Gpu {
  index: number;
  name: string;
  vendor: string;
  device: string;
  discrete: boolean;
}

export interface Checks {
  lsfg_layer: string | null;
  lossless_dll: string | null;
  gpus: Gpu[];
  desktop: string;
  wayland: boolean;
  layer_shell: boolean;
  pipewire_capture: boolean;
  display: { width: number; height: number; hz: number } | null;
  /** path of the renderer binary (null: not built) */
  renderer: string | null;
}

export interface StateEvent {
  type: "state";
  active: boolean;
  reason: string | null;
  target: { app_id: string | null; title: string | null } | null;
  settings: Settings;
  /** presenter in use while active */
  renderer?: "rust" | null;
}

export interface ReadyEvent {
  type: "ready";
  toggle_keys: string;
  altgr_keys: string | null;
  shortcuts_ok: boolean;
  conflicts: string[];
}

export interface StatsEvent {
  type: "stats";
  base: number;
  output: number;
  capture: number;
  reconnects: number;
  /** delay currently applied to the app's audio, null when audio sync is off */
  audio_delay_ms: number | null;
  audio_streams: number;
  /** capture -> presenter processing time (ms), includes the filter */
  processing_ms: number | null;
  /** how frames reach the overlay right now */
  capture_mode: "gpu" | "memory";
  /** GPU capture was requested but KWin or the GPU can't do it (this session) */
  gpu_capture_unavailable: boolean;
  renderer?: "rust";
}

export type BackendEvent =
  | { type: "hello"; protocol: number }
  | ReadyEvent
  | StateEvent
  | StatsEvent
  | { type: "windows"; items: WindowInfo[] }
  | ({ type: "checks" } & Checks)
  | { type: "error"; message: string }
  | { type: "backend-exit"; code: number | null; restarting: boolean };

export type BackendCommand =
  | { cmd: "list_windows" }
  | { cmd: "activate"; id: string; app_id: string; title: string; pid?: number }
  | { cmd: "deactivate" }
  | ({ cmd: "set" } & Partial<Settings>)
  | { cmd: "checks" }
  | { cmd: "state" }
  | { cmd: "quit" };

/** Last value of each event kind, so a freshly (re)loaded window can render at once. */
export interface Snapshot {
  ready: ReadyEvent | null;
  state: StateEvent | null;
  stats: StatsEvent | null;
  checks: Checks | null;
  windows: WindowInfo[];
  settings: Settings;
  backendAlive: boolean;
  /** last error while the backend isn't running (e.g. not built), shown on open */
  backendError?: string | null;
}

export interface TweenGlassApi {
  snapshot(): Promise<Snapshot>;
  send(cmd: BackendCommand): Promise<void>;
  onEvent(listener: (event: BackendEvent) => void): () => void;
  hide(): Promise<void>;
  quit(): Promise<void>;
  /** saved theme, read synchronously so the first paint already uses it */
  theme: ThemePref;
  setTheme(theme: ThemePref): Promise<void>;
}
