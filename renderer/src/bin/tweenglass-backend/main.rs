// SPDX-License-Identifier: GPL-3.0-or-later
//! TweenGlass backend: the orchestrator the UI talks to (it replaced the
//! phase-0 Python probe, keeping its command line and JSON-lines protocol):
//! events on stdout (hello, ready, state, stats, windows, checks, error),
//! commands on stdin (list_windows, activate, deactivate, set, checks, state,
//! quit). Logs on stderr.
//!
//! It owns the portal session, the KWin shortcut/window scripts and A/V sync,
//! and runs one tweenglass-renderer per window cast (capture, filters, overlay).

mod audio;
mod checks;
mod kwin;
mod portal;
mod renderer;
mod util;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use zbus::zvariant::OwnedObjectPath;
use std::time::{Duration, Instant};

pub enum Event {
    Command(Value),
    StdinClosed,
    Toggle { app_id: String, title: String, normal: bool, pid: Option<u32> },
    QuitShortcut,
    Windows(String),
    RendererStats { generation: u64, stats: Value },
    RendererFormat { generation: u64, width: u32, height: u32 },
    RendererExited { generation: u64, got_stats: bool },
    /// A window cast started on a worker thread (see App::start_cast).
    Cast { seq: u64, result: Result<portal::Cast> },
}

const FILTERS: &[&str] = &["off", "fsr", "sgsr", "bcas", "bicubic", "sharp_bilinear", "integer", "nearest"];
const SHARPNESS_FILTERS: &[&str] = &["fsr", "sgsr", "bcas"];
/// Let KWin's fullscreen animation settle before reconnecting after a resize.
const RESTART_DEBOUNCE: Duration = Duration::from_millis(600);
/// Turning on may show KDE's window chooser (no pre-selected window): give the user time.
const CAST_START_TIMEOUT: Duration = Duration::from_secs(60);
/// A reconnect reuses the last window and normally takes well under a second;
/// longer means the portal is waiting on a dialog or stuck.
const CAST_RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);

