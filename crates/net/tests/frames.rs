//! Exercise the portable frame adapter with real loopback sockets and no VM.
use std::{
    net::{Ipv6Addr, SocketAddr, UdpSocket},
    os::unix::net::UnixDatagram,
    path::PathBuf,
    process::{Child, Command},
    time::Duration,
};
use vvv_net_core::{Flow, GUEST, Network, ROUTER, tcp::Tcp};

struct Backend {
    child: Child,
    peer: UnixDatagram,
    path: PathBuf,
    net: Network,
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("peer"));
    }
}
const WAIT: Duration = Duration::from_secs(3);

impl Backend {
    fn new(name: &str, args: &[&str]) -> Self {
        let path = PathBuf::from(format!("target/net-{}-{name}.sock", std::process::id()));
        std::fs::create_dir_all("target").unwrap();
        let addr = path.with_extension("peer");
        let peer = UnixDatagram::bind(&addr).unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        peer.set_write_timeout(Some(WAIT)).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_vvv-net"))
            .arg("--socket")
            .arg(&path)
            .arg("--peer")
            .arg(&addr)
            .args(["--id", "17"])
            .args(args)
            .spawn()
            .unwrap();
        let this = Self {
            child,
            peer,
            path,
            net: Network::new(17, 1500).unwrap(),
        };
        assert_eq!(this.recv(), this.net.advertisement());
        this
    }
    fn recv(&self) -> Vec<u8> {
        let mut buf = [0; 2048];
        let len = self.peer.recv(&mut buf).unwrap();
        buf[..len].to_vec()
    }
    fn send(&self, mut frame: Vec<u8>) {
        frame.copy_within(6..12, 0);
        frame[6..12].copy_from_slice(&self.net.guest_mac);
        self.peer.send_to(&frame, &self.path).unwrap();
    }
    fn udp(&self, src: SocketAddr, dst: SocketAddr, data: &[u8]) {
        let frames = self.net.datagram(
            Flow {
                guest: dst,
                remote: src,
            },
            data,
            7,
        );
        for f in frames.into_iter().rev() {
            self.send(f);
        }
    }
}

#[test]
fn occupied_forward_never_publishes_the_device_socket() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rule = format!("127.0.0.1/{}:22", listener.local_addr().unwrap().port());
    std::fs::create_dir_all("target").unwrap();
    let path = PathBuf::from(format!("target/net-{}-busy.sock", std::process::id()));
    let result = Command::new(env!("CARGO_BIN_EXE_vvv-net"))
        .arg("--socket")
        .arg(&path)
        .arg("--peer")
        .arg(path.with_extension("peer"))
        .args(["--tcp-ports", &rule])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("binding TCP forward"));
    assert!(!path.exists());
}

#[test]
fn host_loopback_requires_opt_in() {
    let b = Backend::new("denied", &[]);
    let dest = (ROUTER, 12345).into();
    b.udp((GUEST, 53).into(), dest, b"test");
    let reply = b.recv();
    assert_eq!(&reply[34..36], &[3, 13]);
    let mut client = Tcp::new((GUEST, 1234).into(), Some(dest), 1500, 123).unwrap();
    let mut syn = vec![];
    client.poll(Duration::ZERO, None, &mut syn);
    b.send(b.net.frame(&syn[0].0));
    let reply = b.recv();
    assert_ne!(reply[47] & 4, 0, "expected TCP reset");
}

#[test]
fn fragmented_direct_udp_and_ipv6() {
    let b = Backend::new("udp", &["--host-loopback"]);
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    server.set_read_timeout(Some(WAIT)).unwrap();
    let dest = (ROUTER, server.local_addr().unwrap().port()).into();
    let payload = vec![12; 8192];
    b.udp((GUEST, 6789).into(), dest, &payload);
    let mut buf = [0; 9000];
    let (n, peer) = server.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], payload);
    server.send_to(b"reply", peer).unwrap();
    assert_eq!(&b.recv()[42..], b"reply");

    let server = UdpSocket::bind("[::1]:0").unwrap();
    server.set_read_timeout(Some(WAIT)).unwrap();
    let dest = (b.net.gateway6, server.local_addr().unwrap().port()).into();
    let guest = Ipv6Addr::from_bits(b.net.gateway6.to_bits() + 1);
    b.udp((guest, 5555).into(), dest, b"ipv6");
    let (n, peer) = server.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"ipv6");
    server.send_to(b"reply6", peer).unwrap();
    assert_eq!(&b.recv()[62..], b"reply6");
}

#[test]
fn forwarded_udp_keeps_peers_distinct() {
    let bind = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = bind.local_addr().unwrap();
    drop(bind);
    let rule = format!("127.0.0.1/{}:53", addr.port());
    let b = Backend::new("forward", &["--udp-ports", &rule]);
    let mut peers = vec![];
    for i in 0..2 {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(WAIT)).unwrap();
        client.send_to(&[i], addr).unwrap();
        let packet = b.recv();
        assert_eq!(packet[42], i);
        let port = u16::from_be_bytes([packet[34], packet[35]]);
        peers.push((client, port));
    }
    assert_ne!(peers[0].1, peers[1].1);
    for (i, (client, port)) in peers.iter().enumerate() {
        b.udp((GUEST, 53).into(), (ROUTER, *port).into(), &[i as u8]);
        let mut buf = [0; 1];
        client.recv(&mut buf).unwrap();
        assert_eq!(buf[0], i as u8);
    }
}

fn accept(server: &std::net::TcpListener) -> std::net::TcpStream {
    server.set_nonblocking(true).unwrap();
    let start = std::time::Instant::now();
    let stream = loop {
        if let Ok((client, _)) = server.accept() {
            break client;
        }
        assert!(start.elapsed() < WAIT);
        std::thread::sleep(Duration::from_millis(5));
    };
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream
}

