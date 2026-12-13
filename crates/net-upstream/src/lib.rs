//! Host-side transports. UDP mappings preserve numeric peer addresses in both directions.
#[cfg(target_os = "linux")]
mod errqueue;

use std::{
    io::{self, Error, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
};

#[derive(Clone)]
pub enum Upstream {
    Direct,
    Socks5 {
        server: SocketAddr,
        auth: Option<(String, String)>,
    },
}

fn wildcard(addr: SocketAddr) -> SocketAddr {
    if addr.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    }
}

fn encode(out: &mut Vec<u8>, addr: SocketAddr) {
    match addr.ip() {
        IpAddr::V4(ip) => {
            out.push(1);
            out.extend(ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(4);
            out.extend(ip.octets());
        }
    }
    out.extend(addr.port().to_be_bytes());
}

async fn request(
    server: SocketAddr,
    auth: Option<&(String, String)>,
    command: u8,
    dest: SocketAddr,
) -> io::Result<(TcpStream, Option<SocketAddr>)> {
    let mut tcp = TcpStream::connect(server).await?;
    tcp.set_nodelay(true)?;
    let method = if auth.is_some() { 2 } else { 0 };
    tcp.write_all(&[5, 1, method]).await?;
    let mut pair = [0; 2];
    tcp.read_exact(&mut pair).await?;
    if pair != [5, method] {
        return Err(ErrorKind::PermissionDenied.into());
    }
    if let Some((user, password)) = auth {
        let mut buf = vec![1];
        for part in [user, password] {
            if !(1..=255).contains(&part.len()) {
                return Err(ErrorKind::InvalidInput.into());
            }
            buf.push(part.len() as u8);
            buf.extend(part.as_bytes());
        }
        tcp.write_all(&buf).await?;
        tcp.read_exact(&mut pair).await?;
        if pair != [1, 0] {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    let mut buf = vec![5, command, 0];
    encode(&mut buf, dest);
    tcp.write_all(&buf).await?;
    let mut header = [0; 4];
    tcp.read_exact(&mut header).await?;
    if header[0] != 5 || header[2] != 0 {
        return Err(ErrorKind::InvalidData.into());
    }
    match header[1] {
        0 => {}
        2 => return Err(ErrorKind::PermissionDenied.into()),
        5 => return Err(ErrorKind::ConnectionRefused.into()),
        6 => return Err(ErrorKind::TimedOut.into()),
        _ => return Err(ErrorKind::HostUnreachable.into()),
    }
    let ip = match header[3] {
        1 => Some(IpAddr::V4(Ipv4Addr::from(tcp.read_u32().await?))),
        4 => Some(IpAddr::V6(Ipv6Addr::from(tcp.read_u128().await?))),
        3 => {
            let len = tcp.read_u8().await? as usize;
            tcp.read_exact(&mut [0; 255][..len]).await?;
            None
        }
        _ => return Err(ErrorKind::InvalidData.into()),
    };
    let port = tcp.read_u16().await?;
    Ok((
        tcp,
        ip.map(|ip| SocketAddr::new(if ip.is_unspecified() { server.ip() } else { ip }, port)),
    ))
}

impl Upstream {
    pub async fn connect(&self, dest: SocketAddr) -> io::Result<TcpStream> {
        match self {
            Self::Direct => TcpStream::connect(dest).await,
            Self::Socks5 { server, auth } => Ok(request(*server, auth.as_ref(), 1, dest).await?.0),
        }
    }

    /// Allocate one UDP mapping for a guest endpoint, independent of its peers.
    pub async fn associate(&self, guest: SocketAddr) -> io::Result<Datagrams> {
        let (socket, path) = match self {
            Self::Direct => {
                let socket = UdpSocket::bind(wildcard(guest)).await?;
                #[cfg(target_os = "linux")]
                errqueue::enable(&socket, guest.is_ipv4())?;
                (socket, Path::Direct)
            }
            Self::Socks5 { server, auth } => {
                let (tcp, addr) = request(*server, auth.as_ref(), 3, wildcard(*server)).await?;
                let relay = addr.ok_or(ErrorKind::Unsupported)?;
                let socket = UdpSocket::bind(wildcard(relay)).await?;
                // Only the negotiated relay may supply encapsulated packets.
                socket.connect(relay).await?;
                (socket, Path::Socks5(tcp))
            }
        };
        Ok(Datagrams { socket, path })
    }
}

enum Path {
    Direct,
    Loopback,
    Socks5(TcpStream),
}

/// An error for a particular destination on a shared direct UDP socket.
#[derive(Debug)]
pub struct DatagramError {
    pub dest: SocketAddr,
    pub error: Error,
    pub local: bool,
    pub mtu: Option<u32>,
}

pub struct Datagrams {
    socket: UdpSocket,
    path: Path,
}

// Only unfragmented UDP packets with a numeric source are supported.
fn decode(packet: &[u8]) -> Option<(SocketAddr, &[u8])> {
    let (ip, rest) = match packet {
        [0, 0, 0, 1, rest @ ..] => {
            let (ip, rest) = rest.split_first_chunk::<4>()?;
            (IpAddr::from(*ip), rest)
        }
        [0, 0, 0, 4, rest @ ..] => {
            let (ip, rest) = rest.split_first_chunk::<16>()?;
            (IpAddr::from(*ip), rest)
        }
        _ => return None,
    };
    let (port, data) = rest.split_first_chunk::<2>()?;
    Some((SocketAddr::new(ip, u16::from_be_bytes(*port)), data))
}

impl Datagrams {
    /// Whether this mapping has a separate destination-specific error queue.
    pub fn reports_errors(&self) -> bool {
        cfg!(target_os = "linux") && matches!(self.path, Path::Direct)
    }

    /// A normal send or receive can surface an error for an earlier packet.
    pub fn take_error(&self) -> Option<DatagramError> {
        #[cfg(target_os = "linux")]
        if matches!(self.path, Path::Direct) {
            return errqueue::read(&self.socket).ok();
        }
        None
    }

    /// Receive asynchronous ICMP feedback where the OS identifies the peer.
    pub async fn recv_error(&self) -> io::Result<DatagramError> {
        #[cfg(target_os = "linux")]
        if matches!(self.path, Path::Direct) {
            return self
                .socket
                .async_io(tokio::io::Interest::ERROR, || errqueue::read(&self.socket))
                .await;
        }
        std::future::pending().await
    }

    /// The gateway exception is pinned to a single service on the host.
    pub async fn loopback(dest: SocketAddr) -> io::Result<Self> {
        if !dest.ip().is_loopback() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let socket = UdpSocket::bind(SocketAddr::new(dest.ip(), 0)).await?;
        socket.connect(dest).await?;
        Ok(Self {
            socket,
            path: Path::Loopback,
        })
    }

    /// Translate the path MTU, including the per-packet SOCKS envelope.
    pub fn guest_mtu(&self, dest: SocketAddr, link_mtu: usize) -> u32 {
        let v4 = dest.is_ipv4();
        let outer_v4 = self.socket.local_addr().map_or(v4, |ip| ip.is_ipv4());
        let outer = if outer_v4 { 20 } else { 40 };
        let inner = if v4 { 20 } else { 40 };
        let overhead = if matches!(self.path, Path::Socks5(_)) {
            if v4 { 10 } else { 22 }
        } else {
            0
        };
        let path = self.path_mtu(outer_v4).unwrap_or(1280);
        let available = path.saturating_sub(outer + overhead) + inner;
        available.clamp(if v4 { 68 } else { 1280 }, link_mtu) as u32
    }

    #[cfg(target_os = "linux")]
    fn path_mtu(&self, v4: bool) -> Option<usize> {
        use std::os::fd::AsRawFd;
        let (level, option) = if v4 {
            (libc::IPPROTO_IP, libc::IP_MTU)
        } else {
            (libc::IPPROTO_IPV6, libc::IPV6_MTU)
        };
        // Direct UDP gets per-destination MTUs through the error queue.
        if matches!(self.path, Path::Direct) {
            return None;
        }
        let fd = self.socket.as_raw_fd();
        let mut mtu: libc::c_int = 0;
        let mut size = size_of_val(&mtu) as libc::socklen_t;
        // SAFETY: the connected socket remains live and both output pointers
        // refer to initialized values of the types required by getsockopt.
        let rc = unsafe { libc::getsockopt(fd, level, option, (&raw mut mtu).cast(), &mut size) };
        (rc == 0 && mtu > 0).then_some(mtu as usize)
    }

    #[cfg(not(target_os = "linux"))]
    fn path_mtu(&self, _: bool) -> Option<usize> {
        None
    }

    /// On Linux, preserve IPv4 DF while allowing a reassembled guest datagram
    /// to be fragmented again by the host. IPv6 packets already fragmented by
    /// the guest may also be source-fragmented on the new path.
    #[cfg(target_os = "linux")]
    pub fn set_fragmentable(&self, allow: bool) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let (level, option) = if self.socket.local_addr()?.is_ipv4() {
            (libc::IPPROTO_IP, libc::IP_MTU_DISCOVER)
        } else {
            (libc::IPPROTO_IPV6, libc::IPV6_MTU_DISCOVER)
        };
        let policy = if allow {
            libc::IP_PMTUDISC_DONT
        } else {
            libc::IP_PMTUDISC_DO
        };
        // SAFETY: policy is a valid int borrowed for the duration of the call.
        let rc = unsafe {
            libc::setsockopt(
                self.socket.as_raw_fd(),
                level,
                option,
                (&raw const policy).cast(),
                size_of_val(&policy) as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(Error::last_os_error())
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn set_fragmentable(&self, _: bool) -> io::Result<()> {
        Ok(())
    }

    pub async fn send_to(&self, payload: &[u8], dest: SocketAddr) -> io::Result<()> {
        match self.path {
            Path::Direct => self.socket.send_to(payload, dest).await?,
            Path::Loopback => self.socket.send(payload).await?,
            Path::Socks5(_) => {
                let mut buf = Vec::with_capacity(payload.len() + 22);
                buf.extend([0; 3]);
                encode(&mut buf, dest);
                buf.extend_from_slice(payload);
                self.socket.send(&buf).await?
            }
        };
        Ok(())
    }

    pub async fn recv_from<'a>(&self, buf: &'a mut [u8]) -> io::Result<(SocketAddr, &'a [u8])> {
        let Path::Socks5(tcp) = &self.path else {
            let (n, peer) = self.socket.recv_from(buf).await?;
            return Ok((peer, &buf[..n]));
        };
        loop {
            let n = tokio::select! {
                ready = tcp.readable() => {
                    ready?;
                    match tcp.try_read(&mut [0]) {
                        Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                        _ => return Err(Error::new(ErrorKind::ConnectionAborted, "SOCKS association ended")),
                    }
                }
                n = self.socket.recv(buf) => n?,
            };
            if let Some((peer, data)) = decode(&buf[..n]) {
                return Ok((peer, &buf[n - data.len()..n]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn authenticated_connect_preserves_ipv6_and_stream() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Upstream::Socks5 {
            server: l.local_addr().unwrap(),
            auth: Some(("u".into(), "p".into())),
        };
        let server = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut hello = [0; 3];
            c.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, [5, 1, 2]);
            c.write_all(&[5, 2]).await.unwrap();
            let mut auth = [0; 5];
            c.read_exact(&mut auth).await.unwrap();
            assert_eq!(auth, [1, 1, b'u', 1, b'p']);
            c.write_all(&[1, 0]).await.unwrap();
            let mut req = [0; 22];
            c.read_exact(&mut req).await.unwrap();
            assert_eq!(req[..4], [5, 1, 0, 4]);
            assert_eq!(req[20..], [1, 187]);
            c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0, 42])
                .await
                .unwrap();
        });
        let mut s = proxy
            .connect("[2001:db8::2]:443".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(s.read_u8().await.unwrap(), 42);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn udp_association_checks_source_and_control_lifetime() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Upstream::Socks5 {
            server: l.local_addr().unwrap(),
            auth: None,
        };
        let server = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut hello = [0; 3];
            c.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, [5, 1, 0]);
            c.write_all(&[5, 0]).await.unwrap();
            let mut req = [0; 10];
            c.read_exact(&mut req).await.unwrap();
            assert_eq!(req, [5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
            let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut reply = vec![5, 0, 0];
            encode(&mut reply, sock.local_addr().unwrap());
            c.write_all(&reply).await.unwrap();
            let mut buf = [0; 100];
            let (len, peer) = sock.recv_from(&mut buf).await.unwrap();
            assert_eq!(buf[..len], [0, 0, 0, 1, 1, 1, 1, 1, 0, 53, 42]);
            buf[2] = 1; // Unsupported SOCKS fragment
            sock.send_to(&buf[..len], peer).await.unwrap();
            buf[2] = 0;
            buf[9] = 54; // A source the guest has never contacted
            buf[10] = 43;
            sock.send_to(&buf[..len], peer).await.unwrap();
            c
        });
        let udp = proxy
            .associate("10.0.2.15:4400".parse().unwrap())
            .await
            .unwrap();
        udp.send_to(&[42], "1.1.1.1:53".parse().unwrap())
            .await
            .unwrap();
        let control = server.await.unwrap();
        assert_eq!(
            udp.recv_from(&mut [0; 100]).await.unwrap(),
            ("1.1.1.1:54".parse().unwrap(), &[43][..])
        );
        drop(control);
        assert!(udp.recv_from(&mut [0; 100]).await.is_err());
    }

    #[test]
    fn socks_datagram_requires_a_complete_numeric_header() {
        for peer in ["192.0.2.3:53", "[2001:db8::a]:1234"] {
            let peer = peer.parse().unwrap();
            let mut packet = vec![0; 3];
            encode(&mut packet, peer);
            for n in 0..packet.len() {
                assert_eq!(decode(&packet[..n]), None);
            }
            assert_eq!(decode(&packet), Some((peer, &[][..])));
            packet[3] = 3;
            assert_eq!(decode(&packet), None);
            packet[1] = 1;
            packet[3] = 1;
            assert_eq!(decode(&packet), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn delayed_errors_identify_the_destination_and_leave_the_mapping_usable() {
        use tokio::time::{Duration, timeout};
        for local in ["127.0.0.1:0", "[::1]:0"] {
            let udp = Upstream::Direct
                .associate(local.parse().unwrap())
                .await
                .unwrap();
            let server = UdpSocket::bind(local).await.unwrap();
            let live = server.local_addr().unwrap();
            let closed = UdpSocket::bind(local).await.unwrap().local_addr().unwrap();
            udp.send_to(b"test", closed).await.unwrap();
            let err = timeout(Duration::from_secs(2), udp.recv_error())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(err.dest, closed);
            assert!(!err.local);
            assert_eq!(err.error.kind(), ErrorKind::ConnectionRefused);
            udp.send_to(b"ok", live).await.unwrap();
            let mut buf = [0; 2];
            server.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ok");
        }
    }

    #[tokio::test]
    async fn direct_mapping_reuses_port_and_accepts_new_sources() {
        for local in ["127.0.0.1:0", "[::1]:0"] {
            let udp = Upstream::Direct
                .associate(local.parse().unwrap())
                .await
                .unwrap();
            let mut buf = [0; 32];
            let mut addr = None;
            for _ in 0..2 {
                let server = UdpSocket::bind(local).await.unwrap();
                udp.send_to(b"query", server.local_addr().unwrap())
                    .await
                    .unwrap();
                let (_, peer) = server.recv_from(&mut buf).await.unwrap();
                assert_eq!(*addr.get_or_insert(peer), peer);
            }
            let other = UdpSocket::bind(local).await.unwrap();
            other.send_to(b"new", addr.unwrap()).await.unwrap();
            assert_eq!(
                udp.recv_from(&mut buf).await.unwrap(),
                (other.local_addr().unwrap(), &b"new"[..])
            );
        }
    }
}
