// SPDX-License-Identifier: GPL-3.0-or-later
//! First-run doctor: everything TweenGlass needs, without changing anything.

use crate::util::{self, run};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

/// The renderer binary next to this backend.
pub fn renderer_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TWEENGLASS_RENDERER") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let p = std::env::current_exe().ok()?.with_file_name("tweenglass-renderer");
    p.is_file().then_some(p)
}

/// Largest enabled output's current mode {width, height, hz} (kscreen-doctor).
pub fn monitor_mode() -> Option<Value> {
    let out = run(&["kscreen-doctor", "-o"], Duration::from_secs(5));
    let clean = strip_ansi(&out);
    let mut best: Option<(u32, u32, f64)> = None;
    // modes look like "1:2560x1440@180.00*!": the current one carries a '*'
    for tok in clean.split_whitespace() {
        let Some((_, mode)) = tok.split_once(':') else { continue };
        let Some(mode) = mode.strip_suffix("*!").or_else(|| mode.strip_suffix('*')) else { continue };
        let Some((wh, hz)) = mode.split_once('@') else { continue };
        let Some((w, h)) = wh.split_once('x') else { continue };
        let (Ok(w), Ok(h), Ok(hz)) = (w.parse::<u32>(), h.parse::<u32>(), hz.parse::<f64>()) else { continue };
        if best.is_none_or(|b| w * h > b.0 * b.1) {
            best = Some((w, h, hz));
        }
    }
    best.map(|(w, h, hz)| json!({"width": w, "height": h, "hz": (hz * 100.0).round() / 100.0}))
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn system_checks() -> Value {
    let home = util::home();
    let layer_dirs = [
        PathBuf::from("/usr/share/vulkan/implicit_layer.d"),
        PathBuf::from("/etc/vulkan/implicit_layer.d"),
        home.join(".local/share/vulkan/implicit_layer.d"),
    ];
    let lsfg_layer = layer_dirs.iter().find_map(|d| {
        std::fs::read_dir(d).ok()?.flatten().map(|e| e.path()).find(|p| {
            p.extension().is_some_and(|e| e == "json") && p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("lsfg"))
        })
    });
    let renderer = renderer_path();
    // GPUs and layer-shell come from the renderer (Vulkan + Wayland client),
    // without lsfg-vk: it would hook that throwaway Vulkan instance.
    let probe: Value = renderer
        .as_ref()
        .and_then(|r| {
            let out = std::process::Command::new(r).arg("--probe-system").env("DISABLE_LSFGVK", "1").output().ok()?;
            serde_json::from_slice(&out.stdout).ok()
        })
        .unwrap_or_else(|| json!({"gpus": [], "layer_shell": false}));
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_default();
    json!({
        "lsfg_layer": lsfg_layer.map(|p| p.to_string_lossy().into_owned()),
        "lossless_dll": util::find_lossless_dll().map(|p| p.to_string_lossy().into_owned()),
        "gpus": probe["gpus"],
        "desktop": std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        "wayland": std::env::var_os("WAYLAND_DISPLAY").is_some(),
        "layer_shell": probe["layer_shell"],
        "pipewire_capture": runtime.join("pipewire-0").exists(),
        "display": monitor_mode(),
        "renderer": renderer.map(|p| p.to_string_lossy().into_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::strip_ansi;

    #[test]
    fn strips_colour_codes() {
        assert_eq!(strip_ansi("\x1b[01;32mOutput: \x1b[0m1 DP-1"), "Output: 1 DP-1");
    }
}
