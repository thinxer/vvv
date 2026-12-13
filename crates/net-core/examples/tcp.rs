//! In-memory throughput of both TCP endpoints, including IP checksums and packet allocation.
use std::time::{Duration, Instant};
use vvv_net_core::tcp::{Tcp, WINDOW};

fn main() {
    for (client, server) in [
        ("10.0.2.15:12345", "203.0.113.1:443"),
        ("[fd00::2]:12345", "[2001:db8::1]:443"),
    ] {
        let server = server.parse().unwrap();
        let mut tx = Tcp::new(client.parse().unwrap(), Some(server), 1500, 1).unwrap();
        let mut rx = Tcp::new(server, None, 1500, 2).unwrap();
        let mut data = vec![];
        let mut acks = vec![];
        let mut bytes = 0;
        let mut packets = 0;
        let start = Instant::now();
        while bytes < 256 * 1024 * 1024 {
            let now = start.elapsed();
            assert!(now < Duration::from_secs(30));
            if tx.socket().can_send() {
                tx.socket().send_slice(&[42; WINDOW]).unwrap();
            }
            tx.poll(now, None, &mut data);
            packets += data.len();
            for (packet, _) in data.drain(..) {
                rx.poll(now, Some(&packet), &mut acks);
                while rx.socket().can_recv() {
                    bytes += rx.socket().recv(|b| (b.len(), b.len())).unwrap();
                }
            }
            for (ack, _) in acks.drain(..) {
                tx.poll(now, Some(&ack), &mut data);
            }
        }
        println!(
            "{client} {bytes} bytes in {packets} packets, {:.2} Gbit/s",
            bytes as f64 * 8e-9 / start.elapsed().as_secs_f64()
        );
    }
}
