use anyhow::{Context, Result, ensure};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc::Sender,
    task::JoinSet,
};

pub enum Incoming {
    Tcp(u16, TcpStream),
    Udp(u16, Arc<UdpSocket>, SocketAddr, Vec<u8>),
}

fn range(s: &str) -> Result<(u16, u16)> {
    let (a, b) = s.split_once('-').unwrap_or((s, s));
    let (a, b) = (a.parse()?, b.parse()?);
    ensure!(a > 0 && b >= a, "invalid port range");
    Ok((a, b))
}

fn rules(s: &str) -> Result<Vec<(SocketAddr, u16)>> {
    let mut rules = vec![];
    if s == "none" {
        return Ok(rules);
    }
    for spec in s.split(',') {
        let (ip, ports) = match spec.split_once('/') {
            Some((ip, ports)) => (ip.parse::<IpAddr>()?, ports),
            None => (Ipv4Addr::UNSPECIFIED.into(), spec),
        };
        let (host, guest) = ports.split_once(':').unwrap_or((ports, ports));
        let (a, b) = range(host)?;
        let (c, d) = range(guest)?;
        ensure!(b - a == d - c, "port range lengths must match");
        ensure!(rules.len() + usize::from(b - a) < 256, "too many listeners");
        rules.extend((a..=b).zip(c..=d).map(|(h, g)| (SocketAddr::new(ip, h), g)));
    }
    Ok(rules)
}

pub async fn bind(
    tcp: &str,
    udp: &str,
    tx: Sender<Incoming>,
) -> Result<JoinSet<std::io::Result<()>>> {
    let mut tasks = JoinSet::new();
    for (addr, guest) in rules(tcp)? {
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding TCP forward on {addr}"))?;
        let tx = tx.clone();
        tasks.spawn(async move {
            loop {
                let (s, _) = listener.accept().await?;
                if tx.send(Incoming::Tcp(guest, s)).await.is_err() {
                    return Ok(());
                }
            }
        });
    }
    for (addr, guest) in rules(udp)? {
        let socket = Arc::new(
            UdpSocket::bind(addr)
                .await
                .with_context(|| format!("binding UDP forward on {addr}"))?,
        );
        let tx = tx.clone();
        tasks.spawn(async move {
            let mut buf = vec![0; 65536];
            loop {
                let (n, peer) = socket.recv_from(&mut buf).await?;
                if tx
                    .send(Incoming::Udp(
                        guest,
                        socket.clone(),
                        peer,
                        buf[..n].to_vec(),
                    ))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
        });
    }
    Ok(tasks)
}
#[test]
fn parse_ranges() {
    let v = rules("::1/80:8080,5000-5002:100-102").unwrap();
    assert_eq!(v[0], ("[::1]:80".parse().unwrap(), 8080));
    assert_eq!(v[3].1, 102);
    assert!(rules("1-3:2").is_err());
    assert!(rules("1-65535").is_err());
}
