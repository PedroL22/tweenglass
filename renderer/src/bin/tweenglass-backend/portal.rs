// SPDX-License-Identifier: GPL-3.0-or-later
//! xdg-desktop-portal ScreenCast: one window cast, plus the KDE trick that picks
//! a given window without showing the chooser (a forged restore token).

use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use futures_lite::{future, StreamExt};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, StructureBuilder, Value};

const BUS: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.ScreenCast";

pub struct Cast {
    pub fd: OwnedFd,
    pub node: u32,
    /// KWin's node serial: what pipewire should target (a node id may be reused).
    pub serial: Option<u64>,
    /// The portal session that owns the stream; close it to end the cast.
    pub session: OwnedObjectPath,
}

/// How long a portal request may take, and a flag that abandons it early.
/// Abandoning closes the request, which also dismisses a chooser dialog.
pub struct Wait {
    pub cancel: Arc<AtomicBool>,
    pub timeout: Duration,
}

/// Cheap to clone: window casts start on a worker thread so a portal that
/// never answers (a chooser dialog, a stuck xdg-desktop-portal-kde) can't
/// block the backend's main loop, and with it the on/off shortcut.
#[derive(Clone)]
pub struct Portal {
    conn: Connection,
    sender: String,
    counter: Arc<AtomicU32>,
}

