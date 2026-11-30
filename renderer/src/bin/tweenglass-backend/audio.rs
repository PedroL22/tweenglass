// SPDX-License-Identifier: GPL-3.0-or-later
//! A/V sync: delay the captured app's audio by the overlay's video latency.
//!
//! The overlay shows the window ~1 content frame late (capture -> presenter ->
//! lsfg-vk). The app keeps playing its sound on time, so voices lead lips. We
//! route the app's audio streams through a PipeWire loopback (`pw-loopback
//! --delay`, exact: 40/100/200 ms requested -> 40/100/200 ms added) whose
//! output follows the default sink.
//!
//! Streams are moved with the `target.object` metadata (what pavucontrol does)
//! and the metadata is removed again when frame generation stops. WirePlumber's
//! restore-stream would otherwise remember the virtual sink for that app, so
//! the saved target is also cleaned from its state if it shows up there.

use crate::util::{self, run};
use std::collections::{HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const GENERIC: &[&str] = &[
    "org", "com", "io", "net", "dev", "app", "desktop", "client", "browser", "www", "the", "kde", "gnome", "mozilla",
    "google", "freedesktop", "github", "flatpak", "stable", "beta", "nightly",
];

/// Overlay video delay measured on screen (KWin screenshots, source vs.
/// overlay): 38 ms at 30 fps, 48 ms at 24 fps -> about one content frame + 5 ms.
pub fn video_latency_ms(base_fps: f64) -> f64 {
    let fps = if base_fps >= 5.0 { base_fps } else { 30.0 };
    1000.0 / fps + 5.0
}

fn descendants(pid: u32) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Ok(p) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else { continue };
            let Some(rest) = stat.rsplit_once(')').map(|x| x.1) else { continue };
            if let Some(ppid) = rest.split_whitespace().nth(1).and_then(|s| s.parse::<u32>().ok()) {
                children.entry(ppid).or_default().push(p);
            }
        }
    }
    let mut out: HashSet<u32> = [pid].into();
    let mut todo = vec![pid];
    while let Some(p) = todo.pop() {
        for c in children.get(&p).into_iter().flatten() {
            if out.insert(*c) {
                todo.push(*c);
            }
        }
    }
    out
}

fn tokens(app_id: &str) -> Vec<String> {
    app_id
        .to_lowercase()
        .split(|c: char| matches!(c, '.' | '-' | '_') || c.is_whitespace())
        .filter(|p| p.len() >= 3 && !GENERIC.contains(p))
        .map(String::from)
        .collect()
}

pub struct AudioSync {
    proc: Option<Child>,
    pub sink: Option<String>,
    pub delay_ms: f64,
    pid: Option<u32>,
    app_id: String,
    moved: HashMap<u64, String>, // pipewire object id -> application.name
    serial: u32,
    available: bool,
}

impl AudioSync {
    pub fn new() -> Self {
        let available = ["pw-loopback", "pw-metadata", "pactl"].iter().all(|t| util::which(t).is_some());
        Self { proc: None, sink: None, delay_ms: 0.0, pid: None, app_id: String::new(), moved: HashMap::new(), serial: 0, available }
    }

    pub fn streams(&self) -> usize {
        self.moved.len()
    }

