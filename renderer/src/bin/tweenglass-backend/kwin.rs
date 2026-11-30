// SPDX-License-Identifier: GPL-3.0-or-later
//! Global shortcuts and window queries through KWin scripts, which call back
//! into our D-Bus service.
//!
//! The overlay is click-through and never takes keyboard focus, so it can only
//! be driven by global shortcuts. The toggle callback receives the window that
//! is active when the keys are pressed (KWin knows it; Wayland clients don't).

use crate::util;
use crate::Event;
use anyhow::Result;
use std::sync::mpsc::Sender;
use std::time::Duration;
use zbus::blocking::Connection;

pub const NAME: &str = "dev.tweenglass.Probe";
pub const PATH: &str = "/dev/tweenglass/Probe";
const SCRIPT: &str = "tweenglass_probe_shortcuts";
const ACTIONS: [&str; 3] = ["TweenGlassProbeToggle", "TweenGlassProbeToggleAltGr", "TweenGlassProbeStop"];

struct Callbacks {
    tx: Sender<Event>,
}

#[zbus::interface(name = "dev.tweenglass.Probe")]
impl Callbacks {
    fn quit(&self) {
        let _ = self.tx.send(Event::QuitShortcut);
    }

    fn toggle(&self, app_id: String, title: String, normal: bool, pid: String) {
        let _ = self.tx.send(Event::Toggle { app_id, title, normal, pid: pid.parse().ok() });
    }

    fn windows(&self, json: String) {
        let _ = self.tx.send(Event::Windows(json));
    }
}

pub struct Kwin {
    conn: Connection,
    pub ok: bool,
    pub conflicts: Vec<String>,
    pub altgr: Option<String>,
}

const QT_CTRL: i32 = 0x0400_0000;
const QT_ALT: i32 = 0x0800_0000;
const QT_SHIFT: i32 = 0x0200_0000;
const QT_META: i32 = 0x1000_0000;

/// "Ctrl+Alt+S" -> the Qt key combination int kglobalaccel stores.
pub fn qt_key_code(keys: &str) -> Option<i32> {
    let parts: Vec<&str> = keys.split('+').map(str::trim).collect();
    let (key, mods) = parts.split_last()?;
    let mut code = 0;
    for m in mods {
        code |= match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => QT_CTRL,
            "alt" => QT_ALT,
            "shift" => QT_SHIFT,
            "meta" | "super" => QT_META,
            _ => return None,
        };
    }
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphanumeric() {
            return Some(code | c.to_ascii_uppercase() as i32);
        }
    }
    let up = key.to_ascii_uppercase();
    if let Some(n) = up.strip_prefix('F').and_then(|n| n.parse::<i32>().ok()).filter(|n| (1..=24).contains(n)) {
        return Some(code | (0x0100_0030 + n - 1));
    }
    None
}

/// Ctrl+Alt+<letter> pressed with the RIGHT Alt on layouts where it is AltGr
/// (us-intl, br-abnt2, de, ...) reaches KWin as Ctrl+<AltGr symbol>, which
/// never matches: register that symbol too for the current layout.
pub fn altgr_variant(keys: &str) -> Option<String> {
    let lower = keys.trim().to_ascii_lowercase();
    let letter = lower.strip_prefix("ctrl+alt+").filter(|l| l.len() == 1 && l.chars().all(|c| c.is_ascii_lowercase()))?;
    let q = util::run(&["setxkbmap", "-query"], Duration::from_secs(3));
    let field = |name: &str| {
        q.lines()
            .find_map(|l| l.strip_prefix(name).map(|v| v.trim().split(',').next().unwrap_or("").to_string()))
            .unwrap_or_default()
    };
    let (layout, variant) = (field("layout:"), field("variant:"));
    // AltGr level-3 symbols for S on common layouts; extend as needed.
    let sym = match (layout.as_str(), variant.as_str(), letter) {
        ("us", "intl", "s") | ("us", "altgr-intl", "s") => "ß",
        ("de", "", "s") => "ſ",
        ("br", "", "s") => "§",
        _ => return None,
    };
    Some(format!("Ctrl+{sym}"))
}

