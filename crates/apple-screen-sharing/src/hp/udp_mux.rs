// SPDX-License-Identifier: Apache-2.0
//! Shared UDP socket multiplexer with SRTCP-authenticated NAT latching (RFC 4961 / RFC 7362).
//!
//! One `UdpMux` binds a single local UDP port (e.g. video or audio) and serves any number of
//! concurrent HP sessions. Incoming SRTCP packets are authenticated against registered sessions;
//! the first valid packet latches the session's observed peer `SocketAddr` (traversing
//! port-rewriting NATs and supporting multiple clients behind the same NAT).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::hp::srtp::{self, MASTER_LEN, SrtpContext};
use crate::rfb::SessionId;
use crate::rfb::session::canonical_ip;

const RTCP_QUEUE_CAPACITY: usize = 128;
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(50);
/// RootShell's 8-byte unauthenticated empty RTCP Receiver Report sent to open NAT pinholes
/// before the server transmits the first RTP video packet.
const KEEPALIVE_RR: [u8; 8] = [0x80, 0xC9, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00];

/// Inbound RTCP notification delivered by [`UdpMux`].
pub struct InboundRtcp {
    pub bytes: Vec<u8>,
    pub peer: SocketAddr,
    pub arrival: Option<SystemTime>,
    /// `true` for SRTCP-authenticated packets; `false` for unauthenticated NAT keepalive probes.
    pub authenticated: bool,
}

struct PeerEntry {
    tcp_peer_ip: IpAddr,
    remote_ssrc: u32,
    rx_srtp: SrtpContext,
    current_addr: Option<SocketAddr>,
    authenticated: bool,
    latched: Arc<RwLock<Option<SocketAddr>>>,
    rtcp_tx: SyncSender<InboundRtcp>,
}

#[derive(Default)]
struct Routes {
    by_addr: HashMap<SocketAddr, SessionId>,
    sessions: HashMap<SessionId, PeerEntry>,
}

/// Shared UDP port multiplexer for HP media streams.
pub struct UdpMux {
    sock: Arc<UdpSocket>,
    routes: Arc<Mutex<Routes>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

/// Cloneable transmit handle for one HP session on a [`UdpMux`].
#[derive(Clone)]
pub struct MuxTx {
    sock: Arc<UdpSocket>,
    latched: Arc<RwLock<Option<SocketAddr>>>,
    fallback_peer: SocketAddr,
}

/// Receive handle and registration guard for one HP session on a [`UdpMux`].
/// Dropping `MuxRx` unregisters the session from the mux.
pub struct MuxRx {
    session: SessionId,
    routes: Arc<Mutex<Routes>>,
    rx: Receiver<InboundRtcp>,
    latched: Arc<RwLock<Option<SocketAddr>>>,
}

impl MuxTx {
    #[cfg(test)]
    pub(crate) fn for_test(sock: UdpSocket, peer: SocketAddr) -> Self {
        Self {
            sock: Arc::new(sock),
            latched: Arc::new(RwLock::new(Some(peer))),
            fallback_peer: peer,
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.sock.local_addr()
    }

    pub fn latched_peer(&self) -> Option<SocketAddr> {
        *self.latched.read().unwrap()
    }

    pub fn fallback_peer(&self) -> SocketAddr {
        self.fallback_peer
    }

    /// Sends `pkt` to the latched peer address, returning `Ok(None)` if not yet latched.
    pub fn send(&self, pkt: &[u8]) -> io::Result<Option<usize>> {
        let Some(peer) = self.latched_peer() else {
            return Ok(None);
        };
        self.sock.send_to(pkt, peer).map(Some)
    }

    /// Sends `pkt` to the latched peer if available, otherwise to `fallback_peer`.
    pub fn send_or_fallback(&self, pkt: &[u8]) -> io::Result<usize> {
        let peer = self.latched_peer().unwrap_or(self.fallback_peer);
        self.sock.send_to(pkt, peer)
    }
}

impl MuxRx {
    pub fn latched_peer(&self) -> Option<SocketAddr> {
        *self.latched.read().unwrap()
    }

