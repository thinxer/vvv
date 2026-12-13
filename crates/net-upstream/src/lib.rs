//! Host-side transports. All destinations are numeric addresses supplied by the guest.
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

    pub async fn associate(&self, dest: SocketAddr) -> io::Result<Datagrams> {
        let mut prefix = vec![];
        let (relay, control) = match self {
            Self::Direct => (dest, None),
            Self::Socks5 { server, auth } => {
                let (tcp, addr) = request(*server, auth.as_ref(), 3, wildcard(*server)).await?;
                prefix.extend([0; 3]);
                encode(&mut prefix, dest);
                (addr.ok_or(ErrorKind::Unsupported)?, Some(tcp))
            }
        };
        let socket = UdpSocket::bind(wildcard(relay)).await?;
        socket.connect(relay).await?;
        Ok(Datagrams {
            socket,
            control,
            prefix,
        })
    }
}

/// One connected datagram path. The SOCKS association ends with its TCP control channel.
pub struct Datagrams {
    socket: UdpSocket,
    control: Option<TcpStream>,
    prefix: Vec<u8>,
}
impl Datagrams {
    /// Translate a connected socket's path MTU into the largest guest IP packet,
    /// accounting for differing IP header lengths and the SOCKS UDP envelope.
    pub fn guest_mtu(&self, guest_v4: bool, link_mtu: usize) -> u32 {
        let outer_v4 = self.socket.peer_addr().map_or(guest_v4, |ip| ip.is_ipv4());
        let outer = if outer_v4 { 20 } else { 40 };
        let inner = if guest_v4 { 20 } else { 40 };
        let path = self.path_mtu(outer_v4).unwrap_or(1280);
        let available = path.saturating_sub(outer + self.prefix.len()) + inner;
        available.clamp(if guest_v4 { 68 } else { 1280 }, link_mtu) as u32
    }

    #[cfg(target_os = "linux")]
    fn path_mtu(&self, v4: bool) -> Option<usize> {
        use std::os::fd::AsRawFd;
        let (level, option) = if v4 {
            (libc::IPPROTO_IP, libc::IP_MTU)
        } else {
            (libc::IPPROTO_IPV6, libc::IPV6_MTU)
        };
        let mut mtu: libc::c_int = 0;
        let mut size = size_of_val(&mtu) as libc::socklen_t;
        // SAFETY: the connected socket remains live and both output pointers
        // refer to initialized values of the types required by getsockopt.
        let rc = unsafe {
            libc::getsockopt(
                self.socket.as_raw_fd(),
                level,
                option,
                (&raw mut mtu).cast(),
                &mut size,
            )
        };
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
        let (level, option) = if self.socket.peer_addr()?.is_ipv4() {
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

    pub async fn send(&self, payload: &[u8]) -> io::Result<()> {
        if self.prefix.is_empty() {
            self.socket.send(payload).await?;
        } else {
            let mut buf = Vec::with_capacity(payload.len() + self.prefix.len());
            buf.extend_from_slice(&self.prefix);
            buf.extend_from_slice(payload);
            self.socket.send(&buf).await?;
        }
        Ok(())
    }
    pub async fn recv<'a>(&self, buf: &'a mut [u8]) -> io::Result<&'a [u8]> {
        loop {
            let n = if let Some(tcp) = &self.control {
                tokio::select! {
                    ready = tcp.readable() => {
                        ready?;
                        match tcp.try_read(&mut [0]) {
                            Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                            _ => return Err(Error::new(ErrorKind::ConnectionAborted, "SOCKS association ended")),
                        }
                    }
                    n = self.socket.recv(buf) => n?,
                }
            } else {
                self.socket.recv(buf).await?
            };
            // Connected socket checks relay identity. Also check RSV, FRAG and original endpoint.
            if buf[..n].starts_with(&self.prefix) {
                return Ok(&buf[self.prefix.len()..n]);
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
            buf[9] = 54;
            buf[10] = 1;
            sock.send_to(&buf[..len], peer).await.unwrap();
            buf[9] = 53;
            buf[10] = 43;
            sock.send_to(&buf[..len], peer).await.unwrap();
            c
        });
        let udp = proxy
            .associate("1.1.1.1:53".parse().unwrap())
            .await
            .unwrap();
        udp.send(&[42]).await.unwrap();
        let control = server.await.unwrap();
        assert_eq!(udp.recv(&mut [0; 100]).await.unwrap(), &[43]);
        drop(control);
        assert!(udp.recv(&mut [0; 100]).await.is_err());
    }
}
