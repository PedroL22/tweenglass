// SPDX-License-Identifier: GPL-3.0-or-later
//! TweenGlass renderer: the frame path for one window cast.
//!
//! The backend (tweenglass-backend) opens the xdg-desktop-portal ScreenCast
//! session (KDE restore-token tricks, shortcuts, audio sync, UI IPC) and hands
//! us the PipeWire remote fd plus the window's node serial. We capture it
//! (dma-buf or shared memory), filter it and present it in a click-through
//! Vulkan overlay on the presenting GPU, where lsfg-vk interpolates.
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
    ctl_fd: Option<i32>,
}

fn parse_args() -> Result<Args> {
    let mut args = Args { pw_fd: None, target: None, seconds: 0.0, present: false, gpu: None, dmabuf: true, filter: "off".into(), sharpness: 0.5, ctl_fd: None };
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
            "--ctl-fd" => args.ctl_fd = Some(value()?.parse().context("--ctl-fd")?),
            "--probe-system" => {
                println!("{}", probe_system());
                std::process::exit(0);
            }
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
    // A new window cast (reconnect after a resize or a stuck stream) arrives on
    // the control socket: only the capture restarts, the overlay keeps showing
    // the last frame and lsfg-vk keeps running, so there is no visible stop.
    let next_stream: NextStream = Arc::new(std::sync::Mutex::new(None));
    if let Some(ctl) = args.ctl_fd {
        // SAFETY: inherited from the parent for us alone, like --pw-fd.
        spawn_stream_listener(unsafe { OwnedFd::from_raw_fd(ctl) }, next_stream.clone(), quit.clone());
    }
    let sink = presenter.clone().map(|p| p as Rc<dyn capture::FrameSink>);
    let (mut fd, mut target) = (fd, args.target);
    let result = loop {
        let r = capture::run(fd, target, args.seconds, sink.clone(), args.dmabuf, quit.clone());
        match next_stream.lock().unwrap().take() {
            Some((new_fd, new_target)) if r.is_ok() => {
                eprintln!("[renderer] switching to a new window cast (target {new_target:?})");
                quit.store(false, Ordering::Relaxed);
                (fd, target) = (Some(new_fd), new_target);
            }
            _ => break r,
        }
    };
    drop(presenter); // stops the present loop and tears the overlay down
    result
}

type NextStream = Arc<std::sync::Mutex<Option<(OwnedFd, Option<String>)>>>;

/// Control socket (SOCK_SEQPACKET): `{"cmd": "stream", "target": "<serial>"}`
/// with the new PipeWire remote fd attached (SCM_RIGHTS).
fn spawn_stream_listener(sock: OwnedFd, next: NextStream, quit: Arc<AtomicBool>) {
    use std::os::fd::AsRawFd;
    std::thread::spawn(move || loop {
        let mut data = [0u8; 1024];
        let mut cmsg = [0u8; 64]; // CMSG_SPACE(sizeof(int)) with room to spare
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = cmsg.len() as _;
        let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n <= 0 {
            return; // backend gone
        }
        let mut fd = None;
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    fd = Some(OwnedFd::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const i32)));
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        let cmd: serde_json::Value = serde_json::from_slice(&data[..n as usize]).unwrap_or_default();
        match (cmd["cmd"].as_str(), fd) {
            (Some("stream"), Some(fd)) => {
                *next.lock().unwrap() = Some((fd, cmd["target"].as_str().map(String::from)));
                quit.store(true, Ordering::Relaxed); // ends the current capture loop
            }
            _ => eprintln!("[renderer] bad control message"),
        }
    });
}

/// What the doctor needs and only a Vulkan/Wayland client can tell: the Vulkan
/// devices (same enumeration --gpu indexes) and whether the compositor offers
/// wlr-layer-shell (the overlay needs it).
fn probe_system() -> serde_json::Value {
    let gpus = (|| -> Result<Vec<serde_json::Value>> {
        use ash::vk;
        let entry = unsafe { ash::Entry::load()? };
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None)? };
        let out = unsafe { instance.enumerate_physical_devices()? }
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                let props = unsafe { instance.get_physical_device_properties(p) };
                let name = unsafe { std::ffi::CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy().into_owned();
                serde_json::json!({
                    "index": i,
                    "name": name,
                    "vendor": format!("{:x}", props.vendor_id),
                    "device": format!("{:x}", props.device_id),
                    "discrete": props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU,
                })
            })
            .collect();
        unsafe { instance.destroy_instance(None) };
        Ok(out)
    })()
    .unwrap_or_default();
    let layer_shell = (|| -> Result<bool> {
        let conn = wayland_client::Connection::connect_to_env()?;
        let (globals, _q) = wayland_client::globals::registry_queue_init::<Registry>(&conn)?;
        Ok(globals.contents().with_list(|l| l.iter().any(|g| g.interface == "zwlr_layer_shell_v1")))
    })()
    .unwrap_or(false);
    serde_json::json!({"gpus": gpus, "layer_shell": layer_shell})
}

struct Registry;
impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, wayland_client::globals::GlobalListContents> for Registry {
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_registry::WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &wayland_client::globals::GlobalListContents,
        _: &wayland_client::Connection,
        _: &wayland_client::QueueHandle<Self>,
    ) {
    }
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