enum CastPurpose {
    /// turning on, or applying settings: spawn a renderer for the cast
    Start { quiet: bool, label: String, reason: &'static str },
    /// a replacement stream for the running renderer (the old one resized or slowed down)
    Reconnect { t: Instant, resized: bool },
}

/// A window cast being opened on a worker thread.
struct PendingCast {
    seq: u64,
    cancel: Arc<AtomicBool>,
    purpose: CastPurpose,
}

#[derive(Clone)]
struct Settings {
    ipc: bool,
    multiplier: u32,
    flow_scale: f64,
    performance: bool,
    no_hud: bool,
    gpu: Option<u32>,
    toggle_keys: String,
    stop_keys: String,
    filter: String,
    sharpness: f64,
    audio_offset: f64,
    no_audio_sync: bool,
    gpu_capture: bool,
    now: bool,
    seconds: f64,
}

fn parse_args() -> Result<Settings> {
    let mut s = Settings {
        ipc: false,
        multiplier: 2,
        flow_scale: 1.0,
        performance: false,
        no_hud: false,
        gpu: None,
        toggle_keys: "Ctrl+Alt+S".into(),
        stop_keys: "Meta+Alt+Q".into(),
        filter: "off".into(),
        sharpness: 0.5,
        audio_offset: 0.0,
        no_audio_sync: false,
        gpu_capture: false,
        now: false,
        seconds: 0.0,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut v = || it.next().ok_or_else(|| anyhow!("{a} needs a value"));
        match a.as_str() {
            "--ipc" => s.ipc = true,
            "--multiplier" => s.multiplier = v()?.parse::<u32>()?.clamp(2, 4),
            "--flow-scale" => s.flow_scale = v()?.parse::<f64>()?.clamp(0.25, 1.0),
            "--performance" => s.performance = true,
            "--no-hud" => s.no_hud = true,
            "--gpu" => s.gpu = Some(v()?.parse()?),
            "--toggle-keys" => s.toggle_keys = v()?,
            "--stop-keys" => s.stop_keys = v()?,
            "--filter" => {
                let f = v()?;
                if !FILTERS.contains(&f.as_str()) {
                    bail!("unknown filter {f}");
                }
                s.filter = f;
            }
            "--sharpness" => s.sharpness = v()?.parse::<f64>()?.clamp(0.0, 1.0),
            "--audio-offset" => s.audio_offset = v()?.parse()?,
            "--no-audio-sync" => s.no_audio_sync = true,
            "--gpu-capture" => s.gpu_capture = true,
            "--now" => s.now = true,
            "--seconds" => s.seconds = v()?.parse()?,
            "--forget" => {
                let _ = std::fs::remove_file(util::token_file());
            }
            "--renderer" => {
                v()?; // accepted for compatibility with the phase-0 probe: there is one renderer now
            }
            "-h" | "--help" => {
                eprintln!(
                    "usage: tweenglass-backend [--ipc] [--multiplier 2-4] [--flow-scale 0.25-1] [--performance] [--no-hud]\n  \
                     [--gpu N] [--toggle-keys K] [--stop-keys K] [--filter NAME] [--sharpness 0-1] [--audio-offset MS]\n  \
                     [--no-audio-sync] [--gpu-capture] [--now] [--seconds N] [--forget]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}"),
        }
    }
    Ok(s)
}

fn emit(kind: &str, data: Value) {
    let mut obj = json!({"type": kind});
    if let (Some(o), Some(d)) = (obj.as_object_mut(), data.as_object()) {
        o.extend(d.clone());
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{obj}");
    let _ = out.flush();
}

static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALLED.store(true, Ordering::Relaxed);
}

struct HalfRate {
    tries: u32,
    seen_full: bool,
    last: Option<Instant>,
}

struct App {
    s: Settings,
    tx: Sender<Event>,
    portal: portal::Portal,
    kwin: Option<kwin::Kwin>,
    audio: audio::AudioSync,
    notifier: util::Notifier,
    renderer_exe: Option<std::path::PathBuf>,
    active: bool,
    target: Option<(String, String)>,
    pid: Option<u32>,
    t0: Instant,
    renderer: Option<renderer::Renderer>,
    /// portal session of the stream the renderer is showing
    session: Option<OwnedObjectPath>,
    pending: Option<PendingCast>,
    cast_seq: u64,
    generation: u64,
    stream_t0: Instant,
    stats: Value,
    per_second: VecDeque<u64>,
    size: Option<(u32, u32)>,
    restarts: u32,
    restart_at: Option<Instant>,
    pending_activate: Option<(Instant, String, String, Option<u32>)>,
    half_rate: HalfRate,
    audio_ticks: u32,
    /// failed attempts to restore a lost toggle shortcut (0 = it works)
    shortcut_failures: u32,
    shortcut_retry_at: Option<Instant>,
    quit: bool,
}

impl App {
    fn base_fps(&self) -> f64 {
        self.stats["unique"].as_f64().unwrap_or(0.0)
    }

    fn proc_ms(&self) -> Option<f64> {
        // The wait for KWin's render (dma-buf fence) happened before arrival in
        // the shared-memory model audio sync was fitted on.
        let lat = self.stats["latency_ms"].as_f64().filter(|l| *l > 0.0)?;
        Some((lat - self.stats["sync_wait_ms"].as_f64().unwrap_or(0.0)).max(0.0))
    }

    fn emit_state(&self, reason: Option<&str>) {
        let target = self.target.as_ref().filter(|_| self.active).map(|(a, t)| json!({"app_id": a, "title": t}));
        emit(
            "state",
            json!({
                "active": self.active,
                "reason": reason,
                "target": target,
                "settings": {
                    "multiplier": self.s.multiplier, "flow_scale": self.s.flow_scale, "performance": self.s.performance,
                    "hud": !self.s.no_hud, "gpu": self.s.gpu, "toggle_keys": self.s.toggle_keys, "filter": self.s.filter,
                    "sharpness": self.s.sharpness, "audio_sync": !self.s.no_audio_sync,
                    "audio_offset_ms": self.s.audio_offset, "gpu_capture": self.s.gpu_capture,
                },
                "renderer": if self.active { Some("rust") } else { None },
            }),
        );
    }

    fn emit_ready(&self) {
        let k = self.kwin.as_ref();
        emit(
            "ready",
            json!({
                "toggle_keys": self.s.toggle_keys,
                "altgr_keys": k.and_then(|k| k.altgr.clone()),
                "shortcuts_ok": k.is_some_and(|k| k.ok),
                "conflicts": k.map(|k| k.conflicts.clone()).unwrap_or_default(),
            }),
        );
    }

    fn notify(&mut self, summary: &str, body: &str, urgent: bool) {
        self.notifier.notify(summary, body, urgent);
    }

    // ------------------------------------------------------------- streams

    /// Open a window cast on a worker thread; the result arrives as Event::Cast.
    /// The main loop never waits on the portal, so the on/off shortcut and the
    /// UI keep working even when KDE shows a dialog or stops answering.
    fn start_cast(&mut self, restore_token: Option<String>, purpose: CastPurpose) {
        self.cancel_pending();
        self.cast_seq += 1;
        let seq = self.cast_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        let timeout = match purpose {
            CastPurpose::Start { .. } => CAST_START_TIMEOUT,
            CastPurpose::Reconnect { .. } => CAST_RECONNECT_TIMEOUT,
        };
        let wait = portal::Wait { cancel: cancel.clone(), timeout };
        let (portal, tx) = (self.portal.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let result = portal.start_window_cast(restore_token, &wait);
            let _ = tx.send(Event::Cast { seq, result });
        });
        self.pending = Some(PendingCast { seq, cancel, purpose });
    }

    /// Abandon the cast being opened: its worker closes the portal request
    /// (and any chooser dialog), and a late result is closed in on_cast.
    fn cancel_pending(&mut self) {
        if let Some(p) = self.pending.take() {
            p.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn on_cast(&mut self, seq: u64, result: Result<portal::Cast>) {
        let Some(pending) = self.pending.take_if(|p| p.seq == seq) else {
            if let Ok(cast) = result {
                self.portal.close(cast.session); // abandoned: turned off or replaced meanwhile
            }
            return;
        };
        match (pending.purpose, result) {
            (CastPurpose::Start { quiet, label, reason }, Ok(cast)) => {
                eprintln!("[backend] PipeWire node {} serial {:?}", cast.node, cast.serial);
                if let Err(e) = self.spawn_renderer(cast) {
                    self.start_failed(&e);
                    return;
                }
                if self.audio.sink.is_none() {
                    self.start_audio();
                }
                self.emit_state(Some(reason));
                if !quiet {
                    self.notify(&format!("TweenGlass ON — {}x", self.s.multiplier), &label, false);
                }
            }
            (CastPurpose::Start { .. }, Err(e)) => self.start_failed(&e),
            (CastPurpose::Reconnect { t, .. }, Ok(cast)) => {
                let swapped = match self.renderer.as_ref() {
                    Some(r) => r.swap_stream(cast.fd, cast.serial),
                    None => Err(anyhow!("no renderer")),
                };
                if let Some(old) = self.session.replace(cast.session) {
                    self.portal.close(old); // after the swap: the overlay never goes blank
                }
                match swapped {
                    Ok(()) => {
                        self.stream_t0 = Instant::now();
                        self.stats = Value::Null;
                        self.per_second.clear();
                        self.size = None;
                        eprintln!("[backend] stream reconnected in {} ms (#{})", t.elapsed().as_millis(), self.restarts);
                    }
                    Err(e) => {
                        eprintln!("[backend] seamless reconnect failed ({e:#}); restarting the renderer");
                        self.teardown_stream();
                        let purpose = CastPurpose::Start { quiet: true, label: String::new(), reason: "reconnected" };
                        self.start_cast(None, purpose);
                    }
                }
            }
            (CastPurpose::Reconnect { resized, .. }, Err(e)) => {
                eprintln!("[backend] reconnect failed: {e:#}");
                if resized {
                    // The old stream stopped at the resize: the overlay would
                    // show a frozen frame over the window. Get out of the way.
                    self.deactivate("Lost the window after it resized — press the shortcut again", false);
                }
                // after a slow-capture retry the current stream still works: keep it
            }
        }
    }

    fn start_failed(&mut self, e: &anyhow::Error) {
        self.deactivate("start failed", true);
        emit("error", json!({"message": format!("Could not capture the window: {e:#}")}));
        self.notify("TweenGlass: could not capture the window", &format!("{e:#}"), true);
    }

    fn spawn_renderer(&mut self, cast: portal::Cast) -> Result<()> {
        let Some(exe) = self.renderer_exe.clone() else {
            self.portal.close(cast.session);
            bail!("tweenglass-renderer not found next to the backend");
        };
        self.generation += 1;
        let opts = renderer::Options {
            filter: &self.s.filter,
            sharpness: self.s.sharpness,
            gpu: self.s.gpu,
            dmabuf: self.s.gpu_capture,
            env: util::lsfg_env(self.s.multiplier, self.s.flow_scale, self.s.performance),
        };
        let mut r = match renderer::Renderer::start(&exe, cast.fd, cast.serial, opts, self.tx.clone(), self.generation) {
            Ok(r) => r,
            Err(e) => {
                self.portal.close(cast.session);
                return Err(e);
            }
        };
        r.set_hud("");
        self.renderer = Some(r);
        self.session = Some(cast.session);
        self.stream_t0 = Instant::now();
        self.stats = Value::Null;
        self.per_second.clear();
        self.size = None;
        Ok(())
    }

    fn teardown_stream(&mut self) {
        self.restart_at = None;
        self.cancel_pending();
        if let Some(r) = self.renderer.take() {
            r.stop();
        }
        if let Some(s) = self.session.take() {
            self.portal.close(s);
        }
    }

    /// Reopen the window cast (resize, stuck stream). The new stream goes to the
    /// running renderer, so the overlay and lsfg-vk never stop; the old portal
    /// session is closed once the new one is live.
    fn restart(&mut self, resized: bool) {
        if !self.active || self.pending.is_some() {
            return;
        }
        self.restarts += 1;
        self.restart_at = None;
        // token returned by the previous Start: same window, no dialog
        self.start_cast(None, CastPurpose::Reconnect { t: Instant::now(), resized });
    }

    fn schedule_restart(&mut self) {
        if self.active {
            self.restart_at = Some(Instant::now() + RESTART_DEBOUNCE);
        }
    }

    /// Apply lsfg-vk / capture-mode settings: they are read when the renderer starts.
    fn restart_presenter(&mut self) {
        if !self.active {
            return;
        }
        self.teardown_stream();
        self.start_cast(None, CastPurpose::Start { quiet: true, label: String::new(), reason: "settings applied" });
    }

    fn audio_target_ms(&self) -> f64 {
        let extra = (self.proc_ms().unwrap_or(0.0) - 3.5).max(0.0);
        (audio::video_latency_ms(self.base_fps()) + extra + self.s.audio_offset).max(0.0)
    }

    fn start_audio(&mut self) {
        if self.s.no_audio_sync || !self.active {
            return;
        }
        let app = self.target.as_ref().map(|t| t.0.clone()).unwrap_or_default();
        let target = self.audio_target_ms();
        if !self.audio.start(self.pid, &app, target) {
            emit("error", json!({"message": "Audio sync unavailable (needs PipeWire with pw-loopback, pw-metadata and pactl)."}));
        }
    }

    fn activate(&mut self, app_id: Option<String>, title: String, quiet: bool, pid: Option<u32>) {
        let mut token = None;
        if let Some(a) = app_id.as_deref() {
            match self.portal.forge_window_token(a, &title) {
                Ok(t) => token = Some(t),
                Err(e) => eprintln!("[backend] could not pre-select the window ({e:#}); the portal will ask"),
            }
        }
        self.active = true;
        self.target = Some((app_id.clone().unwrap_or_default(), title.clone()));
        self.t0 = Instant::now();
        self.pid = pid;
        self.half_rate = HalfRate { tries: 0, seen_full: false, last: None };
        let label = if title.is_empty() { "picked window".to_string() } else { title };
        self.start_cast(token, CastPurpose::Start { quiet, label, reason: "activated" });
    }

    fn deactivate(&mut self, reason: &str, quiet: bool) {
        if !self.active {
            return;
        }
        self.active = false;
        self.audio.stop();
        self.teardown_stream();
        self.emit_state(Some(reason));
        if reason == "quit" || quiet {
            eprintln!("[backend] OFF ({reason})");
        } else {
            self.notify("TweenGlass OFF", reason, false);
        }
    }

    fn on_toggle(&mut self, app_id: String, title: String, normal: bool, pid: Option<u32>) {
        if self.active {
            self.deactivate("toggled off", false);
            return;
        }
        if !normal || app_id.is_empty() {
            let what = if title.is_empty() { "the desktop/panel".to_string() } else { title };
            self.notify("TweenGlass: click the window first", &format!("can't capture {what}"), false);
            return;
        }
        self.activate(Some(app_id), title, false, pid);
    }

    // ------------------------------------------------------------- commands

    fn handle(&mut self, cmd: &Value) {
        match cmd["cmd"].as_str().unwrap_or("") {
            "list_windows" => {
                let parent = unsafe { libc::getppid() } as u32;
                if !self.kwin.as_ref().is_some_and(|k| k.list_windows(Some(parent))) {
                    emit("windows", json!({"items": []}));
                }
            }
            "activate" => {
                if self.active {
                    self.deactivate("switching window", true);
                }
                let app_id = cmd["app_id"].as_str().unwrap_or("").to_string();
                let title = cmd["title"].as_str().unwrap_or("").to_string();
                let pid = cmd["pid"].as_u64().or_else(|| cmd["pid"].as_str().and_then(|p| p.parse().ok())).filter(|p| *p > 0);
                if let (Some(k), Some(id)) = (self.kwin.as_ref(), cmd["id"].as_str()) {
                    k.focus_window(id); // raise it: the overlay mirrors it and clicks land on it
                }
                self.pending_activate = Some((Instant::now() + Duration::from_millis(350), app_id, title, pid.map(|p| p as u32)));
            }
            "deactivate" => self.deactivate("stopped", true),
            "set" => self.set(cmd),
            "checks" => emit("checks", checks::system_checks()),
            "state" => self.emit_state(None),
            "quit" => self.quit = true,
            other => emit("error", json!({"message": format!("unknown command {other:?}")})),
        }
    }

    fn set(&mut self, cmd: &Value) {
        let mut restart = false;
        if let Some(v) = cmd["multiplier"].as_u64() {
            let v = (v as u32).clamp(2, 4);
            restart |= v != self.s.multiplier;
            self.s.multiplier = v;
        }
        if let Some(v) = cmd["flow_scale"].as_f64() {
            let v = v.clamp(0.25, 1.0);
            restart |= v != self.s.flow_scale;
            self.s.flow_scale = v;
        }
        if let Some(v) = cmd["performance"].as_bool() {
            restart |= v != self.s.performance;
            self.s.performance = v;
        }
        if cmd.get("gpu").is_some() {
            let v = cmd["gpu"].as_u64().map(|g| g as u32);
            restart |= v != self.s.gpu;
            self.s.gpu = v;
        }
        if let Some(v) = cmd["hud"].as_bool() {
            self.s.no_hud = !v;
            if self.s.no_hud {
                if let Some(r) = self.renderer.as_mut() {
                    r.set_hud("");
                }
            }
        }
        let mut filter_changed = false;
        if let Some(f) = cmd["filter"].as_str().filter(|f| FILTERS.contains(f) && *f != self.s.filter) {
            self.s.filter = f.to_string();
            filter_changed = true;
        }
        if let Some(v) = cmd["sharpness"].as_f64() {
            let v = v.clamp(0.0, 1.0);
            filter_changed |= v != self.s.sharpness && SHARPNESS_FILTERS.contains(&self.s.filter.as_str());
            self.s.sharpness = v;
        }
        if let Some(v) = cmd["audio_offset_ms"].as_f64() {
            self.s.audio_offset = v.clamp(-200.0, 500.0);
            if self.audio.sink.is_some() {
                let t = self.audio_target_ms();
                self.audio.set_delay(t);
            }
        }
        if let Some(v) = cmd["gpu_capture"].as_bool() {
            if v != self.s.gpu_capture {
                self.s.gpu_capture = v;
                restart = true; // new capture path: restart the renderer on the same window
            }
        }
        if let Some(v) = cmd["audio_sync"].as_bool() {
            self.s.no_audio_sync = !v;
            if self.s.no_audio_sync {
                self.audio.stop();
            } else if self.active && self.audio.sink.is_none() {
                self.start_audio();
            }
        }
        if let Some(k) = cmd["toggle_keys"].as_str().filter(|k| !k.is_empty() && *k != self.s.toggle_keys) {
            self.s.toggle_keys = k.to_string();
            if let Some(kw) = self.kwin.as_mut() {
                kw.register(k, None);
            }
            self.emit_ready();
        }
        if restart {
            self.restart_presenter();
        } else if filter_changed {
            let (f, sh) = (self.s.filter.clone(), self.s.sharpness);
            if let Some(r) = self.renderer.as_mut() {
                r.set_filter(&f, sh); // applied on the next frame
            }
        }
        self.emit_state(Some("settings"));
    }

    // ------------------------------------------------------------- renderer events

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Command(cmd) => self.handle(&cmd),
            Event::StdinClosed => self.quit = true,
            Event::Toggle { app_id, title, normal, pid } => self.on_toggle(app_id, title, normal, pid),
            Event::QuitShortcut => self.quit = true,
            Event::Cast { seq, result } => self.on_cast(seq, result),
            Event::Windows(js) => {
                let items: Value = serde_json::from_str(&js).unwrap_or_else(|_| json!([]));
                emit("windows", json!({"items": items}));
            }
            Event::RendererStats { generation, stats } if generation == self.generation => {
                // New frames, not deliveries: apps like Chrome resend unchanged
                // frames (a 24 fps video arrived ~37 times a second), which
                // looked like a stuck cast and caused needless reconnects.
                self.per_second.push_back(stats["unique_1s"].as_u64().unwrap_or(0));
                while self.per_second.len() > 8 {
                    self.per_second.pop_front();
                }
                self.stats = stats;
            }
            Event::RendererFormat { generation, width, height } if generation == self.generation => {
                let old = self.size.replace((width, height));
                if old.is_some_and(|o| o != (width, height)) {
                    // KWin: a window cast that renegotiates to a new size stops
                    // producing frames. A fresh portal session captures it fine.
                    eprintln!("[backend] source resized to {width}x{height} — reconnecting");
                    self.schedule_restart();
                }
            }
            Event::RendererExited { generation, got_stats } if generation == self.generation && self.active => {
                if got_stats {
                    self.deactivate("renderer stopped", false);
                } else {
                    emit("error", json!({"message": "The renderer could not start (see the log)."}));
                    self.deactivate("start failed", true);
                }
            }
            _ => {} // events from a renderer we already replaced
        }
    }

    // ------------------------------------------------------------- timers

    fn hud_tick(&mut self) {
        let text = format!("{:.0} / {:.0}", self.base_fps(), self.renderer.as_ref().map_or(0.0, |r| r.output_fps(1.0)));
        let hide = self.s.no_hud;
        if let Some(r) = self.renderer.as_mut() {
            r.set_hud(if hide { "" } else { &text });
        }
    }

    fn stats_tick(&self) {
        let Some(r) = self.renderer.as_ref().filter(|_| self.active) else { return };
        emit(
            "stats",
            json!({
                "base": (self.base_fps() * 10.0).round() / 10.0,
                "output": (r.output_fps(2.0) * 10.0).round() / 10.0,
                "capture": (self.base_fps() * 10.0).round() / 10.0,
                "reconnects": self.restarts,
                "audio_delay_ms": self.audio.sink.as_ref().map(|_| self.audio.delay_ms.round()),
                "audio_streams": self.audio.streams(),
                "processing_ms": self.proc_ms().map(|p| (p * 10.0).round() / 10.0),
                "capture_mode": if self.stats["memory"].as_str() == Some("DataType::DmaBuf") { "gpu" } else { "memory" },
                "gpu_capture_unavailable": self.s.gpu_capture && self.stats["memory"].as_str() == Some("DataType::MemFd"),
                "renderer": "rust",
            }),
        );
    }

    fn audio_tick(&mut self) {
        // New streams appear whenever the app starts another video/tab; follow
        // the content frame rate (24/30/60 fps) every few seconds.
        if !self.active || self.audio.sink.is_none() {
            return;
        }
        self.audio.poll();
        self.audio_ticks += 1;
        let settled = self.t0.elapsed() > Duration::from_secs(3);
        if settled && self.audio_ticks % 3 == 0 && self.base_fps() >= 5.0 && self.proc_ms().is_some() {
            let t = self.audio_target_ms();
            self.audio.set_delay(t);
        }
    }

    /// KWin sometimes settles into sending only part of a window cast's frames
    /// (a 60 fps video at exactly 30, or a steady 36-45 after running at 60).
    /// A fresh portal session often comes back at the full rate; it goes to the
    /// running renderer, so retrying costs no visible stop. See half_rate_verdict.
    fn half_rate_watch(&mut self) {
        if !self.active || self.renderer.is_none() || self.restart_at.is_some() || self.pending.is_some() {
            return;
        }
        if self.stream_t0.elapsed() < Duration::from_millis(4500) || self.per_second.len() < 4 {
            return;
        }
        let ps: Vec<u64> = self.per_second.iter().rev().take(4).copied().collect();
        let gap = self.stats["interval_ms_median"].as_f64().unwrap_or(0.0) / 1000.0;
        let limit = match half_rate_verdict(&ps, gap, self.half_rate.seen_full) {
            Verdict::Full => {
                self.half_rate.tries = 0;
                self.half_rate.seen_full = true;
                return;
            }
            Verdict::Fine => return,
            Verdict::Stuck { limit } => limit,
        };
        let rate = ps.iter().sum::<u64>() as f64 / 4.0;
        let spaced = self.half_rate.last.is_none_or(|l| l.elapsed() > Duration::from_secs(5));
        if self.half_rate.tries < limit && spaced {
            self.half_rate.tries += 1;
            self.half_rate.last = Some(Instant::now());
            eprintln!(
                "[backend] capture steady at {rate:.1} fps: reopening the window cast in case KWin is dropping frames (try {}/{limit})",
                self.half_rate.tries
            );
            self.restart(false);
        }
    }

    /// Keep the toggle shortcut alive. Nothing tells us when it stops working
    /// (our KWin script never ran, was unloaded, or kglobalaccel lost the
    /// action), and the keys then silently do nothing until a restart: notice
    /// it and register again.
    fn shortcut_watch(&mut self) {
        if self.shortcut_retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let keys = self.s.toggle_keys.clone();
        let quit_keys = (!self.s.ipc).then(|| self.s.stop_keys.clone());
        let Some(k) = self.kwin.as_mut() else { return };
        let Some(problem) = k.shortcut_problem() else {
            if self.shortcut_failures > 0 {
                eprintln!("[backend] {keys} works again");
                self.shortcut_failures = 0;
                self.shortcut_retry_at = None;
                self.emit_ready();
            }
            return;
        };
        eprintln!("[backend] {keys} stopped working ({problem}) — registering it again");
        k.register(&keys, quit_keys.as_deref());
        let Some(problem) = k.shortcut_problem() else {
            eprintln!("[backend] {keys} restored");
            self.shortcut_failures = 0;
            self.shortcut_retry_at = None;
            self.emit_ready();
            return;
        };
        self.shortcut_failures += 1;
        let wait = Duration::from_secs((5u64 << self.shortcut_failures.min(6)).min(300));
        self.shortcut_retry_at = Some(Instant::now() + wait);
        eprintln!("[backend] WARNING: could not restore {keys} ({problem}); retrying in {}s", wait.as_secs());
        if self.shortcut_failures == 1 {
            let conflicts = self.kwin.as_ref().map(|k| k.conflicts.join("; ")).unwrap_or_default();
            let body = if conflicts.is_empty() {
                "Use the window list in the app meanwhile.".to_string()
            } else {
                format!("Also bound to {conflicts}. Free it in System Settings → Shortcuts.")
            };
            self.notify(&format!("TweenGlass: {keys} stopped working"), &body, true);
        }
        self.emit_ready();
    }

    fn progress(&self) {
        if self.active {
            eprintln!(
                "[backend] t+{}s capture={} unique={} output={:.1}fps reconnects={}",
                self.t0.elapsed().as_secs(),
                self.stats["capture"],
                self.stats["unique"],
                self.renderer.as_ref().map_or(0.0, |r| r.output_fps(5.0)),
                self.restarts
            );
        }
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    /// capture at (near) full rate
    Full,
    /// paused, fluctuating, or a plausible content rate: leave it alone
    Fine,
    /// stuck below the content rate: reconnect up to `limit` times
    Stuck { limit: u32 },
}

/// `per_second`: delivered frames in each of the last 4 seconds; `gap`: median
/// frame interval (s). A steady 31-48 counts only after the window was seen at
/// full rate; a clean 30 looks exactly like a 30 fps video, so it gets one retry
/// (two after a full-rate period).
fn half_rate_verdict(per_second: &[u64], gap: f64, seen_full: bool) -> Verdict {
    let sum: u64 = per_second.iter().sum();
    if per_second.len() < 4 || sum < 20 {
        return Verdict::Fine; // paused / static window
    }
    if sum as f64 / 4.0 > 48.0 {
        return Verdict::Full;
    }
    if per_second.iter().max().unwrap() - per_second.iter().min().unwrap() > 6 {
        return Verdict::Fine; // fluctuating: the app's own pace, not a stuck capture
    }
    if per_second.iter().all(|r| (31..=48).contains(r)) {
        // Only a drop from full rate is KWin's degradation; starting there is
        // the app's own pace (YouTube in Chrome can deliver ~36-44 fps).
        if seen_full {
            Verdict::Stuck { limit: 2 }
        } else {
            Verdict::Fine
        }
    } else if per_second.iter().all(|r| (27..=32).contains(r)) && (0.030..=0.0367).contains(&gap) {
        Verdict::Stuck { limit: if seen_full { 2 } else { 1 } }
    } else {
        Verdict::Fine
    }
}

fn spawn_stdin(tx: Sender<Event>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(v) => {
                    let _ = tx.send(Event::Command(v));
                }
                Err(e) => emit("error", json!({"message": format!("bad command {:?}: {e}", &line[..line.len().min(200)])})),
            }
        }
        let _ = tx.send(Event::StdinClosed); // EOF: the UI went away
    });
}