impl Kwin {
    /// Serve the callbacks KWin scripts make (`dev.tweenglass.Probe`).
    pub fn new(conn: &Connection, tx: Sender<Event>) -> Result<Self> {
        conn.object_server().at(PATH, Callbacks { tx })?;
        conn.request_name_with_flags(
            NAME,
            zbus::fdo::RequestNameFlags::ReplaceExisting | zbus::fdo::RequestNameFlags::AllowReplacement,
        )?;
        Ok(Self { conn: conn.clone(), ok: false, conflicts: Vec::new(), altgr: None })
    }

    fn scripting(&self, method: &str, body: &impl ScriptArgs) -> Option<zbus::Message> {
        body.call(&self.conn, method)
    }

    fn run_script(&self, js: &str, name: &str) -> bool {
        let dir = util::state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.js"));
        if std::fs::write(&path, js).is_err() {
            return false;
        }
        let _ = self.scripting("unloadScript", &(name,));
        let Some(reply) = self.scripting("loadScript", &(path.to_string_lossy().as_ref(), name)) else { return false };
        let Ok(id) = reply.body().deserialize::<i32>() else { return false };
        if id < 0 {
            return false;
        }
        self.conn
            .call_method(Some("org.kde.KWin"), format!("/Scripting/Script{id}").as_str(), Some("org.kde.kwin.Script"), "run", &())
            .is_ok()
    }

