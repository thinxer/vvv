//! AppleVirtIOSound transport for the shared vvv stereo playback device.
use crate::{Machine, block::Queue, kvm::RAM};
use anyhow::{Context, Result};
use base::AsRawDescriptor;
use hypervisor::Vm;
use std::{
    os::{fd::BorrowedFd, unix::net::UnixDatagram},
    path::Path,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use vhost_core::vring::{GuestMemory, SplitVring};
use vhost_snd::{AudioSink, VirtioSndDevice, protocol::*};

struct Playback(UnixDatagram);
impl AudioSink for Playback {
    fn audio_pcm(&mut self, rate: u32, channels: u16, pcm: &[u8]) {
        debug_assert_eq!((rate, channels), (48000, 2));
        // The vCPU lock must never wait for the streamer.
        let _ = self.0.send(pcm);
    }
}

pub struct Sound {
    mem: GuestMemory,
    rings: [SplitVring; NUM_QUEUES],
    device: VirtioSndDevice,
    wake: mpsc::SyncSender<()>,
    sink: Playback,
}

pub fn connect(machine: &Arc<Machine>, path: &Path) -> Result<()> {
    let ram = machine
        .vm
        .get_memory()
        .regions()
        .find(|r| r.guest_addr.0 == RAM)
        .context("no RAM")?;
    // SAFETY: the VM owns the backing FD throughout this mmap. The second
    // mapping is confined to guest RAM, using GPAs for both address spaces.
    let fd = unsafe { BorrowedFd::borrow_raw(ram.shm.as_raw_descriptor()) };
    let mem = GuestMemory::from_mmap_regions(&[(RAM, ram.size as u64, RAM, ram.shm_offset, fd)])?;
    let sink = UnixDatagram::unbound()?;
    sink.connect(path)?;
    sink.set_nonblocking(true)?;
    let (wake, rx) = mpsc::sync_channel(1);
    let sound = Sound {
        mem,
        rings: Default::default(),
        device: VirtioSndDevice::new(),
        wake,
        sink: Playback(sink),
    };
    machine.devices.lock().unwrap().pci.connect_sound(sound);
    let machine = machine.clone();
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            let mut delay = None;
            loop {
                if let Some(wait) = delay {
                    if matches!(
                        rx.recv_timeout(wait),
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    ) {
                        return;
                    }
                } else if rx.recv().is_err() {
                    return;
                }
                let mut devices = machine.devices.lock().unwrap();
                match devices.pci.play_audio(&machine.vm) {
                    Ok(next) => delay = next,
                    Err(err) => {
                        let _ = machine.tx.send(Err(err));
                        return;
                    }
                }
            }
        })?;
    Ok(())
}

impl Sound {
    pub fn reset(&mut self) {
        self.device.reset_device();
        self.rings = Default::default();
    }

    pub fn enable(&mut self, index: usize, q: &Queue) -> Result<()> {
        let ring = &mut self.rings[index];
        ring.set_size(q.size)?;
        ring.set_addrs(&self.mem, q.desc, q.used, q.avail)?;
        ring.enabled = true;
        Ok(())
    }

    pub fn kick(&self) {
        let _ = self.wake.try_send(());
    }

    pub fn process(&mut self) -> Result<([bool; NUM_QUEUES], Option<Duration>)> {
        let previous = self.rings.each_ref().map(SplitVring::used_index);
        let now = Instant::now();
        let [ctrl, _, tx, rx] = &mut self.rings;
        self.device.process_ctrlq(&self.mem, ctrl, tx, now)?;
        self.device.process_txq(&self.mem, tx, now)?;
        self.device.process_rxq(&self.mem, rx)?;
        let delay = self.device.drain_due_tx(&self.mem, tx, now, &mut self.sink);
        let changed = std::array::from_fn(|i| self.rings[i].used_index() != previous[i]);
        Ok((changed, delay))
    }
}
