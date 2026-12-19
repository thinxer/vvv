//! Each RDP mux listener owns its own cookies. On transport loss retain
//! only the selected guest's identity, never a seat or a capture.
use ironrdp_pdu::rdp::{client_info::ClientAutoReconnect, session_info::ServerAutoReconnect};
use rand_core::{OsRng, RngCore};
use rdp_server::acceptor::AutoReconnect;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use vvv_mux::{Controls, Guest};

const GRACE: Duration = Duration::from_secs(120);
const MAX_DISCONNECTED: usize = 128;

pub(crate) type SharedSessions = Arc<Mutex<Sessions>>;

#[derive(Default)]
pub(crate) struct Sessions {
    next: u32,
    live: HashMap<u32, Live>,
    recent: VecDeque<Saved>,
}

struct Live {
    cookie: ServerAutoReconnect,
    controls: Arc<Controls>,
    cancel: oneshot::Sender<()>,
}

struct Saved {
    cookie: ServerAutoReconnect,
    guest: Option<Guest>,
    expires: Instant,
}

impl Sessions {
    fn claim(&mut self, packet: &ClientAutoReconnect, now: Instant) -> Option<Saved> {
        let id = packet.logon_id;
        if let Some(live) = self.live.get(&id) {
            // A retry can arrive before the old socket reports a broken link.
            if !packet.verify(&live.cookie) || live.controls.disconnect_requested() {
                return None;
            }
            let live = self.live.remove(&id).unwrap();
            let guest = live.controls.current_guest();
            let _ = live.cancel.send(());
            return Some(Saved {
                cookie: live.cookie,
                guest,
                expires: now + GRACE,
            });
        }
        self.recent.retain(|s| s.expires > now);
        let i = self.recent.iter().position(|s| packet.verify(&s.cookie))?;
        self.recent.remove(i)
    }

    fn save(&mut self, saved: Saved) {
        if self.recent.len() == MAX_DISCONNECTED {
            self.recent.pop_front();
        }
        self.recent.push_back(saved);
    }
}

pub(crate) struct Connection {
    sessions: SharedSessions,
    controls: Arc<Controls>,
    cancel: Option<oneshot::Sender<()>>,
    logon_id: u32,
    // Keep the old cookie until its replacement is delivered, so a failed
    // handshake can be retried within the original deadline.
    claimed: Option<Saved>,
}

impl Connection {
    pub(crate) fn new(
        sessions: SharedSessions,
        controls: Arc<Controls>,
        cancel: oneshot::Sender<()>,
    ) -> Self {
        let logon_id = {
            let mut store = sessions.lock().unwrap();
            store.next = store.next.wrapping_add(1);
            store.next
        };
        Self {
            sessions,
            controls,
            cancel: Some(cancel),
            logon_id,
            claimed: None,
        }
    }

    // The superseded connection may still be tearing down after its
    // replacement has already registered a new cookie for this logon.
    fn take_live(&self, sessions: &mut Sessions) -> Option<Live> {
        let live = sessions.live.get(&self.logon_id)?;
        if !Arc::ptr_eq(&live.controls, &self.controls) {
            return None;
        }
        sessions.live.remove(&self.logon_id)
    }
}

impl AutoReconnect for Connection {
    fn try_resume(&mut self, packet: &ClientAutoReconnect) -> bool {
        let Some(saved) = self.sessions.lock().unwrap().claim(packet, Instant::now()) else {
            return false;
        };
        self.logon_id = packet.logon_id;
        if let Some(guest) = &saved.guest {
            self.controls.resume(guest.clone());
        }
        self.claimed = Some(saved);
        true
    }

    fn new_cookie(&self) -> ServerAutoReconnect {
        let mut random_bits = [0; 16];
        OsRng.fill_bytes(&mut random_bits);
        ServerAutoReconnect {
            logon_id: self.logon_id,
            random_bits,
        }
    }

    fn issued(&mut self, cookie: ServerAutoReconnect) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(cancel) = self.cancel.take() {
            self.claimed = None;
            sessions.live.insert(
                self.logon_id,
                Live {
                    cookie,
                    controls: self.controls.clone(),
                    cancel,
                },
            );
        } else if let Some(live) = sessions.live.get_mut(&self.logon_id)
            && Arc::ptr_eq(&live.controls, &self.controls)
        {
            live.cookie = cookie;
        }
    }

    fn logoff(&mut self) {
        self.claimed = None;
        self.take_live(&mut self.sessions.lock().unwrap());
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(saved) = self.claimed.take() {
            sessions.save(saved);
        } else if let Some(live) = self.take_live(&mut sessions)
            && !self.controls.disconnect_requested()
        {
            sessions.save(Saved {
                cookie: live.cookie,
                guest: self.controls.current_guest(),
                expires: Instant::now() + GRACE,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(sessions: &SharedSessions) -> (Connection, oneshot::Receiver<()>) {
        let (cancel, cancelled) = oneshot::channel();
        (
            Connection::new(sessions.clone(), Arc::default(), cancel),
            cancelled,
        )
    }

    fn issue(connection: &mut Connection) -> ClientAutoReconnect {
        let cookie = connection.new_cookie();
        let response = ClientAutoReconnect::from_server_cookie(&cookie);
        connection.issued(cookie);
        response
    }

    #[test]
    fn only_a_valid_cookie_can_replace_a_half_open_connection() {
        let sessions = Arc::default();
        let (mut first, mut cancelled) = connection(&sessions);
        let old = issue(&mut first);
        let packet = issue(&mut first); // periodic refresh
        let mut invalid = packet.clone();
        invalid.security_verifier[0] ^= 1;
        let (mut second, _) = connection(&sessions);
        assert!(!second.try_resume(&invalid));
        assert!(!second.try_resume(&old));
        assert!(cancelled.try_recv().is_err());
        assert!(second.try_resume(&packet));
        assert_eq!(cancelled.try_recv(), Ok(()));
        let next = issue(&mut second);
        assert_eq!(packet.logon_id, next.logon_id);
        drop(first);
        drop(second);
        let (mut third, _) = connection(&sessions);
        assert!(!third.try_resume(&packet));
        assert!(third.try_resume(&next));
        let last = issue(&mut third);
        third.logoff();
        drop(third);
        assert!(!connection(&sessions).0.try_resume(&last));
    }

    #[test]
    fn interrupted_reconnect_keeps_the_original_deadline() {
        let sessions = Arc::default();
        let (mut first, _) = connection(&sessions);
        let packet = issue(&mut first);
        drop(first);
        let deadline = sessions.lock().unwrap().recent[0].expires;
        let (mut retry, _) = connection(&sessions);
        assert!(retry.try_resume(&packet));
        assert!(!connection(&sessions).0.try_resume(&packet));
        drop(retry);
        let mut store = sessions.lock().unwrap();
        assert_eq!(store.recent[0].expires, deadline);
        assert!(store.claim(&packet, deadline).is_none());
    }
}