    fn spawn(&mut self, delay_ms: f64) -> Option<(Child, String)> {
        self.serial += 1;
        let name = format!("tweenglass_avsync_{}_{}", std::process::id(), self.serial);
        let mut child = Command::new("pw-loopback")
            .args([
                "-n",
                &name,
                "--capture-props",
                &format!(
                    "media.class=Audio/Sink node.name={name} node.description=\"TweenGlass A/V sync\" node.virtual=true priority.session=0 priority.driver=0"
                ),
                "--playback-props",
                &format!("node.name={name}_out node.description=\"TweenGlass A/V sync (output)\" node.dont-move=false"),
                "--delay",
                &format!("{:.4}", delay_ms.max(0.0) / 1000.0),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        for _ in 0..40 {
            // wait until the sink exists (usually ~50 ms)
            if run(&["pactl", "list", "short", "sinks"], Duration::from_secs(3)).contains(&name) {
                return Some((child, name));
            }
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("[audio] pw-loopback did not start");
        None
    }

    fn set_target(obj: u64, sink: Option<&str>) {
        let id = obj.to_string();
        match sink {
            Some(s) => run(&["pw-metadata", &id, "target.object", s], Duration::from_secs(3)),
            None => run(&["pw-metadata", "-d", &id, "target.object"], Duration::from_secs(3)),
        };
    }

    pub fn start(&mut self, pid: Option<u32>, app_id: &str, delay_ms: f64) -> bool {
        self.stop();
        if !self.available {
            return false;
        }
        self.pid = pid;
        self.app_id = app_id.to_string();
        let Some((proc, sink)) = self.spawn(delay_ms) else { return false };
        self.proc = Some(proc);
        self.sink = Some(sink);
        self.delay_ms = delay_ms;
        self.poll();
        eprintln!(
            "[audio] delaying {} by {delay_ms:.0} ms ({} stream(s))",
            if self.app_id.is_empty() { pid.map(|p| p.to_string()).unwrap_or_default() } else { self.app_id.clone() },
            self.moved.len()
        );
        true
    }

    /// Route the app's new streams (each new video/tab may open one).
    pub fn poll(&mut self) {
        let Some(sink) = self.sink.clone() else { return };
        let pids = self.pid.map(descendants).unwrap_or_default();
        let json = run(&["pactl", "-f", "json", "list", "sink-inputs"], Duration::from_secs(3));
        let streams: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap_or_default();
        let toks = tokens(&self.app_id);
        let mut cands = Vec::new();
        for s in &streams {
            let props = &s["properties"];
            let pstr = |k: &str| props[k].as_str().map(String::from).unwrap_or_else(|| props[k].to_string());
            if pstr("node.name").starts_with("tweenglass_avsync") {
                continue;
            }
            let oid = pstr("object.id").parse::<u64>().ok().or_else(|| s["index"].as_u64());
            let Some(oid) = oid else { continue };
            let pid_match = pstr("application.process.id").parse::<u32>().is_ok_and(|p| pids.contains(&p));
            let names = format!("{} {} {}", pstr("application.process.binary"), pstr("application.name"), pstr("application.id")).to_lowercase();
            // Fallback for sandboxed apps (Flatpak), whose PIDs live in another namespace.
            let name_match = toks.iter().any(|t| names.contains(t.as_str()));
            cands.push((oid, pid_match, name_match, pstr("application.name")));
        }
        let by_pid: Vec<_> = cands.iter().filter(|c| c.1).collect();
        let chosen: Vec<_> = if by_pid.is_empty() { cands.iter().filter(|c| c.2).collect() } else { by_pid };
        let mut live = HashSet::new();
        for (oid, _, _, name) in chosen {
            live.insert(*oid);
            if !self.moved.contains_key(oid) {
                Self::set_target(*oid, Some(&sink));
                self.moved.insert(*oid, name.clone());
            }
        }
        self.moved.retain(|oid, _| live.contains(oid));
    }

    /// Swap in a loopback with the new delay, then retire the old one.
    pub fn set_delay(&mut self, delay_ms: f64) {
        if self.sink.is_none() || (delay_ms - self.delay_ms).abs() < 4.0 {
            return;
        }
        let Some((proc, sink)) = self.spawn(delay_ms) else { return };
        let old = self.proc.replace(proc);
        self.sink = Some(sink.clone());
        for oid in self.moved.keys() {
            Self::set_target(*oid, Some(&sink));
        }
        self.delay_ms = delay_ms;
        std::thread::sleep(Duration::from_millis(150)); // let the streams relink before the old sink disappears
        if let Some(mut o) = old {
            let _ = o.kill();
            let _ = o.wait();
        }
        eprintln!("[audio] delay now {delay_ms:.0} ms");
    }

    pub fn stop(&mut self) {
        let had = !self.moved.is_empty();
        for oid in self.moved.keys() {
            Self::set_target(*oid, None); // back to the default sink
        }
        self.moved.clear();
        if let Some(mut p) = self.proc.take() {
            // SIGTERM first: pw-loopback tears its nodes down cleanly.
            unsafe { libc::kill(p.id() as i32, libc::SIGTERM) };
            for _ in 0..40 {
                if matches!(p.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = p.kill();
            let _ = p.wait();
        }
        self.sink = None;
        if had {
            forget_targets();
        }
    }
}

impl Drop for AudioSync {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Drop any "target" WirePlumber saved pointing at our (gone) sink.
fn forget_targets() {
    let path = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| util::home().join(".local/state"))
        .join("wireplumber/stream-properties");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    if !text.contains("tweenglass_avsync") {
        return;
    }
    let mut out = Vec::new();
    for line in text.lines() {
        if line.contains("tweenglass_avsync") && line.contains('=') {
            let (key, val) = line.split_once('=').unwrap();
            match serde_json::from_str::<serde_json::Value>(val) {
                Ok(mut data) => {
                    if let Some(o) = data.as_object_mut() {
                        o.remove("target");
                    }
                    out.push(format!("{key}={data}"));
                }
                Err(_) => continue,
            }
        } else {
            out.push(line.to_string());
        }
    }
    let _ = std::fs::write(&path, out.join("\n") + "\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_model() {
        assert!((video_latency_ms(30.0) - 38.33).abs() < 0.1);
        assert!((video_latency_ms(0.0) - 38.33).abs() < 0.1); // unknown fps: assume 30
    }

    #[test]
    fn app_id_tokens_skip_generic_words() {
        assert_eq!(tokens("org.mozilla.firefox"), vec!["firefox"]);
        assert_eq!(tokens("com.google.Chrome"), vec!["chrome"]);
    }

    #[test]
    fn own_process_is_a_descendant_of_itself() {
        let me = std::process::id();
        assert!(descendants(me).contains(&me));
    }
}
