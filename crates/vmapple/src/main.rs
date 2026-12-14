//! Standalone Apple machine using crosvm KVM, Ambrosia and optional Apple PVG.
mod apple_aes;
mod bdif;
mod block;
mod console;
mod input;
mod kvm;
#[cfg(any(vvv_pvg, test))]
mod lease;
mod net;
mod pci;
#[cfg(vvv_pvg)]
mod pvg;
mod rtc;
#[cfg(vvv_pvg)]
mod scanout;
mod sound;
mod swift_clock;
mod touch;
mod uart;

use anyhow::{Context, Result, bail, ensure};
use bdif::Drive;
use clap::Parser;
use hypervisor::kvm::{KvmVcpu, KvmVm};
use hypervisor::{IoOperation, IoParams, Vcpu, VcpuAArch64, VcpuExit, VcpuRegAArch64, Vm};
use kvm::{BUNDLE, CONFIG, FIRMWARE, RAM};
use std::sync::{Arc, Mutex, mpsc};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use vm_memory::{GuestAddress, GuestMemory};

#[derive(Parser)]
#[command(version, about = "Boot Ambrosia on ARM64 KVM with private disk images")]
struct Args {
    /// Ambrosia flat binary
    #[arg(long)]
    firmware: PathBuf,
    /// Ambrosia configuration bundle at RAM + 512 MiB
    #[arg(long)]
    bundle: Option<PathBuf>,
    /// Raw macOS disk
    #[arg(long)]
    disk: PathBuf,
    /// Raw or Virtualization.framework auxiliary storage
    #[arg(long)]
    aux: PathBuf,
    /// Pre-provisioned private disk and aux copies. Omit for a disposable boot.
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Decimal chip ID matching the installed system
    #[arg(long)]
    ecid: u64,
    /// Private directory for the display socket and timestamps
    #[cfg(vvv_pvg)]
    #[arg(long)]
    pvg: Option<PathBuf>,
    #[cfg(vvv_pvg)]
    #[arg(long)]
    shm: bool,
    /// Advertised 4K display refresh rate in Hz
    #[cfg(vvv_pvg)]
    #[arg(long, default_value_t = 144, value_parser = clap::value_parser!(u16).range(1..))]
    refresh: u16,
    /// Optional Unix socket for sending keystrokes to the guest serial console
    #[arg(long)]
    serial_input: Option<PathBuf>,
    /// Directory containing vvv-bridge input sockets
    #[arg(long)]
    input_dir: Option<PathBuf>,
    /// Optional private Ethernet socket provided by vvv-net
    #[arg(long)]
    net_socket: Option<PathBuf>,
    /// Private 48 kHz stereo PCM socket
    #[arg(long)]
    audio_socket: Option<PathBuf>,
    /// Inherited supervisor pipe. Signal only after disk import and VM setup.
    #[arg(long, hide = true, value_parser = clap::value_parser!(i32).range(3..))]
    ready_fd: Option<i32>,
    /// Apply the tested 1 GHz Swift clock conversion to the recognized runtime
    #[arg(long)]
    swift_clock: bool,
    /// Number of virtual CPUs
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=16))]
    cpus: u32,
    /// Guest RAM in GiB
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u64).range(3..=64))]
    memory_gib: u64,
    /// Stop on a serial boot milestone (requires serial=3 -v)
    #[arg(long, value_enum)]
    until: Option<uart::Milestone>,
}

fn load(mem: &GuestMemory, path: &Path, addr: u64, max: u64) -> Result<()> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = Vec::new();
    f.take(max + 1).read_to_end(&mut buf)?;
    ensure!(
        !buf.is_empty() && buf.len() as u64 <= max,
        "{} must contain 1..={max} bytes",
        path.display()
    );
    mem.write_all_at_addr(&buf, GuestAddress(addr))?;
    Ok(())
}