    pub fn try_recv(&self) -> Result<InboundRtcp, TryRecvError> {
        self.rx.try_recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<InboundRtcp, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for MuxRx {
    fn drop(&mut self) {
        let mut routes = self.routes.lock().unwrap();
        if let Some(entry) = routes.sessions.remove(&self.session)
            && let Some(addr) = entry.current_addr
            && routes.by_addr.get(&addr) == Some(&self.session)
        {
            routes.by_addr.remove(&addr);
        }
    }
}

impl UdpMux {
    pub fn bind(
        bind: SocketAddr,
        send_buf: Option<usize>,
        timestampns: bool,
        thread_name: &str,
    ) -> Result<Arc<Self>> {
        let sock = UdpSocket::bind(bind).with_context(|| format!("binding UDP mux {bind}"))?;
        if let Some(bytes) = send_buf {
            let sref = socket2::SockRef::from(&sock);
            if let Err(e) = sref.set_send_buffer_size(bytes) {
                warn!("SO_SNDBUF {bytes}: {e}");
            }
        }
        if timestampns {
            enable_timestampns(&sock)?;
        }
        sock.set_read_timeout(Some(READ_POLL_TIMEOUT))?;
        let local = sock.local_addr()?;
        let sock = Arc::new(sock);
        let routes = Arc::new(Mutex::new(Routes::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let r_sock = sock.clone();
        let r_routes = routes.clone();
        let r_stop = stop.clone();
        let reader = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || read_loop(r_sock, r_routes, r_stop))?;
        info!(%local, thread_name, "HP UDP mux ready");
        Ok(Arc::new(Self {
            sock,
            routes,
            stop,
            reader: Some(reader),
        }))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.sock.local_addr()
    }

    pub fn register(
        &self,
        session: SessionId,
        tcp_peer_ip: IpAddr,
        fallback_peer: SocketAddr,
        remote_ssrc: u32,
        recv_key: &[u8; MASTER_LEN],
    ) -> (MuxTx, MuxRx) {
        self.register_with_hint(session, tcp_peer_ip, fallback_peer, None, remote_ssrc, recv_key)
    }

    /// Registers a session on this mux. If `known_peer` is `Some(addr)` (e.g. a renegotiated
    /// stream within the same TCP session whose UDP socket stayed open), pre-seeds `latched`
    /// with `addr` so media resumes through the existing NAT pinhole immediately.
    pub fn register_with_hint(
        &self,
        session: SessionId,
        tcp_peer_ip: IpAddr,
        fallback_peer: SocketAddr,
        known_peer: Option<SocketAddr>,
        remote_ssrc: u32,
        recv_key: &[u8; MASTER_LEN],
    ) -> (MuxTx, MuxRx) {
        let (rtcp_tx, rtcp_rx) = mpsc::sync_channel(RTCP_QUEUE_CAPACITY);
        let latched = Arc::new(RwLock::new(known_peer));
        {
            let mut routes = self.routes.lock().unwrap();
            if let Some(old) = routes.sessions.remove(&session)
                && let Some(addr) = old.current_addr
                && routes.by_addr.get(&addr) == Some(&session)
            {
                routes.by_addr.remove(&addr);
            }
            routes.sessions.insert(
                session,
                PeerEntry {
                    tcp_peer_ip: canonical_ip(tcp_peer_ip),
                    remote_ssrc,
                    rx_srtp: SrtpContext::new(recv_key),
                    current_addr: known_peer,
                    authenticated: false,
                    latched: latched.clone(),
                    rtcp_tx,
                },
            );
            if let Some(addr) = known_peer {
                routes.by_addr.insert(addr, session);
            }
        }
        let tx = MuxTx {
            sock: self.sock.clone(),
            latched: latched.clone(),
            fallback_peer: known_peer.unwrap_or(fallback_peer),
        };
        let rx = MuxRx {
            session,
            routes: self.routes.clone(),
            rx: rtcp_rx,
            latched,
        };
        (tx, rx)
    }
}

impl Drop for UdpMux {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

fn read_loop(sock: Arc<UdpSocket>, routes: Arc<Mutex<Routes>>, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        match recvmsg_from(&sock, &mut buf) {
            Ok((n, src, arrival)) => {
                route_packet(&routes, &buf[..n], src, arrival);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => {
                warn!("HP UDP mux recv error: {e}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn route_packet(
    routes: &Mutex<Routes>,
    pkt: &[u8],
    src: SocketAddr,
    arrival: Option<SystemTime>,
) {
    if pkt.len() < 8 || !srtp::is_rtcp(pkt) {
        return;
    }
    let mut routes = routes.lock().unwrap();
    if routes.sessions.is_empty() {
        return;
    }

    // Handle RootShell's 8-byte unauthenticated NAT-punch keepalive for an unauthenticated
    // session from the same TCP peer IP. Never overwrite an authenticated latch.
    if pkt == KEEPALIVE_RR {
        let canon_ip = canonical_ip(src.ip());
        if let Some(&existing) = routes.by_addr.get(&src)
            && routes
                .sessions
                .get(&existing)
                .is_some_and(|e| e.authenticated)
        {
            return;
        }
        let target = routes
            .sessions
            .iter()
            .find(|(_, e)| !e.authenticated && e.tcp_peer_ip == canon_ip && e.current_addr.is_none())
            .or_else(|| {
                routes
                    .sessions
                    .iter()
                    .find(|(_, e)| !e.authenticated && e.tcp_peer_ip == canon_ip)
            })
            .map(|(&sid, _)| sid);
        if let Some(sid) = target {
            let old_addr = {
                let entry = routes.sessions.get_mut(&sid).unwrap();
                let old = entry.current_addr.replace(src);
                *entry.latched.write().unwrap() = Some(src);
                let _ = entry.rtcp_tx.try_send(InboundRtcp {
                    bytes: Vec::new(),
                    peer: src,
                    arrival,
                    authenticated: false,
                });
                old
            };
            if old_addr != Some(src) {
                if let Some(old) = old_addr
                    && routes.by_addr.get(&old) == Some(&sid)
                {
                    routes.by_addr.remove(&old);
                }
                routes.by_addr.insert(src, sid);
                info!(
                    session = sid,
                    peer = %src,
                    old = ?old_addr,
                    "HP UDP peer tentatively latched via keepalive"
                );
            }
        }
        return;
    }

    // Fast path: packet arrived from an already-latched peer address.
    if let Some(&sid) = routes.by_addr.get(&src)
        && let Some(entry) = routes.sessions.get_mut(&sid)
    {
        let mut buf = pkt.to_vec();
        if entry.rx_srtp.unprotect_rtcp(&mut buf).is_ok() {
            if !entry.authenticated {
                entry.authenticated = true;
                info!(session = sid, peer = %src, "HP UDP peer latch authenticated");
            }
            let _ = entry.rtcp_tx.try_send(InboundRtcp {
                bytes: buf,
                peer: src,
                arrival,
                authenticated: true,
            });
            return;
        }
    }

    // Slow path: unlatched session or NAT rebinding. Authenticate via SRTCP before latching.
    let ssrc = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let canon_ip = canonical_ip(src.ip());
    let mut candidates: Vec<SessionId> = Vec::with_capacity(routes.sessions.len());
    // Tier 1: matching SSRC + matching TCP peer IP
    for (&sid, entry) in &routes.sessions {
        if entry.remote_ssrc == ssrc && entry.tcp_peer_ip == canon_ip {
            candidates.push(sid);
        }
    }
    // Tier 2: matching SSRC (any IP, e.g. client roamed)
    for (&sid, entry) in &routes.sessions {
        if entry.remote_ssrc == ssrc && entry.tcp_peer_ip != canon_ip {
            candidates.push(sid);
        }
    }
    // Tier 3: remaining sessions (in case client uses a secondary/zero SSRC in an RR)
    for (&sid, entry) in &routes.sessions {
        if entry.remote_ssrc != ssrc && entry.tcp_peer_ip == canon_ip {
            candidates.push(sid);
        }
    }
    for (&sid, entry) in &routes.sessions {
        if entry.remote_ssrc != ssrc && entry.tcp_peer_ip != canon_ip {
            candidates.push(sid);
        }
    }

    for sid in candidates {
        let mut buf = pkt.to_vec();
        let ok = routes
            .sessions
            .get_mut(&sid)
            .is_some_and(|e| e.rx_srtp.unprotect_rtcp(&mut buf).is_ok());
        if !ok {
            continue;
        }
        let old_addr = {
            let entry = routes.sessions.get_mut(&sid).unwrap();
            let old = entry.current_addr.replace(src);
            entry.authenticated = true;
            *entry.latched.write().unwrap() = Some(src);
            let _ = entry.rtcp_tx.try_send(InboundRtcp {
                bytes: buf,
                peer: src,
                arrival,
                authenticated: true,
            });
            old
        };
        if old_addr != Some(src) {
            if let Some(old) = old_addr
                && routes.by_addr.get(&old) == Some(&sid)
            {
                routes.by_addr.remove(&old);
            }
            routes.by_addr.insert(src, sid);
            info!(session = sid, peer = %src, old = ?old_addr, "HP UDP peer latched");
        }
        return;
    }
}

fn enable_timestampns(sock: &UdpSocket) -> io::Result<()> {
    let on: libc::c_int = 1;
    let ret = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TIMESTAMPNS,
            (&on as *const libc::c_int).cast(),
            size_of_val(&on) as _,
        )
    };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn recvmsg_from(
    sock: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(usize, SocketAddr, Option<SystemTime>)> {
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut control = [0usize; 16];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_name = (&mut storage as *mut libc::sockaddr_storage).cast();
        msg.msg_namelen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control);
        let n = libc::recvmsg(sock.as_raw_fd(), &mut msg, 0);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let addr = sockaddr_to_std(&storage, msg.msg_namelen)?;
        let mut arrival = None;
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET
                && (*c).cmsg_type == libc::SCM_TIMESTAMPNS
                && (*c).cmsg_len >= libc::CMSG_LEN(size_of::<libc::timespec>() as _) as usize
            {
                let t = libc::CMSG_DATA(c).cast::<libc::timespec>().read_unaligned();
                if t.tv_sec >= 0 && (0..1_000_000_000).contains(&t.tv_nsec) {
                    arrival = Some(UNIX_EPOCH + Duration::new(t.tv_sec as u64, t.tv_nsec as u32));
                    break;
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        Ok((n as usize, addr, arrival))
    }
}

fn sockaddr_to_std(
    storage: &libc::sockaddr_storage,
    len: libc::socklen_t,
) -> io::Result<SocketAddr> {
    match i32::from(storage.ss_family) {
        libc::AF_INET if (len as usize) >= size_of::<libc::sockaddr_in>() => {
            let sin = unsafe { &*(storage as *const _ as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            let port = u16::from_be(sin.sin_port);
            Ok(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        libc::AF_INET6 if (len as usize) >= size_of::<libc::sockaddr_in6>() => {
            let sin6 = unsafe { &*(storage as *const _ as *const libc::sockaddr_in6) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            let port = u16::from_be(sin6.sin6_port);
            Ok(SocketAddr::V6(SocketAddrV6::new(
                ip,
                port,
                sin6.sin6_flowinfo,
                sin6.sin6_scope_id,
            )))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported peer sockaddr family",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hp::rtcp;

    fn make_srtcp(key: &[u8; MASTER_LEN], ssrc: u32) -> Vec<u8> {
        let mut pkt = vec![0x80, rtcp::PT_RR, 0, 1];
        pkt.extend_from_slice(&ssrc.to_be_bytes());
        SrtpContext::new(key).protect_rtcp(&mut pkt).unwrap();
        pkt
    }

    #[test]
    fn latches_multiple_nat_clients_on_same_ip_and_rejects_spoof() {
        let mux = UdpMux::bind("127.0.0.1:0".parse().unwrap(), None, true, "test-mux").unwrap();
        let mux_addr = mux.local_addr().unwrap();

        let key1 = [0x11; MASTER_LEN];
        let key2 = [0x22; MASTER_LEN];
        let fallback: SocketAddr = "127.0.0.1:5992".parse().unwrap();
        let (tx1, rx1) = mux.register(1, fallback.ip(), fallback, 0xaaaa_1111, &key1);
        let (tx2, rx2) = mux.register(2, fallback.ip(), fallback, 0xbbbb_2222, &key2);

        // Before latching, sends are suppressed.
        assert_eq!(tx1.send(b"early").unwrap(), None);
        assert_eq!(tx2.send(b"early").unwrap(), None);

        // Two clients behind the same IP (127.0.0.1) with different NAT-rewritten ephemeral ports.
        let c1 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let c2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let attacker = UdpSocket::bind("127.0.0.1:0").unwrap();
        c1.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        c2.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

        // Attacker sends spoofed RTCP with c1's SSRC but wrong key.
        attacker
            .send_to(&make_srtcp(&[0x99; MASTER_LEN], 0xaaaa_1111), mux_addr)
            .unwrap();
        assert!(rx1.recv_timeout(Duration::from_millis(80)).is_err());
        assert_eq!(tx1.latched_peer(), None);

        // Client 1 and Client 2 send valid SRTCP from their NAT ports.
        c1.send_to(&make_srtcp(&key1, 0xaaaa_1111), mux_addr)
            .unwrap();
        c2.send_to(&make_srtcp(&key2, 0xbbbb_2222), mux_addr)
            .unwrap();

        let m1 = rx1.recv_timeout(Duration::from_secs(1)).unwrap();
        let m2 = rx2.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(m1.peer, c1.local_addr().unwrap());
        assert_eq!(m2.peer, c2.local_addr().unwrap());
        assert!(m1.arrival.is_some());
        assert_eq!(tx1.latched_peer(), Some(c1.local_addr().unwrap()));
        assert_eq!(tx2.latched_peer(), Some(c2.local_addr().unwrap()));

        // Server sends distinct payloads; each client receives only its own.
        assert_eq!(tx1.send(b"for-c1").unwrap(), Some(6));
        assert_eq!(tx2.send(b"for-c2").unwrap(), Some(6));
        let mut buf = [0u8; 32];
        let n1 = c1.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"for-c1");
        let n2 = c2.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n2], b"for-c2");

        // NAT rebind: client 1 switches to a new ephemeral port.
        let c1_rebound = UdpSocket::bind("127.0.0.1:0").unwrap();
        c1_rebound
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        c1_rebound
            .send_to(&make_srtcp(&key1, 0xaaaa_1111), mux_addr)
            .unwrap();
        let m1b = rx1.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(m1b.peer, c1_rebound.local_addr().unwrap());
        assert_eq!(tx1.latched_peer(), Some(c1_rebound.local_addr().unwrap()));
        assert_eq!(tx1.send(b"rebound").unwrap(), Some(7));
        let n1b = c1_rebound.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n1b], b"rebound");
    }

    #[test]
    fn keepalive_tentatively_latches_passive_nat_client_without_hijacking_authenticated_peer() {
        let mux = UdpMux::bind("127.0.0.1:0".parse().unwrap(), None, false, "test-ka").unwrap();
        let mux_addr = mux.local_addr().unwrap();

        let key1 = [0x33; MASTER_LEN];
        let fallback: SocketAddr = "127.0.0.1:5992".parse().unwrap();
        let (tx1, rx1) = mux.register(1, fallback.ip(), fallback, 0x1234_5678, &key1);

        // RootShell behind NAT sends 8-byte unauthenticated keepalive from ephemeral port.
        let rootshell = UdpSocket::bind("127.0.0.1:0").unwrap();
        rootshell
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        rootshell.send_to(&KEEPALIVE_RR, mux_addr).unwrap();

        let probe = rx1.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!probe.authenticated);
        assert_eq!(probe.peer, rootshell.local_addr().unwrap());
        assert_eq!(tx1.latched_peer(), Some(rootshell.local_addr().unwrap()));

        // Server sends video through the NAT pinhole; RootShell receives it and answers with SRTCP.
        tx1.send_or_fallback(b"idr").unwrap();
        let mut buf = [0u8; 32];
        let n = rootshell.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"idr");
        rootshell
            .send_to(&make_srtcp(&key1, 0x1234_5678), mux_addr)
            .unwrap();
        let auth = rx1.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(auth.authenticated);

        // Once authenticated, another keepalive from a different port cannot hijack the latch.
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        other.send_to(&KEEPALIVE_RR, mux_addr).unwrap();
        assert!(rx1.recv_timeout(Duration::from_millis(80)).is_err());
        assert_eq!(tx1.latched_peer(), Some(rootshell.local_addr().unwrap()));
    }
}
