// SPDX-License-Identifier: GPL-3.0-or-later
//! One tweenglass-renderer process per window cast: it captures, filters and
//! presents. stdout carries JSON stats/format events, stdin takes
//! filter/hud/quit commands, stderr carries logs plus WAYLAND_DEBUG, whose
//! wl_surface.attach lines are the real output rate (lsfg-vk's generated
//! frames included).

use crate::Event;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Options<'a> {
    pub filter: &'a str,
    pub sharpness: f64,
    pub gpu: Option<u32>,
    pub dmabuf: bool,
    pub env: Vec<(String, String)>,
}

pub struct Renderer {
    child: Child,
    stdin: Option<ChildStdin>,
    /// SOCK_SEQPACKET to the renderer: hands over a new window cast (fd) without restarting it
    ctl: OwnedFd,
    /// buffer attaches of the busiest surface (the overlay), for the output fps
    presents: Arc<Mutex<VecDeque<Instant>>>,
    hud_sent: Option<String>,
}

impl Renderer {
    pub fn start(exe: &Path, fd: OwnedFd, serial: Option<u64>, opt: Options, tx: Sender<Event>, generation: u64) -> Result<Self> {
        let raw = fd.as_raw_fd();
        let mut pair = [0i32; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) } != 0 {
            anyhow::bail!("socketpair: {}", std::io::Error::last_os_error());
        }
        // SAFETY: socketpair just created both descriptors for us.
        let (ctl, child_ctl) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
        let child_raw = child_ctl.as_raw_fd();
        let mut cmd = Command::new(exe);
        cmd.args(["--pw-fd", &raw.to_string(), "--ctl-fd", &child_raw.to_string(), "--present", "--filter", opt.filter,
                  "--sharpness", &opt.sharpness.to_string()]);
        if let Some(s) = serial {
            cmd.args(["--target", &s.to_string()]);
        }
        if let Some(g) = opt.gpu {
            cmd.args(["--gpu", &g.to_string()]);
        }
        if !opt.dmabuf {
            cmd.arg("--no-dmabuf");
        }
        cmd.envs(opt.env).env("WAYLAND_DEBUG", "client");
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Hand the PipeWire fd and the control socket over: clear CLOEXEC in the child only.
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(move || {
                for f in [raw, child_raw] {
                    let flags = libc::fcntl(f, libc::F_GETFD);
                    libc::fcntl(f, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
        eprintln!("[backend] renderer: {exe:?} {:?}", cmd.get_args().collect::<Vec<_>>());
        let mut child = cmd.spawn().context("start tweenglass-renderer")?;
        drop(fd); // the renderer owns the PipeWire connection now
        drop(child_ctl);
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let presents = Arc::new(Mutex::new(VecDeque::with_capacity(1024)));

        let tx_out = tx.clone();
        std::thread::spawn(move || {
            let mut got_stats = false;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
                match ev["type"].as_str() {
                    Some("stats") => {
                        got_stats = true;
                        let _ = tx_out.send(Event::RendererStats { generation, stats: ev });
                    }
                    Some("format") => {
                        let (w, h) = (ev["width"].as_u64().unwrap_or(0) as u32, ev["height"].as_u64().unwrap_or(0) as u32);
                        let _ = tx_out.send(Event::RendererFormat { generation, width: w, height: h });
                    }
                    _ => {}
                }
            }
            let _ = tx_out.send(Event::RendererExited { generation, got_stats });
        });

        let p = presents.clone();
        std::thread::spawn(move || {
            let mut per_surface: HashMap<String, VecDeque<Instant>> = HashMap::new();
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = String::from_utf8_lossy(&buf);
                if let Some(pos) = line.find("-> wl_surface#") {
                    let rest = &line[pos + 14..];
                    if let Some((id, tail)) = rest.split_once('.') {
                        if tail.starts_with("attach(") && !tail.starts_with("attach(nil") {
                            let now = Instant::now();
                            let dq = per_surface.entry(id.to_string()).or_default();
                            dq.push_back(now);
                            if dq.len() > 1024 {
                                dq.pop_front();
                            }
                            let busiest = per_surface
                                .values()
                                .max_by_key(|d| d.iter().filter(|t| now.duration_since(**t) <= Duration::from_secs(1)).count());
                            if let Some(b) = busiest {
                                *p.lock().unwrap() = b.clone();
                            }
                        }
                    }
                    continue;
                }
                let t = line.trim_end();
                if !t.is_empty() && (!t.starts_with('[') || t.starts_with("[renderer]")) {
                    eprintln!("[renderer] {}", t.trim_start_matches("[renderer] "));
                }
            }
        });

        let stdin = child.stdin.take();
        Ok(Self { child, stdin, ctl, presents, hud_sent: None })
    }

    fn send(&mut self, v: Value) {
        if let Some(s) = self.stdin.as_mut() {
            if writeln!(s, "{v}").and_then(|_| s.flush()).is_err() {
                self.stdin = None;
            }
        }
    }

    /// Switch the running renderer to a new window cast. The overlay keeps the
    /// last frame on screen and lsfg-vk keeps running: no visible stop.
    pub fn swap_stream(&self, fd: OwnedFd, serial: Option<u64>) -> Result<()> {
        let body = json!({"cmd": "stream", "target": serial.map(|s| s.to_string())}).to_string();
        let mut iov = libc::iovec { iov_base: body.as_ptr() as *mut _, iov_len: body.len() };
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) } as usize;
        let mut cbuf = vec![0u8; space];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut i32, fd.as_raw_fd());
            if libc::sendmsg(self.ctl.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) < 0 {
                anyhow::bail!("hand the new stream to the renderer: {}", std::io::Error::last_os_error());
            }
        }
        Ok(()) // `fd` closes here: the renderer has its own copy
    }

    pub fn set_hud(&mut self, text: &str) {
        if self.hud_sent.as_deref() != Some(text) {
            self.hud_sent = Some(text.to_string());
            self.send(json!({"cmd": "hud", "text": text}));
        }
    }

    pub fn set_filter(&mut self, name: &str, sharpness: f64) {
        self.send(json!({"cmd": "filter", "name": name, "sharpness": sharpness}));
    }

    /// Output fps over `window` seconds (presents seen by the compositor).
    pub fn output_fps(&self, window: f64) -> f64 {
        let now = Instant::now();
        let p = self.presents.lock().unwrap();
        p.iter().filter(|t| now.duration_since(**t).as_secs_f64() <= window).count() as f64 / window
    }

    /// Ask it to quit, then make sure it's gone.
    pub fn stop(mut self) {
        self.send(json!({"cmd": "quit"}));
        self.stdin = None; // EOF as well
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        std::thread::sleep(Duration::from_millis(500));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
