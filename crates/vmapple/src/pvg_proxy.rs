//! Pure-Rust `crosvm` `BusDevice` proxy forwarding Apple PVG and `IOSurface` MMIO accesses
//! (`0x3020_0000..0x3022_0000`), guest RAM `memfd`, and VGICv3 SPI notifications (`0x10`, `0x11`)
//! over `pvg.sock` to the standalone `vvv-pvg` daemon.
use crate::kvm;
use anyhow::{Context, Result, anyhow, bail, ensure};
use base::{AsRawDescriptor, Event};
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
    MmioShm, PvgInit, SPI_IOSURFACE, SPI_PVG, is_noop_mmio_write, is_posted_mmio_write, send_init,
};

pub struct PvgBus {
    mmio: Arc<MmioShm>,
    _irq_iosurface: Event,
    _irq_gpu: Event,
    exit_tx: mpsc::Sender<Result<ExitCode>>,
    disconnected: bool,
}

impl Drop for PvgBus {
    fn drop(&mut self) {
        self.mmio.close();
    }
}

impl PvgBus {
    pub fn connect(
        vm: &Arc<KvmVm>,
        socket_path: &Path,
        args: &crate::Args,
        exit_tx: mpsc::Sender<Result<ExitCode>>,
    ) -> Result<(Self, Option<UnixStream>)> {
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

        let irq_iosurface = Event::new().context("creating IOSurface irq eventfd")?;
        let irq_gpu = Event::new().context("creating PVG irq eventfd")?;
        vm.register_irqfd(SPI_IOSURFACE, &irq_iosurface, None)
            .context("registering IOSurface KVM_IRQFD")?;
        vm.register_irqfd(SPI_PVG, &irq_gpu, None)
            .context("registering PVG KVM_IRQFD")?;
        let work_dir = &args.pvg;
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
            refresh_hz: args.refresh,
            bridged: args.input_dir.is_some(),
            shm: args.shm,
            video: args.videotoolbox,
            touchscreen: args.touchscreen,
            work_dir: canonical_dir,
        };
        let (mmio_shm, mmio_shm_fd) = MmioShm::create().context("creating PVG MMIO shm page")?;
        let mmio = Arc::new(mmio_shm);
        // SAFETY: `irq_iosurface` and `irq_gpu` are live `Event` (eventfd) descriptors
        // kept alive inside `PvgBus` for the lifetime of the VM.
        let (iosurface_fd, gpu_fd) = unsafe {
            (
                BorrowedFd::borrow_raw(irq_iosurface.as_raw_descriptor()),
                BorrowedFd::borrow_raw(irq_gpu.as_raw_descriptor()),
            )
        };
        let video_ready = send_init(
            &stream,
            &init,
            ram_fd.as_fd(),
            iosurface_fd,
            gpu_fd,
            mmio_shm_fd.as_fd(),
        )
        .context("initializing standalone vvv-pvg daemon")?;
        if init.video && !video_ready {
            eprintln!("vvv-pvg lacks VideoToolbox support, continuing with graphics only");
        }

        let watch_stream = stream.try_clone().context("cloning pvg.sock handle")?;
        let watch_mmio = mmio.clone();
        let watch_exit_tx = exit_tx.clone();
        thread::Builder::new()
            .name("pvg-watch".into())
            .spawn(move || {
                let mut pfd = libc::pollfd {
                    fd: watch_stream.as_raw_fd(),
                    events: 0,
                    revents: 0,
                };
                loop {
                    pfd.revents = 0;
                    // SAFETY: `pfd` points to a single valid `pollfd` owned by this closure.
                    let rc = unsafe { libc::poll(&raw mut pfd, 1, -1) };
                    if rc < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        watch_mmio.close();
                        let _ = watch_exit_tx.send(Err(anyhow!("pvg-watch poll failed: {err}")));
                        return;
                    }
                    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                        watch_mmio.close();
                        let _ = watch_exit_tx.send(Err(anyhow!("vvv-pvg daemon disconnected")));
                        return;
                    }
                }
            })?;

        let bus = Self {
            mmio,
            _irq_iosurface: irq_iosurface,
            _irq_gpu: irq_gpu,
            exit_tx,
            disconnected: false,
        };
        Ok((bus, video_ready.then_some(stream)))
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
        if let Err(e) = self.mmio.mmio_read(info.address, data) {
            data.fill(0xff);
            self.report_disconnect(anyhow!("vvv-pvg MMIO read {:#x} failed: {e}", info.address));
        }
    }

    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if self.disconnected || !matches!(data.len(), 4 | 8) {
            return;
        }
        if is_noop_mmio_write(info.address) {
            return;
        }
        let res = if is_posted_mmio_write(info.address) {
            self.mmio.write_posted(info.address, data)
        } else {
            self.mmio.mmio_write(info.address, data)
        };
        if let Err(e) = res {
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
