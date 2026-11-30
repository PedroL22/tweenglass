// SPDX-License-Identifier: GPL-3.0-or-later
//! TweenGlass renderer (Rust) — stage A, milestone 1: window capture.
//!
//! The Python orchestrator (tools/phase0/probe.py) opens the xdg-desktop-portal
//! ScreenCast session (KDE restore-token tricks, shortcuts, audio sync, UI IPC)
//! and hands us the PipeWire remote fd plus the window's node serial. This
//! binary owns the frame path: capture now; Vulkan overlay, dma-buf import and
//! filters on the presenting GPU in the next milestones.
//!
//! Protocol, one JSON object per line:
//! * stdout: `{"type": "stats", ...}` every second, `{"type": "format", ...}`
//!   when the stream (re)negotiates;
//! * stdin: `{"cmd": "filter", "name": "fsr", "sharpness": 0.5}`,
//!   `{"cmd": "hud", "text": "60 / 120"}`, `{"cmd": "quit"}` (EOF quits too).
//! Human logs go to stderr.

mod capture;
mod filter;
mod hud;
mod present;

use anyhow::{bail, Context, Result};
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct Args {
    pw_fd: Option<i32>,
    target: Option<String>,
    seconds: f64,
    present: bool,
    gpu: Option<usize>,
    dmabuf: bool,
    filter: String,
    sharpness: f32,
}

fn parse_args() -> Result<Args> {
    let mut args = Args { pw_fd: None, target: None, seconds: 0.0, present: false, gpu: None, dmabuf: true, filter: "off".into(), sharpness: 0.5 };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--pw-fd" => args.pw_fd = Some(value()?.parse().context("--pw-fd")?),
            "--target" => args.target = Some(value()?),
            "--seconds" => args.seconds = value()?.parse().context("--seconds")?,
            "--present" => args.present = true,
            "--gpu" => args.gpu = Some(value()?.parse().context("--gpu")?),
            "--no-dmabuf" => args.dmabuf = false,
            "--filter" => args.filter = value()?,
            "--sharpness" => args.sharpness = value()?.parse().context("--sharpness")?,
            "-h" | "--help" => {
                eprintln!("usage: tweenglass-renderer [--pw-fd FD] [--target NODE_SERIAL] [--seconds N] [--present [--gpu N] [--no-dmabuf] [--filter NAME [--sharpness 0..1]]]");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}"),
        }
    }
    Ok(args)
}

fn main() -> Result<()> {
    let args = parse_args()?;
    // SAFETY: the parent passed this descriptor to us (pass_fds) and nothing
    // else in this process owns it.
    let fd = args.pw_fd.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    let presenter = if args.present { Some(Rc::new(present::Presenter::start(args.gpu)?)) } else { None };
    if let Some(p) = &presenter {
        p.set_filter(&args.filter, args.sharpness)?;
    }
    let quit = Arc::new(AtomicBool::new(false));
    spawn_control(presenter.as_ref().map(|p| p.control()), quit.clone());
    let sink = presenter.clone().map(|p| p as Rc<dyn capture::FrameSink>);
    let result = capture::run(fd, args.target, args.seconds, sink, args.dmabuf, quit);
    drop(presenter); // stops the present loop and tears the overlay down
    result
}

/// Read commands from stdin (the orchestrator). EOF means the parent is gone: quit.
fn spawn_control(control: Option<present::Control>, quit: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(cmd) = serde_json::from_str::<serde_json::Value>(&line) else {
                eprintln!("[renderer] bad command: {line}");
                continue;
            };
            match (cmd["cmd"].as_str(), control.as_ref()) {
                (Some("quit"), _) => break,
                (Some("filter"), Some(c)) => {
                    let name = cmd["name"].as_str().unwrap_or("off");
                    let sharp = cmd["sharpness"].as_f64().unwrap_or(0.5) as f32;
                    if let Err(e) = c.set_filter(name, sharp) {
                        eprintln!("[renderer] {e:#}");
                    }
                }
                (Some("hud"), Some(c)) => c.set_hud(cmd["text"].as_str().unwrap_or("")),
                _ => eprintln!("[renderer] unknown command: {line}"),
            }
        }
        quit.store(true, Ordering::Relaxed);
    });
}

impl capture::FrameSink for present::Presenter {
    fn frame(&self, width: u32, height: u32, src: present::Source, arrived: std::time::Instant) -> Result<bool> {
        self.slots.upload(width, height, src, arrived)
    }

    fn dmabuf_import(&self) -> bool {
        self.slots.dmabuf_import()
    }

    fn forget_buffers(&self) {
        self.slots.forget_imports();
    }

    fn stats(&self) -> serde_json::Value {
        use std::sync::atomic::Ordering::Relaxed;
        serde_json::json!({
            "presents": self.stats.presents.load(Relaxed),
            "present_ms": self.stats.present_us.load(Relaxed) as f64 / 1000.0,
            "upload_ms": self.slots.upload_us.load(Relaxed) as f64 / 1000.0,
            "latency_ms": self.stats.latency_us.load(Relaxed) as f64 / 1000.0,
            "sync_wait_ms": self.slots.sync_us.load(Relaxed) as f64 / 1000.0,
            "replaced": self.slots.replaced.load(Relaxed),
            "dropped": self.slots.dropped.load(Relaxed),
            "gpu": self.gpu_name,
            "filter": self.stats.filter.lock().unwrap().0,
            "filter_error": *self.stats.filter_error.lock().unwrap(),
        })
    }
}