    /// Run a script once and unload it a moment later (on a helper thread).
    fn oneshot(&self, js: &str, name: &'static str) -> bool {
        let ok = self.run_script(js, name);
        let conn = self.conn.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            let _ = (name,).call(&conn, "unloadScript");
        });
        ok
    }

    pub fn register(&mut self, toggle_keys: &str, quit_keys: Option<&str>) {
        let (n, p) = (NAME, PATH);
        let mut js = format!(
            r#"
function tgToggle() {{
    var w = workspace.activeWindow;
    if (!w) {{ callDBus("{n}", "{p}", "{n}", "Toggle", "", "", false, ""); return; }}
    callDBus("{n}", "{p}", "{n}", "Toggle", String(w.desktopFileName || w.resourceClass || ""),
             String(w.caption || ""), !!w.normalWindow, String(w.pid || ""));
}}
registerShortcut("TweenGlassProbeToggle", "TweenGlass: frame generation on/off for the active window",
                 "{toggle_keys}", tgToggle);
"#
        );
        if let Some(q) = quit_keys {
            js += &format!(
                "registerShortcut(\"TweenGlassProbeStop\", \"TweenGlass: quit\", \"{q}\", function() {{ callDBus(\"{n}\", \"{p}\", \"{n}\", \"Quit\"); }});\n"
            );
        }
        self.altgr = altgr_variant(toggle_keys);
        if let Some(alt) = &self.altgr {
            js += &format!("registerShortcut(\"TweenGlassProbeToggleAltGr\", \"TweenGlass: on/off (AltGr variant)\", \"{alt}\", tgToggle);\n");
        }
        self.close();
        // kglobalaccel keeps the old key of an action that is registered again
        // with a new default: drop the actions so the new keys take effect.
        for action in ACTIONS {
            let _ = self.conn.call_method(
                Some("org.kde.kglobalaccel"),
                "/kglobalaccel",
                Some("org.kde.KGlobalAccel"),
                "unregister",
                &("kwin", action),
            );
        }
        self.ok = self.run_script(&js, SCRIPT);
        if self.ok {
            eprintln!(
                "[backend] {toggle_keys}{} = frame generation on/off for the active window",
                self.altgr.as_ref().map(|a| format!(" (or {a})")).unwrap_or_default()
            );
            self.conflicts = self.shortcut_conflicts(toggle_keys, "TweenGlassProbeToggle");
        } else {
            self.conflicts.clear();
            eprintln!("[backend] WARNING: could not register KWin shortcuts (KDE Plasma only)");
        }
    }

    /// Other kglobalaccel actions bound to the same keys. kglobalaccel lets an
    /// app's .desktop X-KDE-Shortcuts keep a key that a KWin script also
    /// registers, and the other one wins: the shortcut then silently does nothing.
    pub fn shortcut_conflicts(&self, keys: &str, own_action: &str) -> Vec<String> {
        let Some(code) = qt_key_code(keys) else { return Vec::new() };
        type Info = (String, String, String, String, String, String, Vec<i32>, Vec<i32>);
        let reply = self.conn.call_method(
            Some("org.kde.kglobalaccel"),
            "/kglobalaccel",
            Some("org.kde.KGlobalAccel"),
            "globalShortcutsByKey",
            &((vec![code],), (0i32,)),
        );
        let Ok(reply) = reply else { return Vec::new() };
        let Ok(list) = reply.body().deserialize::<Vec<Info>>() else { return Vec::new() };
        list.into_iter()
            .filter(|i| i.0 != own_action)
            .map(|(action, friendly, comp, comp_friendly, ..)| {
                format!(
                    "{} — {}",
                    if comp_friendly.is_empty() { comp } else { comp_friendly },
                    if friendly.is_empty() { action } else { friendly }
                )
            })
            .collect()
    }

    /// Ask KWin for the normal windows; the answer arrives as Event::Windows.
    pub fn list_windows(&self, exclude_pid: Option<u32>) -> bool {
        let (n, p) = (NAME, PATH);
        let ex = exclude_pid.map(|x| x as i64).unwrap_or(-1);
        self.oneshot(
            &format!(
                r#"
var a = workspace.activeWindow, out = [];
for (const w of workspace.windowList()) {{
    if (!w.normalWindow || w.skipTaskbar || w.pid == {ex}) continue;
    out.push({{ id: String(w.internalId), app_id: String(w.desktopFileName || w.resourceClass || ""),
               title: String(w.caption || ""), fullscreen: !!w.fullScreen, minimized: !!w.minimized,
               active: w === a, pid: Number(w.pid || 0) }});
}}
callDBus("{n}", "{p}", "{n}", "Windows", JSON.stringify(out));
"#
            ),
            "tweenglass_list_windows",
        )
    }

    pub fn focus_window(&self, window_id: &str) -> bool {
        let wid = serde_json::to_string(window_id).unwrap_or_default();
        self.oneshot(
            &format!(
                "for (const w of workspace.windowList()) if (String(w.internalId) === {wid}) {{\n    w.minimized = false; workspace.activeWindow = w;\n}}"
            ),
            "tweenglass_focus_window",
        )
    }

    pub fn close(&mut self) {
        if self.ok {
            self.ok = false;
            let _ = self.scripting("unloadScript", &(SCRIPT,));
        }
    }
}

impl Drop for Kwin {
    fn drop(&mut self) {
        self.close();
    }
}

/// org.kde.kwin.Scripting calls with typed bodies.
trait ScriptArgs {
    fn call(&self, conn: &Connection, method: &str) -> Option<zbus::Message>;
}

impl<T: serde::Serialize + zbus::zvariant::DynamicType> ScriptArgs for T {
    fn call(&self, conn: &Connection, method: &str) -> Option<zbus::Message> {
        conn.call_method(Some("org.kde.KWin"), "/Scripting", Some("org.kde.kwin.Scripting"), method, self).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::qt_key_code;

    #[test]
    fn key_codes_match_kglobalaccel() {
        // kglobalaccel reported 201326675 for Ctrl+Alt+S
        assert_eq!(qt_key_code("Ctrl+Alt+S"), Some(201326675));
        assert_eq!(qt_key_code("Meta+F12"), Some(0x1000_0000 | (0x0100_0030 + 11)));
        assert_eq!(qt_key_code("Ctrl+Hyper+S"), None);
        assert_eq!(qt_key_code("Ctrl+PgUp"), None);
    }
}