#[test]
fn guest_ipv6_dns_over_ipv4_socks5() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("socks5://{}", server.local_addr().unwrap());
    let b = Backend::new("socks", &["--proxy", &proxy]);
    let guest = Ipv6Addr::from_bits(b.net.gateway6.to_bits() + 1);
    let remote = b.net.dns6.unwrap();
    let mut tcp = Tcp::new((guest, 5454).into(), Some((remote, 53).into()), 1500, 1).unwrap();
    let mut frames = vec![];
    tcp.poll(Duration::ZERO, None, &mut frames);
    b.send(b.net.frame(&frames.remove(0).0));
    let start = std::time::Instant::now();
    let mut stream = accept(&server);
    let mut hello = [0; 3];
    stream.read_exact(&mut hello).unwrap();
    assert_eq!(hello, [5, 1, 0]);
    stream.write_all(&[5, 0]).unwrap();
    let mut request = [0; 22];
    stream.read_exact(&mut request).unwrap();
    assert_eq!(request[..4], [5, 1, 0, 4]);
    assert_eq!(request[4..20], remote.octets());
    assert_eq!(request[20..], [0, 53]);
    stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
    tcp.poll(start.elapsed(), Some(&b.recv()[14..]), &mut frames);
    assert!(tcp.socket().can_send());
    let data = b"\0\x03abc";
    tcp.socket().send_slice(data).unwrap();
    tcp.poll(start.elapsed(), None, &mut frames);
    for (ip, _) in frames {
        b.send(b.net.frame(&ip));
    }
    let mut got = [0; 5];
    stream.read_exact(&mut got).unwrap();
    assert_eq!(&got, data);
}

#[test]
fn full_cone_udp_over_socks_keeps_local_paths_isolated() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let control = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
    relay.set_read_timeout(Some(WAIT)).unwrap();
    let proxy = format!("socks5://{}", control.local_addr().unwrap());
    // One slot for the mapping, one for the gateway exception.
    let b = Backend::new(
        "cone",
        &["--proxy", &proxy, "--max-flows", "2", "--host-loopback"],
    );
    let guest = (GUEST, 3456).into();
    b.udp(guest, "192.0.2.1:53".parse().unwrap(), b"A");
    b.udp(guest, "192.0.2.2:123".parse().unwrap(), b"B");
    let mut stream = accept(&control);
    let mut hello = [0; 3];
    stream.read_exact(&mut hello).unwrap();
    assert_eq!(hello, [5, 1, 0]);
    stream.write_all(&[5, 0]).unwrap();
    let mut req = [0; 10];
    stream.read_exact(&mut req).unwrap();
    assert_eq!(req, [5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
    let mut reply = vec![5, 0, 0, 1, 127, 0, 0, 1];
    reply.extend_from_slice(&relay.local_addr().unwrap().port().to_be_bytes());
    stream.write_all(&reply).unwrap();
    let mut buf = [0; 128];
    let (n, peer) = relay.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], &[0, 0, 0, 1, 192, 0, 2, 1, 0, 53, b'A']);
    let (n, peer2) = relay.recv_from(&mut buf).unwrap();
    assert_eq!(peer, peer2);
    assert_eq!(&buf[..n], &[0, 0, 0, 1, 192, 0, 2, 2, 0, 123, b'B']);

    // An existing mapping cannot be used to bypass destination checks.
    b.udp(guest, "127.0.0.1:53".parse().unwrap(), b"bad");
    assert_eq!(&b.recv()[34..36], &[3, 13]);
    let local = UdpSocket::bind("127.0.0.1:0").unwrap();
    local.set_read_timeout(Some(WAIT)).unwrap();
    let port = local.local_addr().unwrap().port();
    b.udp(guest, (ROUTER, port).into(), b"local");
    let (n, local_peer) = local.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"local");
    local.send_to(b"response", local_peer).unwrap();
    let packet = b.recv();
    assert_eq!(&packet[26..30], &ROUTER.octets());
    assert_eq!(&packet[42..], b"response");

    // Reject other relays, mixed families and forged local/synthetic sources.
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger
        .send_to(&[0, 0, 0, 1, 192, 0, 2, 3, 0, 54, 1], peer)
        .unwrap();
    let mut v6 = vec![0, 0, 0, 4];
    v6.extend("2001:db8::1".parse::<Ipv6Addr>().unwrap().octets());
    v6.extend([0, 53, 0]);
    relay.send_to(&v6, peer).unwrap();
    for ip in [
        [10, 0, 2, 2],
        [10, 0, 2, 15],
        [127, 0, 0, 1],
        [169, 254, 1, 2],
        [224, 0, 0, 1],
        [255; 4],
        [0; 4],
    ] {
        let mut invalid = vec![0, 0, 0, 1];
        invalid.extend(ip);
        invalid.extend([0, 53, 0]);
        relay.send_to(&invalid, peer).unwrap();
    }
    relay
        .send_to(&[0, 0, 0, 1, 192, 0, 2, 3, 0, 0, 0], peer)
        .unwrap();
    relay
        .send_to(&[0, 0, 0, 1, 192, 0, 2, 3, 1, 2, b'C'], peer)
        .unwrap();
    let packet = b.recv();
    assert_eq!(&packet[26..30], &[192, 0, 2, 3]);
    assert_eq!(&packet[30..34], &GUEST.octets());
    assert_eq!(&packet[34..36], &[1, 2]);
    assert_eq!(&packet[36..38], &3456u16.to_be_bytes());
    assert_eq!(&packet[42..], b"C");
    assert!(control.accept().is_err(), "expected one SOCKS association");
}
