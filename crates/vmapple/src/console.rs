//! A dedicated virtio-console port carries SPICE agent messages. It has no
//! connection to PL011, the firmware log or the guest's root shell.
use crate::{Machine, block::Queue};
use anyhow::{Result, ensure};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, mpsc},
    time::Duration,
};
use vm_memory::GuestMemory;

const TX_DEPTH: usize = 128;
const LIMIT: usize = 256 * 1024;
pub struct Console {
    control: VecDeque<Vec<u8>>,
    pending: VecDeque<u8>,
    in_flight: usize,
    output: mpsc::SyncSender<Vec<u8>>,
}

pub fn connect(machine: &Arc<Machine>, path: &Path) -> Result<()> {
    let mut input = UnixStream::connect(path)?;
    let mut output = input.try_clone()?;
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(TX_DEPTH);
    let console = Console {
        control: Default::default(),
        pending: Default::default(),
        in_flight: 0,
        output: tx,
    };
    machine.devices.lock().unwrap().pci.connect_console(console);
    let writer = Arc::downgrade(machine);
    std::thread::Builder::new()
        .name("agent-tx".into())
        .spawn(move || {
            for bytes in rx {
                if output.write_all(&bytes).is_err() {
                    break;
                }
                let Some(machine) = writer.upgrade() else {
                    break;
                };
                if let Err(e) = machine.devices.lock().unwrap().pci.agent_sent(&machine.vm) {
                    eprintln!("console output: {e}");
                    break;
                }
            }
        })?;
    let machine = machine.clone();
    std::thread::Builder::new()
        .name("agent-rx".into())
        .spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = input.read(&mut buf) {
                if n == 0 {
                    break;
                }
                loop {
                    let result = machine
                        .devices
                        .lock()
                        .unwrap()
                        .pci
                        .agent_input(&machine.vm, &buf[..n]);
                    match result {
                        Ok(true) => break,
                        Ok(false) => std::thread::sleep(Duration::from_millis(5)),
                        Err(e) => {
                            eprintln!("console input: {e}");
                            return;
                        }
                    }
                }
            }
        })?;
    Ok(())
}

impl Console {
    // A full channel leaves descriptors on the guest's available ring.
    // Resume that ring once the writer makes room, even without a new kick.
    pub fn sent(&mut self) -> bool {
        self.in_flight -= 1;
        self.in_flight == TX_DEPTH - 1
    }

    pub fn enqueue(&mut self, data: &[u8]) -> bool {
        if self.pending.len() + data.len() > LIMIT {
            return false;
        }
        self.pending.extend(data);
        true
    }

    fn message(&mut self, event: u16, value: u16, name: &[u8]) {
        let mut msg = vec![0; 4]; // port 0
        msg.extend(event.to_le_bytes());
        msg.extend(value.to_le_bytes());
        msg.extend(name);
        self.control.push_back(msg);
    }

    pub fn kick(
        &mut self,
        mem: &GuestMemory,
        queues: &mut [Queue; 4],
        index: usize,
    ) -> Result<bool> {
        let q = &mut queues[index];
        match index {
            0 => q.console_rx(mem, &mut self.pending),
            1 => q.console_tx(mem, TX_DEPTH - self.in_flight, |bytes| {
                // Never wait on the bridge or discard bytes mid-message.
                if self.output.try_send(bytes).is_ok() {
                    self.in_flight += 1;
                } else {
                    eprintln!("agent disconnected");
                }
                Ok(())
            }),
            2 => {
                let mut notify = false;
                while let Some(data) = self.control.front() {
                    let mut msg = VecDeque::from(data.clone());
                    let changed = q.console_rx(mem, &mut msg)?;
                    if !msg.is_empty() {
                        break;
                    }
                    self.control.pop_front();
                    notify |= changed;
                }
                Ok(notify)
            }
            3 => q.console_tx(mem, usize::MAX, |bytes| {
                ensure!(bytes.len() >= 8, "short console control message");
                match u16::from_le_bytes(bytes[4..6].try_into()?) {
                    0 => {
                        self.control.clear();
                        self.message(1, 1, &[]);
                    } // DEVICE_READY -> PORT_ADD
                    3 if bytes[6] == 1 => {
                        self.control.clear();
                        self.message(7, 0, b"com.redhat.spice.0");
                        self.message(6, 1, &[]); // PORT_OPEN
                    }
                    _ => {}
                }
                Ok(())
            }),
            _ => unreachable!(),
        }
    }
}
