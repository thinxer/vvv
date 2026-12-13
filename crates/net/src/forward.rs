use anyhow::{Context, Result};
use std::{net::SocketAddr, sync::Arc};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc::Sender,
    task::JoinSet,
};
use vvv_net_config::forwards;

pub enum Incoming {
    Tcp(u16, TcpStream),
    Udp(u16, Arc<UdpSocket>, SocketAddr, Vec<u8>),
}

pub async fn bind(
    tcp: &str,
    udp: &str,
    tx: Sender<Incoming>,
) -> Result<JoinSet<std::io::Result<()>>> {
    let mut tasks = JoinSet::new();
    for (addr, guest) in forwards(tcp)? {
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
    for (addr, guest) in forwards(udp)? {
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
