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
use std::time::{Duration, Instant};
use zbus::blocking::Connection;

pub const NAME: &str = "dev.tweenglass.Probe";
pub const PATH: &str = "/dev/tweenglass/Probe";
const SCRIPT: &str = "tweenglass_probe_shortcuts";
const TOGGLE_ACTION: &str = "TweenGlassProbeToggle";
const ACTIONS: [&str; 3] = [TOGGLE_ACTION, "TweenGlassProbeToggleAltGr", "TweenGlassProbeStop"];
const LIST_WINDOWS: &str = "tweenglass_list_windows";
const FOCUS_WINDOW: &str = "tweenglass_focus_window";
const ONESHOTS: [&str; 2] = [LIST_WINDOWS, FOCUS_WINDOW];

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
        let k = Self { conn: conn.clone(), ok: false, conflicts: Vec::new(), altgr: None };
        for name in ONESHOTS {
            k.unload(name); // left behind by a run that exited before unloading them
        }
        Ok(k)
    }

    fn scripting(&self, method: &str, body: &impl ScriptArgs) -> Option<zbus::Message> {
        body.call(&self.conn, method)
    }

    fn script_loaded(&self, name: &str) -> Option<bool> {
        self.scripting("isScriptLoaded", &(name,))?.body().deserialize::<bool>().ok()
    }

    /// Unload a script and wait until KWin has really dropped it. KWin deletes
    /// it later (deleteLater): loading the same name before that fails, and the
    /// old script's shortcut actions dying after the new ones registered would
    /// switch the shared kglobalaccel actions off.
    fn unload(&self, name: &str) {
        let _ = self.scripting("unloadScript", &(name,));
        let t = Instant::now();
        while self.script_loaded(name) == Some(true) && t.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn run_script(&self, js: &str, name: &str) -> bool {
        let dir = util::state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.js"));
        if std::fs::write(&path, js).is_err() {
            return false;
        }
        self.unload(name);
        let taken = self.script_ids();
        let Some(reply) = self.scripting("loadScript", &(path.to_string_lossy().as_ref(), name)) else { return false };
        let Ok(id) = reply.body().deserialize::<i32>() else { return false };
        if id < 0 {
            return false;
        }
        if taken.contains(&id) {
            // KWin numbers a new script by how many are loaded, so once a lower
            // number was unloaded the new one can collide with a script still
            // loaded. Ours then gets no D-Bus object, and `run` on that path
            // reaches the other script (already running: a no-op), so ours
            // would never run. `start` runs every loaded script not yet running.
            eprintln!("[backend] KWin script number {id} is taken; starting {name} with Scripting.start");
            return self.scripting("start", &()).is_some();
        }
        self.conn
            .call_method(Some("org.kde.KWin"), format!("/Scripting/Script{id}").as_str(), Some("org.kde.kwin.Script"), "run", &())
            .is_ok()
    }

    /// Numbers of the scripts KWin serves on D-Bus (/Scripting/Script<N>).
    fn script_ids(&self) -> Vec<i32> {
        let xml = self
            .conn
            .call_method(Some("org.kde.KWin"), "/Scripting", Some("org.freedesktop.DBus.Introspectable"), "Introspect", &())
            .ok()
            .and_then(|r| r.body().deserialize::<String>().ok())
            .unwrap_or_default();
        script_ids_in(&xml)
    }

    /// Run a script once and unload it a moment later (on a helper thread;
    /// `shutdown` unloads it if we exit first).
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
            self.conflicts = self.shortcut_conflicts(toggle_keys, TOGGLE_ACTION);
            // a script started with Scripting.start runs a moment later
            let t = Instant::now();
            let mut problem = self.shortcut_problem();
            while problem.is_some() && t.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(20));
                problem = self.shortcut_problem();
            }
            match problem {
                None => eprintln!(
                    "[backend] {toggle_keys}{} = frame generation on/off for the active window",
                    self.altgr.as_ref().map(|a| format!(" (or {a})")).unwrap_or_default()
                ),
                Some(p) => eprintln!("[backend] WARNING: registered {toggle_keys} but it is not bound ({p})"),
            }
        } else {
            self.conflicts.clear();
            eprintln!("[backend] WARNING: could not register KWin shortcuts (KDE Plasma only)");
        }
    }

    /// Why the toggle shortcut would do nothing right now, or None when it is
    /// bound (or KWin can't be asked). kglobalaccel can lose the action while
    /// the script still runs, and nothing tells us: the keys then silently stop.
    pub fn shortcut_problem(&self) -> Option<String> {
        if !self.ok {
            // registered nothing: only worth retrying where KWin runs
            return self.kwin_running().then(|| "the KWin script is not loaded".into());
        }
        if self.script_loaded(SCRIPT)? {
            let reply = self
                .conn
                .call_method(
                    Some("org.kde.kglobalaccel"),
                    "/kglobalaccel",
                    Some("org.kde.KGlobalAccel"),
                    "shortcutKeys",
                    &(vec!["kwin", TOGGLE_ACTION, "", ""],),
                )
                .ok()?;
            // one QKeySequence (up to 4 chords) per key; empty when the action is gone
            let keys = reply.body().deserialize::<Vec<(Vec<i32>,)>>().ok()?;
            keys.iter().all(|k| k.0.iter().all(|c| *c == 0)).then(|| "kglobalaccel has no key for it".into())
        } else {
            Some("the KWin script was unloaded".into())
        }
    }

    fn kwin_running(&self) -> bool {
        self.conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &("org.kde.KWin",),
            )
            .ok()
            .and_then(|r| r.body().deserialize::<bool>().ok())
            .unwrap_or(false)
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
            LIST_WINDOWS,
        )
    }

    pub fn focus_window(&self, window_id: &str) -> bool {
        let wid = serde_json::to_string(window_id).unwrap_or_default();
        self.oneshot(
            &format!(
                "for (const w of workspace.windowList()) if (String(w.internalId) === {wid}) {{\n    w.minimized = false; workspace.activeWindow = w;\n}}"
            ),
            FOCUS_WINDOW,
        )
    }

    pub fn close(&mut self) {
        if self.ok {
            self.ok = false;
            self.unload(SCRIPT);
        }
    }

    /// Unload everything we loaded into KWin, the one-shot scripts included: a
    /// script left loaded makes KWin hand its number to the next script loaded.
    pub fn shutdown(&mut self) {
        self.close();
        for name in ONESHOTS {
            if self.script_loaded(name) == Some(true) {
                self.unload(name);
            }
        }
    }
}

impl Drop for Kwin {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn script_ids_in(introspection: &str) -> Vec<i32> {
    introspection
        .split("<node name=\"Script")
        .skip(1)
        .filter_map(|rest| rest.split('"').next()?.parse().ok())
        .collect()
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
    use super::{qt_key_code, script_ids_in};

    #[test]
    fn script_ids_from_introspection() {
        let xml = r#"<node><interface name="org.kde.kwin.Scripting"/><node name="Script1"/><node name="Script12"/><node name="Other"/></node>"#;
        assert_eq!(script_ids_in(xml), vec![1, 12]);
        assert!(script_ids_in("<node></node>").is_empty());
    }

    #[test]
    fn key_codes_match_kglobalaccel() {
        // kglobalaccel reported 201326675 for Ctrl+Alt+S
        assert_eq!(qt_key_code("Ctrl+Alt+S"), Some(201326675));
        assert_eq!(qt_key_code("Meta+F12"), Some(0x1000_0000 | (0x0100_0030 + 11)));
        assert_eq!(qt_key_code("Ctrl+Hyper+S"), None);
        assert_eq!(qt_key_code("Ctrl+PgUp"), None);
    }
}
