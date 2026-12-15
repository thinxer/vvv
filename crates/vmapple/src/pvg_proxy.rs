//! Pure-Rust `crosvm` `BusDevice` proxy forwarding Apple PVG and `IOSurface` MMIO accesses
//! (`0x3020_0000..0x3022_0000`), guest RAM `memfd`, and VGICv3 SPI notifications (`0x10`, `0x11`)
//! over `pvg.sock` to the standalone `vvv-pvg` daemon.
use crate::kvm;
use anyhow::{Context, Result, anyhow, bail, ensure};
use base::AsRawDescriptor;
use devices::{BusAccessInfo, BusDevice, Suspendable};
use hypervisor::{Vm, kvm::KvmVm};
use std::{
    fs, io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::ExitCode,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use vm_control::{DeviceId, PlatformDeviceId};
use vvv_pvg_proto::{
    PvgInit, SPI_IOSURFACE, SPI_PVG, create_eventfd, drain_eventfd, mmio_read, mmio_write,
    send_init,
};

pub struct PvgBus {
    stream: UnixStream,
    exit_tx: mpsc::Sender<Result<ExitCode>>,
    disconnected: bool,
}

impl PvgBus {
    pub fn connect(
        vm: &Arc<KvmVm>,
        socket_path: &Path,
        work_dir: &Path,
        refresh_hz: u16,
        bridged: bool,
        shm: bool,
        exit_tx: mpsc::Sender<Result<ExitCode>>,
    ) -> Result<Self> {
        let mut ram_region = None;
        for region in vm.get_memory().regions() {
            if region.guest_addr.0 == kvm::RAM {
                ensure!(ram_region.is_none(), "expected one shared RAM region");
                let raw = region.shm.as_raw_descriptor();
                // SAFETY: `region.shm` remains valid for the duration of `regions()` iteration
                // and we immediately duplicate it into an `OwnedFd`.
                let dup = unsafe { BorrowedFd::borrow_raw(raw) }.try_clone_to_owned()?;
                ram_region = Some((
                    dup,
                    region.guest_addr.0,
                    region.size as u64,
                    region.shm_offset,
                ));
            }
        }
        let (ram_fd, ram_gpa, ram_size, ram_shm_offset) =
            ram_region.context("missing shared guest RAM region")?;

        let irq_iosurface = create_eventfd().context("creating IOSurface irq eventfd")?;
        let irq_gpu = create_eventfd().context("creating PVG irq eventfd")?;
        let canonical_dir = fs::canonicalize(work_dir)
            .with_context(|| format!("resolving PVG work dir {}", work_dir.display()))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match UnixStream::connect(socket_path) {
                Ok(s) => break s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("connecting to {}", socket_path.display()));
                }
            }
        };

        let init = PvgInit {
            ram_gpa,
            ram_size,
            ram_shm_offset,
            refresh_hz,
            bridged,
            shm,
            work_dir: canonical_dir,
        };
        send_init(
            &stream,
            &init,
            ram_fd.as_fd(),
            irq_iosurface.as_fd(),
            irq_gpu.as_fd(),
        )
        .context("initializing standalone vvv-pvg daemon")?;

        let watch_stream = stream.try_clone().context("cloning pvg.sock handle")?;
        let vm_irq = vm.clone();
        let irq_exit_tx = exit_tx.clone();
        thread::Builder::new()
            .name("pvg-irq".into())
            .spawn(move || {
                let mut fds = [
                    libc::pollfd {
                        fd: irq_iosurface.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: irq_gpu.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: watch_stream.as_raw_fd(),
                        events: 0,
                        revents: 0,
                    },
                ];
                loop {
                    for pfd in &mut fds {
                        pfd.revents = 0;
                    }
                    // SAFETY: all 3 descriptors are owned by this closure for the loop lifetime.
                    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
                    if rc < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        let _ = irq_exit_tx.send(Err(anyhow!("pvg-irq poll failed: {err}")));
                        return;
                    }
                    if fds[0].revents & libc::POLLIN != 0
                        && drain_eventfd(irq_iosurface.as_fd()).unwrap_or(false)
                        && let Err(e) = kvm::spi(&vm_irq, SPI_IOSURFACE, true)
                            .and_then(|_| kvm::spi(&vm_irq, SPI_IOSURFACE, false))
                    {
                        let _ = irq_exit_tx.send(Err(e.context("injecting IOSurface SPI")));
                        return;
                    }
                    if fds[1].revents & libc::POLLIN != 0
                        && drain_eventfd(irq_gpu.as_fd()).unwrap_or(false)
                        && let Err(e) = kvm::spi(&vm_irq, SPI_PVG, true)
                            .and_then(|_| kvm::spi(&vm_irq, SPI_PVG, false))
                    {
                        let _ = irq_exit_tx.send(Err(e.context("injecting PVG SPI")));
                        return;
                    }
                    if fds[2].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                        let _ = irq_exit_tx.send(Err(anyhow!("vvv-pvg daemon disconnected")));
                        return;
                    }
                }
            })?;

        Ok(Self {
            stream,
            exit_tx,
            disconnected: false,
        })
    }

    fn report_disconnect(&mut self, err: anyhow::Error) {
        if !self.disconnected {
            self.disconnected = true;
            let _ = self.exit_tx.send(Err(err));
        }
    }
}

impl Suspendable for PvgBus {}

impl BusDevice for PvgBus {
    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::DirectMmio.into()
    }

    fn debug_label(&self) -> String {
        "apple-pvg-proxy".to_owned()
    }

    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        if self.disconnected || !matches!(data.len(), 4 | 8) {
            data.fill(0xff);
            return;
        }
        if let Err(e) = mmio_read(&self.stream, info.address, data) {
            data.fill(0xff);
            self.report_disconnect(anyhow!("vvv-pvg MMIO read {:#x} failed: {e}", info.address));
        }
    }

    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if self.disconnected || !matches!(data.len(), 4 | 8) {
            return;
        }
        if let Err(e) = mmio_write(&self.stream, info.address, data) {
            self.report_disconnect(anyhow!(
                "vvv-pvg MMIO write {:#x} failed: {e}",
                info.address
            ));
        }
    }
}

#[allow(dead_code)]
pub fn unsupported_direct_pvg() -> Result<()> {
    bail!("in-process PVG was extracted into vvv-pvg; pass --pvg-socket")
}
