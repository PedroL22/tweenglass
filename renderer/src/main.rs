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

use anyhow::{bail, Context, Result};
use std::os::fd::{FromRawFd, OwnedFd};

struct Args {
    pw_fd: Option<i32>,
    target: Option<String>,
    seconds: f64,
}

fn parse_args() -> Result<Args> {
    let mut args = Args { pw_fd: None, target: None, seconds: 0.0 };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--pw-fd" => args.pw_fd = Some(value()?.parse().context("--pw-fd")?),
            "--target" => args.target = Some(value()?),
            "--seconds" => args.seconds = value()?.parse().context("--seconds")?,
            "-h" | "--help" => {
                eprintln!("usage: tweenglass-renderer [--pw-fd FD] [--target NODE_SERIAL] [--seconds N]");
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
    capture::run(fd, args.target, args.seconds)
}
