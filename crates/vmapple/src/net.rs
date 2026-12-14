//! Private datagram link to vvv-net. Only Ethernet frames cross the socket.
use crate::Machine;
use anyhow::{Result, ensure};
use std::{
    os::unix::net::UnixDatagram,
    path::Path,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

pub const MAX_FRAME: usize = 1514;
pub type Sender = mpsc::SyncSender<Vec<u8>>;

pub fn connect(machine: &Arc<Machine>, path: &Path) -> Result<()> {
    let socket = UnixDatagram::bind(path.with_extension("nic"))?;
    socket.connect(path)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.send(b"VVV-NET1")?;
    let mut buf = [0; MAX_FRAME + 1];
    ensure!(socket.recv(&mut buf)? == 8, "invalid vvv-net link response");
    let mac = buf[..6].try_into()?;
    let mtu = u16::from_le_bytes(buf[6..8].try_into()?);
    ensure!((1280..=1500).contains(&mtu), "invalid vvv-net MTU");
    let identity: [u8; 8] = buf[..8].try_into()?;
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    socket.set_write_timeout(Some(Duration::from_millis(100)))?;
    let path = path.to_owned();

    // Never block a vCPU holding the shared PCI device lock on network I/O.
    let (tx, frames) = mpsc::sync_channel::<Vec<u8>>(256);
    let output = socket.try_clone()?;
    thread::Builder::new()
        .name("net-tx".into())
        .spawn(move || {
            for frame in frames {
                // The RX worker reconnects this shared socket on peer loss.
                // Never let a transient send error terminate the TX worker.
                let _ = output.send(&frame);
            }
        })?;
    machine
        .devices
        .lock()
        .unwrap()
        .pci
        .connect_net(mac, mtu, tx);
    let board = machine.clone();
    thread::Builder::new()
        .name("net-rx".into())
        .spawn(move || {
            let mut probing = false;
            loop {
                match socket.recv(&mut buf) {
                    Ok(n) => {
                        probing = false;
                        if (14..=usize::from(mtu) + 14).contains(&n) {
                            let mut dev = board.devices.lock().unwrap();
                            if let Err(e) = dev.pci.receive(&board.vm, &buf[..n]) {
                                let _ = board.tx.send(Err(e));
                                return;
                            }
                        }
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if !probing && e.kind() == std::io::ErrorKind::WouldBlock => {
                        // Unix datagrams have no EOF, including on an idle link.
                        if socket.send(b"VVV-NET1").is_ok() {
                            probing = true;
                            continue;
                        }
                    }
                    Err(_) => {}
                }
                let set_link = |up| board.devices.lock().unwrap().pci.link(&board.vm, up);
                eprintln!("vvv-net link down");
                if let Err(err) = set_link(false) {
                    let _ = board.tx.send(Err(err));
                    return;
                }
                loop {
                    thread::sleep(Duration::from_millis(250));
                    if socket.connect(&path).is_ok()
                        && socket.send(b"VVV-NET1").is_ok()
                        && matches!(socket.recv(&mut buf), Ok(8))
                        && buf[..8] == identity
                    {
                        break;
                    }
                }
                if let Err(err) = set_link(true) {
                    let _ = board.tx.send(Err(err));
                    return;
                }
                eprintln!("vvv-net link restored");
                probing = false;
            }
        })?;
    Ok(())
}
