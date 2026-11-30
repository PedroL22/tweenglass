// SPDX-License-Identifier: GPL-3.0-or-later
//! Paths, lsfg-vk discovery, subprocess helpers and desktop notifications.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state")).join("tweenglass")
}

/// The portal restore token of the last picked window (same file the phase-0 probe used).
pub fn token_file() -> PathBuf {
    state_dir().join("phase0-restore-token")
}

/// Steam library folders: every `"path"` in libraryfolders.vdf, plus the roots.
pub fn steam_library_paths() -> Vec<PathBuf> {
    let h = home();
    let roots = [h.join(".local/share/Steam"), h.join(".steam/steam"), h.join(".var/app/com.valvesoftware.Steam/.local/share/Steam")];
    let mut libs = Vec::new();
    for root in &roots {
        if let Ok(text) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
            for line in text.lines() {
                let parts: Vec<&str> = line.split('"').collect();
                // \t"path"\t\t"/mnt/games/SteamLibrary"  ->  ["\t", "path", "\t\t", "/mnt/...", ""]
                if parts.len() >= 4 && parts[1] == "path" {
                    libs.push(PathBuf::from(parts[3].replace("\\\\", "\\")));
                }
            }
        }
        libs.push(root.clone());
    }
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for p in libs {
        let key = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if !seen.contains(&key) {
            seen.push(key);
            out.push(p);
        }
    }
    out
}

pub fn find_lossless_dll() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LSFGVK_DLL_PATH") {
        return Some(PathBuf::from(p));
    }
    steam_library_paths()
        .into_iter()
        .map(|lib| lib.join("steamapps/common/Lossless Scaling/Lossless.dll"))
        .find(|p| p.is_file())
}

/// Per-process lsfg-vk settings for the renderer (read when its Vulkan instance starts).
pub fn lsfg_env(multiplier: u32, flow_scale: f64, performance: bool) -> Vec<(String, String)> {
    let mut env = vec![
        ("LSFGVK_ENV".to_string(), "1".to_string()),
        ("LSFGVK_MULTIPLIER".to_string(), multiplier.to_string()),
        ("LSFGVK_FLOW_SCALE".to_string(), format!("{flow_scale}")),
        ("LSFGVK_PERFORMANCE_MODE".to_string(), if performance { "1" } else { "0" }.to_string()),
        // lsfg-vk parses the flow scale with the process locale (pt_BR: "0,5").
        ("LC_NUMERIC".to_string(), "C".to_string()),
    ];
    if let Some(dll) = find_lossless_dll() {
        env.push(("LSFGVK_DLL_PATH".to_string(), dll.to_string_lossy().into_owned()));
    }
    if let Some(all) = std::env::var_os("LC_ALL").filter(|v| !v.is_empty()) {
        env.push(("LANG".to_string(), all.to_string_lossy().into_owned()));
        env.push(("LC_ALL".to_string(), String::new()));
    }
    env
}

/// Run a command and return its stdout ("" on any failure or after `timeout`).
pub fn run(cmd: &[&str], timeout: Duration) -> String {
    let Some((exe, args)) = cmd.split_first() else { return String::new() };
    let Ok(mut child) = Command::new(exe).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
    else {
        return String::new();
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
        }
    }
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        use std::io::Read;
        let _ = so.read_to_string(&mut out);
    }
    out
}

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?.to_str()?.split(':').map(|d| Path::new(d).join(name)).find(|p| p.is_file())
}

/// Desktop notifications (notify-send), replacing the previous one so toggling
/// quickly doesn't pile them up. The overlay is click-through and keyboard-less,
/// so this is the only feedback that a shortcut was received.
pub struct Notifier {
    exe: Option<PathBuf>,
    last_id: Option<String>,
}

impl Notifier {
    pub fn new() -> Self {
        Self { exe: which("notify-send"), last_id: None }
    }

    pub fn notify(&mut self, summary: &str, body: &str, urgent: bool) {
        eprintln!("[backend] {summary}{}", if body.is_empty() { String::new() } else { format!(" — {body}") });
        let Some(exe) = self.exe.clone() else { return };
        let mut cmd: Vec<String> = vec![
            exe.to_string_lossy().into_owned(),
            "-a".into(),
            "TweenGlass".into(),
            "-i".into(),
            "video-display".into(),
            "-p".into(),
            "-t".into(),
            "3000".into(),
            "-h".into(),
            "boolean:transient:true".into(),
            "-u".into(),
            if urgent { "critical" } else { "low" }.into(),
        ];
        if let Some(id) = &self.last_id {
            cmd.push("-r".into());
            cmd.push(id.clone());
        }
        cmd.push(summary.into());
        cmd.push(body.into());
        let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
        let out = run(&refs, Duration::from_secs(3)).trim().to_string();
        if !out.is_empty() {
            self.last_id = Some(out);
        }
    }
}

/// A random UUID v4 string (xdg-desktop-portal requires restore tokens to be UUIDs).
pub fn uuid4() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_shape() {
        let u = uuid4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn lsfg_env_keeps_numbers_in_the_c_locale() {
        let env = lsfg_env(3, 0.5, true);
        let get = |k: &str| env.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
        assert_eq!(get("LSFGVK_FLOW_SCALE").as_deref(), Some("0.5"));
        assert_eq!(get("LSFGVK_MULTIPLIER").as_deref(), Some("3"));
        assert_eq!(get("LC_NUMERIC").as_deref(), Some("C"));
    }
}