fn number(v: &OwnedValue) -> Option<u64> {
    match &**v {
        Value::U64(n) => Some(*n),
        Value::U32(n) => Some(*n as u64),
        Value::I64(n) => u64::try_from(*n).ok(),
        Value::I32(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

impl Portal {
    pub fn new(conn: Connection) -> Result<Self> {
        let unique = conn.unique_name().ok_or_else(|| anyhow!("no unique bus name"))?.to_string();
        let sender = unique.trim_start_matches(':').replace('.', "_");
        Ok(Self { conn, sender, counter: Arc::new(AtomicU32::new(0)) })
    }

    fn token(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("tweenglass_{}_{n}", std::process::id())
    }

    /// Call a portal method and wait for its Request::Response signal, giving
    /// up (and closing the request) on `wait`'s timeout or cancel flag.
    fn request<B>(&self, method: &str, body: &B, token: &str, wait: &Wait) -> Result<HashMap<String, OwnedValue>>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let path = format!("/org/freedesktop/portal/desktop/request/{}/{token}", self.sender);
        let conn = self.conn.inner().clone();
        let deadline = Instant::now() + wait.timeout;
        let msg = async_io::block_on(async {
            let proxy = zbus::Proxy::new(&conn, BUS, path.as_str(), "org.freedesktop.portal.Request").await?;
            let mut responses = proxy.receive_signal("Response").await?; // subscribe before calling
            conn.call_method(Some(BUS), PATH, Some(IFACE), method, body).await.with_context(|| format!("portal {method}"))?;
            loop {
                let next = async { Some(responses.next().await) };
                let tick = async {
                    async_io::Timer::after(Duration::from_millis(100)).await;
                    None
                };
                match future::or(next, tick).await {
                    Some(Some(msg)) => return Ok(msg),
                    Some(None) => bail!("portal {method}: no response"),
                    None if wait.cancel.load(Ordering::Relaxed) => {
                        let _ = proxy.call_method("Close", &()).await;
                        bail!("portal {method}: cancelled");
                    }
                    None if Instant::now() >= deadline => {
                        let _ = proxy.call_method("Close", &()).await; // dismisses a chooser dialog too
                        bail!("portal {method}: no answer in {} s", wait.timeout.as_secs());
                    }
                    None => {}
                }
            }
        })?;
        let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
        if code != 0 {
            bail!("portal {method} cancelled or failed (code {code})");
        }
        Ok(results)
    }

    /// Create a restore token that makes xdg-desktop-portal-kde pick the given
    /// window without its chooser dialog.
    ///
    /// The KDE backend restores window casts by (appId, title) — tryMatchWindows()
    /// in xdg-desktop-portal-kde/src/screencast.cpp — from restore data that
    /// xdg-desktop-portal keeps in the permission store (table "screencast",
    /// key = token, value = (suv) "KDE", 1, payload). The payload is a
    /// QDataStream-serialised QVariantMap {"windows": QList<WindowRestoreInfo>{{appId, title}}}.
    /// xdg-desktop-portal deletes the entry once it is used.
    pub fn forge_window_token(&self, app_id: &str, title: &str) -> Result<String> {
        let payload = kde_restore_payload(app_id, title);
        let token = util::uuid4(); // xdg-desktop-portal requires a UUID string
        let data = Value::from(
            StructureBuilder::new().add_field("KDE").add_field(1u32).add_field(Value::new(payload)).build()?,
        );
        let mut perms: HashMap<&str, Vec<&str>> = HashMap::new();
        perms.insert("", vec!["yes"]);
        self.conn
            .call_method(
                Some("org.freedesktop.impl.portal.PermissionStore"),
                "/org/freedesktop/impl/portal/PermissionStore",
                Some("org.freedesktop.impl.portal.PermissionStore"),
                "Set",
                &("screencast", true, token.as_str(), perms, data),
            )
            .context("permission store Set")?;
        Ok(token)
    }

    /// Open a window cast. Blocks until the portal answers (see `Wait`), so
    /// call it off the main loop. On failure the half-made session is closed.
    pub fn start_window_cast(&self, restore_token: Option<String>, wait: &Wait) -> Result<Cast> {
        let tok = self.token();
        let session_tok = self.token();
        let mut opts: HashMap<&str, Value> = HashMap::new();
        opts.insert("handle_token", Value::from(tok.as_str()));
        opts.insert("session_handle_token", Value::from(session_tok.as_str()));
        let res = self.request("CreateSession", &(opts,), &tok, wait)?;
        let session: String = res
            .get("session_handle")
            .and_then(|v| String::try_from(v.clone()).ok())
            .ok_or_else(|| anyhow!("CreateSession: no session_handle"))?;
        let session = OwnedObjectPath::try_from(session)?;
        let started = self.select_and_start(&session, restore_token, wait);
        if started.is_err() {
            self.close(session);
        }
        started
    }

    fn select_and_start(&self, session: &OwnedObjectPath, restore_token: Option<String>, wait: &Wait) -> Result<Cast> {
        let restore = restore_token.or_else(|| std::fs::read_to_string(util::token_file()).ok().map(|s| s.trim().to_string()));
        let tok = self.token();
        let mut opts: HashMap<&str, Value> = HashMap::new();
        opts.insert("handle_token", Value::from(tok.as_str()));
        opts.insert("types", Value::from(2u32)); // WINDOW
        opts.insert("multiple", Value::from(false));
        opts.insert("cursor_mode", Value::from(1u32)); // HIDDEN: the compositor draws the real cursor
        opts.insert("persist_mode", Value::from(2u32)); // persistent until revoked
        if let Some(r) = restore.as_deref().filter(|r| !r.is_empty()) {
            opts.insert("restore_token", Value::from(r));
        } else {
            eprintln!("[backend] pick the window to capture in the KDE dialog...");
        }
        self.request("SelectSources", &(session, opts), &tok, wait)?;

        let tok = self.token();
        let mut opts: HashMap<&str, Value> = HashMap::new();
        opts.insert("handle_token", Value::from(tok.as_str()));
        let res = self.request("Start", &(session, "", opts), &tok, wait)?;
        if let Some(t) = res.get("restore_token").and_then(|v| String::try_from(v.clone()).ok()) {
            let _ = std::fs::create_dir_all(util::state_dir());
            let _ = std::fs::write(util::token_file(), t);
        }
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = res
            .get("streams")
            .ok_or_else(|| anyhow!("Start: no streams"))?
            .try_clone()?
            .try_into()
            .context("Start: streams")?;
        let (node, props) = streams.into_iter().next().ok_or_else(|| anyhow!("Start: empty stream list"))?;
        let serial = props.get("pipewire-serial").and_then(number);

        let reply = self
            .conn
            .call_method(Some(BUS), PATH, Some(IFACE), "OpenPipeWireRemote", &(session, HashMap::<&str, Value>::new()))
            .context("OpenPipeWireRemote")?;
        let fd: zbus::zvariant::OwnedFd = reply.body().deserialize()?;
        Ok(Cast { fd: fd.into(), node, serial, session: session.clone() })
    }

    pub fn close(&self, session: OwnedObjectPath) {
        let _ = self.conn.call_method(Some(BUS), &session, Some("org.freedesktop.portal.Session"), "Close", &());
    }
}

/// QDataStream of QVariantMap {"windows": QList<WindowRestoreInfo>{{app_id, title}}}.
pub fn kde_restore_payload(app_id: &str, title: &str) -> Vec<u8> {
    fn qstr(out: &mut Vec<u8>, s: &str) {
        let utf16: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        out.extend((utf16.len() as u32).to_be_bytes());
        out.extend(utf16);
    }
    let type_name = b"QList<WindowRestoreInfo>\0";
    let mut p = Vec::new();
    p.extend(1u32.to_be_bytes()); // one map entry
    qstr(&mut p, "windows");
    p.extend(65536u32.to_be_bytes()); // QVariant: user type...
    p.push(0); // ...not null
    p.extend((type_name.len() as u32).to_be_bytes()); // named by its metatype
    p.extend(type_name);
    p.extend(1u32.to_be_bytes()); // one window
    qstr(&mut p, app_id);
    qstr(&mut p, title);
    p
}

#[cfg(test)]
mod tests {
    use super::kde_restore_payload;

    #[test]
    fn payload_matches_the_python_serialiser() {
        // bytes the phase-0 Python probe produced for ("mpv", "Ab"), which KDE accepted
        let expected: Vec<u8> = [
            &[0, 0, 0, 1][..],
            &[0, 0, 0, 14], &"windows".encode_utf16().flat_map(|u| u.to_be_bytes()).collect::<Vec<u8>>(),
            &[0, 1, 0, 0, 0],
            &[0, 0, 0, 25], b"QList<WindowRestoreInfo>\0",
            &[0, 0, 0, 1],
            &[0, 0, 0, 6], &[0, b'm', 0, b'p', 0, b'v'],
            &[0, 0, 0, 4], &[0, b'A', 0, b'b'],
        ]
        .concat();
        assert_eq!(kde_restore_payload("mpv", "Ab"), expected);
    }
}