fn main() -> Result<()> {
    let s = parse_args()?;
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGHUP, on_signal as *const () as usize);
    }
    let (tx, rx): (Sender<Event>, Receiver<Event>) = channel();
    let conn = zbus::blocking::Connection::session().context("connect to the session bus")?;
    let portal = portal::Portal::new(conn.clone())?;
    let kwin = match kwin::Kwin::new(&conn, tx.clone()) {
        Ok(mut k) => {
            k.register(&s.toggle_keys, if s.ipc { None } else { Some(s.stop_keys.as_str()) });
            Some(k)
        }
        Err(e) => {
            eprintln!("[backend] KWin integration unavailable: {e:#}");
            None
        }
    };
    let mut app = App {
        renderer_exe: checks::renderer_path(),
        s,
        tx: tx.clone(),
        portal,
        kwin,
        audio: audio::AudioSync::new(),
        notifier: util::Notifier::new(),
        active: false,
        target: None,
        pid: None,
        t0: Instant::now(),
        renderer: None,
        session: None,
        pending: None,
        cast_seq: 0,
        generation: 0,
        stream_t0: Instant::now(),
        stats: Value::Null,
        per_second: VecDeque::new(),
        size: None,
        restarts: 0,
        restart_at: None,
        pending_activate: None,
        half_rate: HalfRate { tries: 0, seen_full: false, last: None },
        audio_ticks: 0,
        shortcut_failures: 0,
        shortcut_retry_at: None,
        quit: false,
    };
    if app.renderer_exe.is_none() {
        eprintln!("[backend] WARNING: tweenglass-renderer not found next to the backend");
    }

    if app.s.ipc {
        spawn_stdin(tx.clone());
        emit("hello", json!({"protocol": 1}));
        app.emit_ready();
        app.emit_state(Some("started"));
    } else if app.s.now || app.kwin.as_ref().is_none_or(|k| !k.ok) {
        app.activate(None, String::new(), false, None);
    } else if let Some(c) = app.kwin.as_ref().map(|k| k.conflicts.clone()).filter(|c| !c.is_empty()) {
        let keys = app.s.toggle_keys.clone();
        app.notify(
            &format!("TweenGlass: {keys} is taken"),
            &format!("Also bound to {}. Free it in System Settings → Shortcuts, or use --toggle-keys.", c.join("; ")),
            true,
        );
    } else {
        let keys = app.s.toggle_keys.clone();
        app.notify("TweenGlass ready", &format!("Click the video window and press {keys}"), false);
    }

    let started = Instant::now();
    let mut next = [Instant::now(); 6]; // stats, hud, audio, watchdog, progress, shortcut
    let periods = [1000, 500, 1000, 1000, 5000, 5000].map(Duration::from_millis);
    while !app.quit && !SIGNALLED.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ev) => app.on_event(ev),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        if app.pending_activate.as_ref().is_some_and(|p| now >= p.0) {
            let (_, app_id, title, pid) = app.pending_activate.take().unwrap();
            app.activate(Some(app_id).filter(|a| !a.is_empty()), title, true, pid);
        }
        if app.restart_at.is_some_and(|t| now >= t) {
            app.restart_at = None;
            app.restart(true);
        }
        for (i, n) in next.iter_mut().enumerate() {
            if now >= *n {
                *n = now + periods[i];
                match i {
                    0 if app.s.ipc => app.stats_tick(),
                    1 => app.hud_tick(),
                    2 => app.audio_tick(),
                    3 => app.half_rate_watch(),
                    4 => app.progress(),
                    5 => app.shortcut_watch(),
                    _ => {}
                }
            }
        }
        if app.s.seconds > 0.0 && started.elapsed().as_secs_f64() >= app.s.seconds {
            break;
        }
    }
    // Always close the renderer, the loopback and the KWin script.
    app.deactivate("quit", true);
    app.audio.stop();
    if let Some(k) = app.kwin.as_mut() {
        k.shutdown();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{half_rate_verdict, Verdict};

    #[test]
    fn half_rate_watchdog_decisions() {
        // healthy 60 fps capture
        assert_eq!(half_rate_verdict(&[60, 60, 59, 60], 0.0167, false), Verdict::Full);
        // KWin's lock at exactly 30 (seen on Plasma 6.8): one retry, two if we saw ~60 before
        assert_eq!(half_rate_verdict(&[30, 30, 30, 30], 0.0333, false), Verdict::Stuck { limit: 1 });
        assert_eq!(half_rate_verdict(&[30, 30, 30, 30], 0.0333, true), Verdict::Stuck { limit: 2 });
        // a steady ~40 after running at 60: KWin degraded the cast, 2 retries
        assert_eq!(half_rate_verdict(&[41, 40, 42, 41], 0.024, true), Verdict::Stuck { limit: 2 });
        // ~36-44 from the start (YouTube in Chrome, the user's 2026-11-30 log): leave it alone
        assert_eq!(half_rate_verdict(&[36, 37, 36, 36], 0.027, false), Verdict::Fine);
        // YouTube in Chrome dips for a second (53 -> 37): still full rate on average, no reconnect
        assert_eq!(half_rate_verdict(&[53, 37, 54, 52], 0.019, false), Verdict::Full);
        // a deeper dip: fluctuating, the app's own pace, no reconnect
        assert_eq!(half_rate_verdict(&[45, 30, 46, 44], 0.022, false), Verdict::Fine);
        // a real 24 fps film is not "stuck"
        assert_eq!(half_rate_verdict(&[24, 24, 24, 24], 0.0417, false), Verdict::Fine);
        // paused video: nothing arrives
        assert_eq!(half_rate_verdict(&[0, 1, 0, 0], 0.0, false), Verdict::Fine);
        // not enough history yet
        assert_eq!(half_rate_verdict(&[30, 30], 0.0333, false), Verdict::Fine);
    }
}
