//! XDG Desktop Portal (`org.freedesktop.portal.RemoteDesktop` + `org.freedesktop.portal.Clipboard`) session client.
//! Strictly uses the standard XDG Portal D-Bus interfaces (never private compositor interfaces).
use crate::dbus::{
    DbusConn, DbusMessage, DbusValue, MSG_ERROR, MSG_METHOD_RETURN, MSG_SIGNAL,
};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    os::{
        fd::OwnedFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub const APP_ID: &str = "io.vvv.Vdagent";
pub const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub const IFACE_HOST_REGISTRY: &str = "org.freedesktop.host.portal.Registry";
pub const IFACE_REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
pub const IFACE_CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";
pub const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";
pub const IFACE_SESSION: &str = "org.freedesktop.portal.Session";

const PERSIST_MODE_PERSISTENT: u32 = 2;

pub fn default_token_path() -> Option<PathBuf> {
    if let Some(state_home) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(state_home).join("vvv-vdagent/restore_token"));
    }
    let home = env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".local/state/vvv-vdagent/restore_token"))
}

pub fn is_valid_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn load_restore_token(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    is_valid_uuid(trimmed).then(|| trimmed.to_owned())
}

pub fn save_restore_token(path: &Path, token: &str) -> io::Result<()> {
    if !is_valid_uuid(token) {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    let tmp = parent.join(format!(".restore_token.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    writeln!(file, "{token}")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

#[derive(Debug)]
pub enum PortalEvent {
    SelectionOwnerChanged {
        session_is_owner: bool,
        mime_types: Vec<String>,
    },
    SelectionTransfer {
        mime_type: String,
        serial: u32,
    },
    SelectionReadReply {
        call_serial: u32,
        fd: Option<OwnedFd>,
    },
    SelectionWriteReply {
        call_serial: u32,
        fd: Option<OwnedFd>,
    },
    SessionClosed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingFdCall {
    Read,
    Write,
}

pub struct PortalSession {
    pub conn: DbusConn,
    session_handle: String,
    token_counter: u64,
    pending_fd_calls: BTreeMap<u32, PendingFdCall>,
}

impl PortalSession {
    pub fn connect_session(token_file: Option<&Path>) -> io::Result<Self> {
        let conn = DbusConn::connect_session()?;
        Self::establish(conn, token_file)
    }

    pub fn establish(mut conn: DbusConn, token_file: Option<&Path>) -> io::Result<Self> {
        let sender_tok = conn.unique_name().trim_start_matches(':').replace('.', "_");

        // Subscribe to Portal Request, Clipboard, and Session signals before issuing calls.
        for rule in [
            "type='signal',interface='org.freedesktop.portal.Request',member='Response'",
            "type='signal',interface='org.freedesktop.portal.Clipboard',member='SelectionOwnerChanged'",
            "type='signal',interface='org.freedesktop.portal.Clipboard',member='SelectionTransfer'",
            "type='signal',interface='org.freedesktop.portal.Session',member='Closed'",
        ] {
            let s = conn.add_match(rule)?;
            let _ = conn.wait_reply_blocking(s, 5_000)?;
        }

        // Best-effort host app_id registration (`xdg-desktop-portal >= 1.20`) so GNOME's consent
        // prompt identifies `io.vvv.Vdagent` and persists `restore_token` in PermissionStore.
        if let Ok(reg_serial) = conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_HOST_REGISTRY,
            "Register",
            "sa{sv}",
            &[
                DbusValue::String(APP_ID.into()),
                DbusValue::Dict(BTreeMap::new()),
            ],
        ) {
            let _ = conn.wait_reply_blocking(reg_serial, 2_000);
        }

        let pid = std::process::id();
        let mut seq = 0u64;
        let mut next_tok = |prefix: &str| -> String {
            seq += 1;
            format!("vvv_{prefix}_{pid}_{seq}")
        };

        let saved_token = token_file.and_then(load_restore_token);
        match Self::try_start_once(&mut conn, &sender_tok, &mut next_tok, saved_token.as_deref()) {
            Ok((session_handle, new_token)) => {
                if let (Some(path), Some(tok)) = (token_file, new_token.as_deref())
                    && let Err(err) = save_restore_token(path, tok)
                {
                    eprintln!("vvv-vdagent: failed to save restore_token: {err}");
                }
                Ok(Self {
                    conn,
                    session_handle,
                    token_counter: seq,
                    pending_fd_calls: BTreeMap::new(),
                })
            }
            Err(first_err) if saved_token.is_some() => {
                eprintln!(
                    "vvv-vdagent: session restore with saved token failed ({first_err}); retrying fresh prompt"
                );
                if let Some(path) = token_file {
                    let _ = fs::remove_file(path);
                }
                let (session_handle, new_token) =
                    Self::try_start_once(&mut conn, &sender_tok, &mut next_tok, None)?;
                if let (Some(path), Some(tok)) = (token_file, new_token.as_deref()) {
                    let _ = save_restore_token(path, tok);
                }
                Ok(Self {
                    conn,
                    session_handle,
                    token_counter: seq,
                    pending_fd_calls: BTreeMap::new(),
                })
            }
            Err(err) => Err(err),
        }
    }

    fn try_start_once(
        conn: &mut DbusConn,
        sender_tok: &str,
        next_tok: &mut impl FnMut(&str) -> String,
        restore_token: Option<&str>,
    ) -> io::Result<(String, Option<String>)> {
        // 1. RemoteDesktop.CreateSession
        let create_tok = next_tok("create");
        let sess_tok = next_tok("sess");
        let mut create_opts = BTreeMap::new();
        create_opts.insert("handle_token".into(), DbusValue::variant_str(&create_tok));
        create_opts.insert(
            "session_handle_token".into(),
            DbusValue::variant_str(&sess_tok),
        );
        let create_serial = conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_REMOTE_DESKTOP,
            "CreateSession",
            "a{sv}",
            &[DbusValue::Dict(create_opts)],
        )?;
        let (code, create_res) =
            wait_portal_request(conn, create_serial, sender_tok, &create_tok, 15_000)?;
        if code != 0 {
            return Err(io::Error::other(format!(
                "RemoteDesktop.CreateSession declined (response={code})"
            )));
        }
        let session_handle = create_res
            .get("session_handle")
            .and_then(DbusValue::as_str)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CreateSession response missing session_handle",
                )
            })?
            .to_owned();

        // 2. RemoteDesktop.SelectDevices (types = 0: no input injection, persist_mode = 2 + restore_token)
        let select_tok = next_tok("select");
        let mut select_opts = BTreeMap::new();
        select_opts.insert("handle_token".into(), DbusValue::variant_str(&select_tok));
        select_opts.insert("types".into(), DbusValue::variant_u32(0));
        select_opts.insert(
            "persist_mode".into(),
            DbusValue::variant_u32(PERSIST_MODE_PERSISTENT),
        );
        if let Some(tok) = restore_token {
            select_opts.insert("restore_token".into(), DbusValue::variant_str(tok));
        }
        let select_serial = conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_REMOTE_DESKTOP,
            "SelectDevices",
            "oa{sv}",
            &[
                DbusValue::ObjectPath(session_handle.clone()),
                DbusValue::Dict(select_opts),
            ],
        )?;
        let (code, _) = wait_portal_request(conn, select_serial, sender_tok, &select_tok, 15_000)?;
        if code != 0 {
            close_session_best_effort(conn, &session_handle);
            return Err(io::Error::other(format!(
                "RemoteDesktop.SelectDevices failed (response={code})"
            )));
        }

        // 3. Clipboard.RequestClipboard (must be called before RemoteDesktop.Start)
        let req_clip_serial = conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_CLIPBOARD,
            "RequestClipboard",
            "oa{sv}",
            &[
                DbusValue::ObjectPath(session_handle.clone()),
                DbusValue::Dict(BTreeMap::new()),
            ],
        )?;
        if let Err(err) = conn.wait_reply_blocking(req_clip_serial, 10_000) {
            close_session_best_effort(conn, &session_handle);
            return Err(err);
        }

        // 4. RemoteDesktop.Start (unbounded timeout so user can approve first-time GNOME consent dialog)
        let start_tok = next_tok("start");
        let mut start_opts = BTreeMap::new();
        start_opts.insert("handle_token".into(), DbusValue::variant_str(&start_tok));
        let start_serial = conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_REMOTE_DESKTOP,
            "Start",
            "osa{sv}",
            &[
                DbusValue::ObjectPath(session_handle.clone()),
                DbusValue::String(String::new()),
                DbusValue::Dict(start_opts),
            ],
        )?;
        let (code, start_res) =
            wait_portal_request(conn, start_serial, sender_tok, &start_tok, -1)?;
        if code != 0 {
            close_session_best_effort(conn, &session_handle);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("RemoteDesktop.Start cancelled or denied (response={code})"),
            ));
        }
        let clipboard_enabled = start_res
            .get("clipboard_enabled")
            .and_then(DbusValue::as_bool)
            .unwrap_or(false);
        if !clipboard_enabled {
            close_session_best_effort(conn, &session_handle);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RemoteDesktop session started without clipboard_enabled=true",
            ));
        }
        let new_token = start_res
            .get("restore_token")
            .and_then(DbusValue::as_str)
            .map(str::to_owned);
        Ok((session_handle, new_token))
    }

    pub fn session_handle(&self) -> &str {
        &self.session_handle
    }

    pub fn set_selection(&mut self, mime_types: Vec<String>) -> io::Result<()> {
        let _ = self.token_counter;
        let mut opts = BTreeMap::new();
        opts.insert(
            "mime_types".into(),
            DbusValue::variant_string_array(mime_types),
        );
        self.conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_CLIPBOARD,
            "SetSelection",
            "oa{sv}",
            &[
                DbusValue::ObjectPath(self.session_handle.clone()),
                DbusValue::Dict(opts),
            ],
        )?;
        Ok(())
    }

    pub fn selection_read(&mut self, mime_type: &str) -> io::Result<u32> {
        let serial = self.conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_CLIPBOARD,
            "SelectionRead",
            "os",
            &[
                DbusValue::ObjectPath(self.session_handle.clone()),
                DbusValue::String(mime_type.to_owned()),
            ],
        )?;
        self.pending_fd_calls.insert(serial, PendingFdCall::Read);
        Ok(serial)
    }

    pub fn selection_write(&mut self, transfer_serial: u32) -> io::Result<u32> {
        let serial = self.conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_CLIPBOARD,
            "SelectionWrite",
            "ou",
            &[
                DbusValue::ObjectPath(self.session_handle.clone()),
                DbusValue::Uint32(transfer_serial),
            ],
        )?;
        self.pending_fd_calls.insert(serial, PendingFdCall::Write);
        Ok(serial)
    }

    pub fn selection_write_done(&mut self, transfer_serial: u32, success: bool) -> io::Result<()> {
        self.conn.send_call(
            PORTAL_DEST,
            PORTAL_PATH,
            IFACE_CLIPBOARD,
            "SelectionWriteDone",
            "oub",
            &[
                DbusValue::ObjectPath(self.session_handle.clone()),
                DbusValue::Uint32(transfer_serial),
                DbusValue::Bool(success),
            ],
        )?;
        Ok(())
    }

    pub fn close(&mut self) {
        close_session_best_effort(&mut self.conn, &self.session_handle);
    }

    pub fn poll_events(&mut self) -> io::Result<Vec<PortalEvent>> {
        self.conn.flush()?;
        let raw_msgs = self.conn.poll_messages()?;
        let mut events = Vec::new();
        for mut msg in raw_msgs {
            match msg.msg_type {
                MSG_METHOD_RETURN | MSG_ERROR => {
                    let Some(reply_serial) = msg.reply_serial else {
                        continue;
                    };
                    let Some(kind) = self.pending_fd_calls.remove(&reply_serial) else {
                        continue;
                    };
                    let fd = if msg.msg_type == MSG_METHOD_RETURN {
                        extract_fd_arg(&mut msg)
                    } else {
                        None
                    };
                    match kind {
                        PendingFdCall::Read => events.push(PortalEvent::SelectionReadReply {
                            call_serial: reply_serial,
                            fd,
                        }),
                        PendingFdCall::Write => events.push(PortalEvent::SelectionWriteReply {
                            call_serial: reply_serial,
                            fd,
                        }),
                    }
                }
                MSG_SIGNAL => {
                    let iface = msg.interface.as_deref().unwrap_or("");
                    let member = msg.member.as_deref().unwrap_or("");
                    if iface == IFACE_SESSION
                        && member == "Closed"
                        && msg.path.as_deref() == Some(self.session_handle.as_str())
                    {
                        events.push(PortalEvent::SessionClosed);
                    } else if iface == IFACE_CLIPBOARD && member == "SelectionOwnerChanged" {
                        let Some(sess) = msg.body.first().and_then(DbusValue::as_str) else {
                            continue;
                        };
                        if sess != self.session_handle {
                            continue;
                        }
                        let Some(opts) = msg.body.get(1).and_then(DbusValue::as_vardict) else {
                            continue;
                        };
                        let session_is_owner = opts
                            .get("session_is_owner")
                            .and_then(DbusValue::as_bool)
                            .unwrap_or(false);
                        let mime_types = opts
                            .get("mime_types")
                            .and_then(DbusValue::as_string_vec)
                            .unwrap_or_default();
                        events.push(PortalEvent::SelectionOwnerChanged {
                            session_is_owner,
                            mime_types,
                        });
                    } else if iface == IFACE_CLIPBOARD && member == "SelectionTransfer" {
                        let Some(sess) = msg.body.first().and_then(DbusValue::as_str) else {
                            continue;
                        };
                        if sess != self.session_handle {
                            continue;
                        }
                        let Some(mime) = msg.body.get(1).and_then(DbusValue::as_str) else {
                            continue;
                        };
                        let Some(serial) = msg.body.get(2).and_then(DbusValue::as_u32) else {
                            continue;
                        };
                        events.push(PortalEvent::SelectionTransfer {
                            mime_type: mime.to_owned(),
                            serial,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(events)
    }
}

fn extract_fd_arg(msg: &mut DbusMessage) -> Option<OwnedFd> {
    let idx = match msg.body.first()? {
        DbusValue::UnixFd(i) => *i as usize,
        _ => return None,
    };
    if idx < msg.fds.len() {
        // Swap-remove is safe since portal methods only return a single `h` descriptor (`idx == 0`).
        Some(msg.fds.remove(idx))
    } else {
        None
    }
}

fn close_session_best_effort(conn: &mut DbusConn, session_handle: &str) {
    let _ = conn.send_call(
        PORTAL_DEST,
        session_handle,
        IFACE_SESSION,
        "Close",
        "",
        &[],
    );
    let _ = conn.flush();
}

fn wait_portal_request(
    conn: &mut DbusConn,
    call_serial: u32,
    sender_tok: &str,
    handle_token: &str,
    timeout_ms: i32,
) -> io::Result<(u32, BTreeMap<String, DbusValue>)> {
    let predicted_path =
        format!("/org/freedesktop/portal/desktop/request/{sender_tok}/{handle_token}");
    let reply = conn.wait_reply_blocking(call_serial, 15_000)?;
    let actual_path = reply
        .body
        .first()
        .and_then(DbusValue::as_str)
        .unwrap_or(predicted_path.as_str())
        .to_owned();

    let sig = conn.wait_for_blocking(timeout_ms, |m| {
        m.msg_type == MSG_SIGNAL
            && m.interface.as_deref() == Some(IFACE_REQUEST)
            && m.member.as_deref() == Some("Response")
            && (m.path.as_deref() == Some(actual_path.as_str())
                || m.path.as_deref() == Some(predicted_path.as_str()))
    })?;
    let code = sig.body.first().and_then(DbusValue::as_u32).unwrap_or(2);
    let results = match sig.body.into_iter().nth(1) {
        Some(DbusValue::Dict(map)) => map,
        Some(DbusValue::Variant(_, inner)) => match *inner {
            DbusValue::Dict(map) => map,
            _ => BTreeMap::new(),
        },
        _ => BTreeMap::new(),
    };
    Ok((code, results))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_validation_and_token_persistence() {
        assert!(is_valid_uuid("123e4567-e89b-12d3-a456-426614174000"));
        assert!(!is_valid_uuid("not-a-uuid"));
        assert!(!is_valid_uuid("123e4567_e89b_12d3_a456_426614174000"));

        let dir = env::temp_dir().join(format!("vvv-vdagent-tok-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("state/restore_token");
        save_restore_token(&file, "123e4567-e89b-12d3-a456-426614174000").unwrap();
        assert_eq!(
            load_restore_token(&file).as_deref(),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