fn config(cpus: u32, ecid: u64, ram: u64, seed: [u8; 4]) -> [u8; 0x5a8] {
    let mut buf = [0u8; 0x5a8];
    for (offset, value) in [
        (0, 2u32),
        (4, cpus),
        (8, 1),
        (12, 1),
        (16, 32),
        (0x2c, 1),
        (0x30, 1),
        (0x580, 1),
    ] {
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for i in 0..cpus as usize {
        let offset = 0x100 + 4 * i;
        buf[offset..offset + 4].copy_from_slice(&(i as u32).to_le_bytes());
    }
    buf[0x18..0x20].copy_from_slice(&ecid.to_le_bytes());
    buf[0x20..0x28].copy_from_slice(&ram.to_le_bytes());
    buf[0x38..0x3c].copy_from_slice(&seed);
    for (offset, text) in [
        (0x500, "1234"),
        (0x520, "D/A"),
        (0x540, "VM0001"),
        (0x584, "Apple M1 (Virtual)"),
    ] {
        buf[offset..offset + text.len()].copy_from_slice(text.as_bytes());
    }
    buf
}

fn memory(args: &Args) -> Result<GuestMemory> {
    let size = args.memory_gib << 30;
    let mem = GuestMemory::new(&[
        (GuestAddress(FIRMWARE), 1 << 20),
        (GuestAddress(CONFIG), 1 << 16),
        (GuestAddress(RAM), size),
    ])?;
    load(&mem, &args.firmware, FIRMWARE, 1 << 20)?;
    if let Some(path) = &args.bundle {
        load(&mem, path, BUNDLE, 512 << 20)?;
    }
    let mut seed = [0; 4];
    File::open("/dev/urandom")?.read_exact(&mut seed)?;
    mem.write_all_at_addr(
        &config(args.cpus, args.ecid, size, seed),
        GuestAddress(CONFIG),
    )?;
    Ok(mem)
}

struct Devices<W> {
    gpio: [u8; 9],
    aes: apple_aes::Engine,
    rtc: rtc::Rtc,
    pci: pci::Pci,
    uart: uart::Uart<W>,
}

impl<W: Write> Devices<W> {
    fn access(&mut self, vm: &hypervisor::kvm::KvmVm, io: IoParams<'_>) -> Result<()> {
        let mem = vm.get_memory();
        match (io.address, io.operation) {
            // GICv2m MSI frame. Bit 31 in TYPER selects Apple's MSI layout.
            (0x1fff_0008, IoOperation::Read(bytes)) if bytes.len() == 4 => {
                bytes.copy_from_slice(&kvm::MSI_TYPER.to_le_bytes());
                Ok(())
            }
            (0x1fff_0fcc..=0x1fff_0fff, IoOperation::Read(bytes)) => {
                bytes.fill(0);
                Ok(())
            }
            (0x1fff_0040, IoOperation::Write(bytes)) => {
                kvm::signal_msi(vm, u32::from_le_bytes(bytes.try_into()?))
            }
            (addr @ uart::BASE..=uart::END, op) => {
                self.uart.access(addr - uart::BASE, op)?;
                self.uart.interrupt(vm)
            }
            (addr @ 0x3024_0000..=0x3024_0fff, op) => self.rtc.access(addr - 0x3024_0000, op),
            (addr @ 0x3000_0000..=0x3000_ffff, op) => {
                self.pci.bdif(false).access(mem, addr - 0x3000_0000, op)
            }
            (addr @ 0x3001_0000..=0x3001_ffff, op) => {
                self.pci.bdif(true).access(mem, addr - 0x3001_0000, op)
            }
            // PL061 inputs are pulled low. No power button events yet.
            (0x2006_0000..=0x2006_03ff, IoOperation::Read(bytes)) => {
                bytes.fill(0);
                Ok(())
            }
            (addr @ 0x2006_0400..=0x2006_0420, op) if addr % 4 == 0 => {
                let value = &mut self.gpio[((addr - 0x2006_0400) / 4) as usize];
                match op {
                    IoOperation::Read(bytes) => {
                        bytes.fill(0);
                        bytes[0] = *value;
                    }
                    IoOperation::Write(bytes) if !matches!(addr, 0x2006_0414..=0x2006_041c) => {
                        *value = bytes[0]
                    }
                    IoOperation::Write(_) => {}
                }
                Ok(())
            }
            (addr @ 0x3022_0000..=0x3022_3fff, op) => self.aes.access(vm, addr - 0x3022_0000, op),
            (0x3023_0000, IoOperation::Write(_)) => Ok(()),
            (0x3023_0000, IoOperation::Read(buf)) => {
                buf.fill(0);
                Ok(())
            }
            // Optional config request. Like the Ambrosia reference machine,
            // leave guest memory unchanged to indicate the value is unavailable.
            (0x004f_fff8, IoOperation::Write(_)) => Ok(()),
            (0x4000_0000..=0xffff_ffff, operation) => self.pci.access(
                vm,
                IoParams {
                    address: io.address,
                    operation,
                },
            ),
            (addr, op) => bail!("unimplemented MMIO {addr:#x} {op:?}"),
        }
    }
}

fn main() -> Result<std::process::ExitCode> {
    let args = Args::parse();
    let ready = args
        .ready_fd
        .map(|fd| {
            use std::os::fd::FromRawFd;
            // SAFETY: the supervisor transfers a dedicated, open pipe descriptor.
            // Validate it before opening any of the guest files or devices.
            ensure!(
                unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
                "invalid ready fd"
            );
            Ok::<_, anyhow::Error>(unsafe { File::from_raw_fd(fd) })
        })
        .transpose()?;
    let mut aux = Drive::aux(&args.aux)?;
    let mut disk = Drive::root(&args.disk)?;
    if let Some(dir) = &args.state_dir {
        aux = aux.private(&dir.join("aux"))?;
        disk = disk.private(&dir.join("disk"))?;
    }
    let devices = Devices {
        gpio: [0; 9],
        aes: apple_aes::Engine::default(),
        rtc: rtc::Rtc::default(),
        pci: pci::Pci::new(aux, disk),
        uart: uart::Uart::new(io::stdout()),
    };
    let vm = Arc::new(kvm::create_vm(memory(&args)?)?);
    vm.enable_hypercalls(kvm::CPU_ON, 1)?;
    vm.enable_hypercalls(kvm::CPU_ON64, 1)?;
    let mut cpus = (0..args.cpus)
        .map(|id| kvm::create_cpu(&vm, id as usize).map(Some))
        .collect::<Result<Vec<_>>>()?;
    let _gic = kvm::create_gic(&vm)?;
    #[cfg(vvv_pvg)]
    let pvg = if let Some(dir) = args.pvg.as_ref() {
        let gpu = pvg::Pvg::new(
            &vm,
            dir,
            args.refresh,
            args.input_dir.as_ref().map(|_| args.shm),
        )?;
        vm.get_memory()
            .write_all_at_addr(b"PVG1", GuestAddress(CONFIG + 0x5a4))?;
        Some(gpu)
    } else {
        None
    };
    let boot = cpus[0].take().unwrap();
    kvm::set_entry(&boot, FIRMWARE)?;
    let (tx, rx) = mpsc::channel();
    let machine = Arc::new(Machine {
        vm,
        #[cfg(vvv_pvg)]
        pvg,
        cpus: Mutex::new(cpus),
        devices: Mutex::new(devices),
        until: args.until,
        tx,
    });
    if let Some(socket) = args.serial_input {
        use std::os::unix::net::UnixListener;
        let listener = UnixListener::bind(socket)?;
        let board = machine.clone();
        std::thread::Builder::new()
            .name("uart-in".into())
            .spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut data = [0u8; 16];
                    while let Ok(n) = stream.read(&mut data) {
                        if n == 0 {
                            break;
                        }
                        if let Err(e) = board
                            .devices
                            .lock()
                            .unwrap()
                            .uart
                            .receive(&board.vm, &data[..n])
                        {
                            let _ = board.tx.send(Err(e));
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            })?;
    }
    if let Some(path) = args.input_dir {
        input::connect(&machine, &path)?;
        console::connect(&machine, &path.join("vdagent.sock"))?;
    }
    if let Some(path) = args.net_socket {
        net::connect(&machine, &path).context("connecting vvv-net Ethernet")?;
    }
    if let Some(path) = args.audio_socket {
        sound::connect(&machine, &path)?;
    }
    if args.swift_clock {
        swift_clock::start(machine.vm.get_memory().clone())?;
    }
    machine.spawn(0, boot)?;
    if let Some(mut pipe) = ready {
        pipe.write_all(b"1").context("notifying supervisor")?;
    }
    let exit = rx.recv()??;
    let devices = machine.devices.lock().unwrap();
    devices.pci.bdif(true).flush()?;
    devices.pci.bdif(false).flush()?;
    Ok(exit)
}

struct Machine {
    vm: Arc<KvmVm>,
    #[cfg(vvv_pvg)]
    pvg: Option<pvg::Pvg>,
    cpus: Mutex<Vec<Option<KvmVcpu>>>,
    devices: Mutex<Devices<io::Stdout>>,
    until: Option<uart::Milestone>,
    tx: mpsc::Sender<Result<std::process::ExitCode>>,
}

impl Machine {
    fn spawn(self: &Arc<Self>, id: usize, cpu: KvmVcpu) -> Result<()> {
        let m = self.clone();
        std::thread::Builder::new()
            .name(format!("vcpu{id}"))
            .stack_size(16 << 20)
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| m.run(id, &cpu)))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("vCPU panic")));
                let _ = m.tx.send(result.with_context(|| format!("vCPU{id}")));
            })?;
        Ok(())
    }

    fn hypercall(self: &Arc<Self>, cpu: &KvmVcpu) -> Result<()> {
        use VcpuRegAArch64::X;
        let function = cpu.get_one_reg(X(0))? & 0xffff_ffff;
        let mut code = -1i64;
        if matches!(function, kvm::CPU_ON | kvm::CPU_ON64) {
            let mask = if function == kvm::CPU_ON {
                0xffff_ffff
            } else {
                u64::MAX
            };
            let target = (cpu.get_one_reg(X(1))? & mask) as usize;
            let entry = cpu.get_one_reg(X(2))? & mask;
            let context = cpu.get_one_reg(X(3))? & mask;
            let mut cpus = self.cpus.lock().unwrap();
            code = match cpus.get_mut(target) {
                None => -2,
                Some(None) => -4,
                Some(slot) => {
                    let secondary = slot.take().unwrap();
                    kvm::start_secondary(cpu, &secondary, entry, context)?;
                    self.spawn(target, secondary)?;
                    eprintln!("CPU_ON vCPU{target}");
                    0
                }
            };
        }
        cpu.set_one_reg(X(0), code as u64)?;
        Ok(())
    }

    fn run(self: &Arc<Self>, id: usize, cpu: &KvmVcpu) -> Result<std::process::ExitCode> {
        loop {
            match cpu.run() {
                Err(e) if e.errno() == libc::EINTR => continue,
                Err(e) => return Err(e).context("KVM_RUN"),
                Ok(VcpuExit::Mmio) => {
                    let mut reached = false;
                    let mut result = Ok(());
                    cpu.handle_mmio(&mut |io| {
                        #[cfg(vvv_pvg)]
                        if let Some(gpu) = &self.pvg {
                            if (0x3020_0000..0x3022_0000).contains(&io.address) {
                                result = gpu.access(io);
                                return Ok(());
                            }
                        }
                        let mut devices = self.devices.lock().unwrap();
                        result = devices.access(&self.vm, io);
                        reached = self.until.is_some() && self.until == devices.uart.milestone;
                        Ok(())
                    })?;
                    result.with_context(|| {
                        format!(
                            "vCPU{id} PC {:#x}",
                            cpu.get_one_reg(VcpuRegAArch64::Pc).unwrap_or_default()
                        )
                    })?;
                    if reached {
                        return Ok(std::process::ExitCode::SUCCESS);
                    }
                }
                Ok(VcpuExit::Hypercall) => self.hypercall(cpu)?,
                // Same reset status as crosvm. The supervisor keeps streamers alive.
                Ok(VcpuExit::SystemEventReset) => return Ok(std::process::ExitCode::from(32)),
                Ok(VcpuExit::SystemEventShutdown | VcpuExit::Shutdown(Ok(()))) => {
                    ensure!(
                        self.until.is_none(),
                        "guest shut down before the requested milestone"
                    );
                    return Ok(std::process::ExitCode::SUCCESS);
                }
                Ok(exit) => bail!("unexpected exit {exit:?}"),
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn firmware_exposes_all_cpu_ids() {
        let buf = config(16, 42, 8 << 30, [0; 4]);
        assert_eq!(buf[4], 16);
        for (index, entry) in buf[0x100..0x140].as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(*entry, (index as u32).to_le_bytes());
        }
    }

    #[test]
    fn firmware_config_is_single_cpu_without_pvg() {
        let ecid = 0x1200_3456_7890_1234;
        let buf = config(1, ecid, 8 << 30, [1, 2, 3, 4]);
        assert_eq!(&buf[4..8], &1u32.to_le_bytes());
        assert_eq!(&buf[0x18..0x20], &ecid.to_le_bytes());
        assert_eq!(&buf[0x20..0x28], &(8u64 << 30).to_le_bytes());
        assert_eq!(&buf[0x38..0x3c], &[1, 2, 3, 4]);
        assert_eq!(&buf[0x540..0x547], b"VM0001\0");
        assert_eq!(&buf[0x5a4..], &[0; 4]);
    }
}
