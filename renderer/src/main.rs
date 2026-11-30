// SPDX-License-Identifier: GPL-3.0-or-later
//! TweenGlass renderer (Rust) — stage A, milestone 1: window capture.
//!
//! The Python orchestrator (tools/phase0/probe.py) opens the xdg-desktop-portal
//! ScreenCast session (KDE restore-token tricks, shortcuts, audio sync, UI IPC)
//! and hands us the PipeWire remote fd plus the window's node serial. This
//! binary owns the frame path: capture now; Vulkan overlay, dma-buf import and
//! filters on the presenting GPU in the next milestones.
//!
//! Protocol: one JSON object per line on stdout (`{"type": "stats", ...}`),
//! human logs on stderr.

mod capture;
mod filter;
mod present;

use anyhow::{bail, Context, Result};
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;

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
    let sink = presenter.clone().map(|p| p as Rc<dyn capture::FrameSink>);
    let result = capture::run(fd, args.target, args.seconds, sink, args.dmabuf);
    drop(presenter); // stops the present loop and tears the overlay down
    result
}

impl capture::FrameSink for present::Presenter {
    fn frame(&self, width: u32, height: u32, src: present::Source) -> Result<bool> {
        self.slots.upload(width, height, src)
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
            "sync_wait_ms": self.slots.sync_us.load(Relaxed) as f64 / 1000.0,
            "replaced": self.slots.replaced.load(Relaxed),
            "dropped": self.slots.dropped.load(Relaxed),
            "gpu": self.gpu_name,
            "filter": self.stats.filter.lock().unwrap().0,
            "filter_error": *self.stats.filter_error.lock().unwrap(),
        })
    }
}
