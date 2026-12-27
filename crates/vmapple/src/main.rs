//! `crosvm-vmapple`: Apple VirtualMac2,1 / Ambrosia frontend built on crosvm's `Bus`, `PciRoot`,
//! `VirtioPciDevice`, `VhostUserFrontend`, and `virtio::input` stack, plus Apple PVG graphics.
mod apple_aes;
mod apple_blk;
mod apple_pci;
mod bdif;
mod irqchip;
mod kvm;
mod pci_bus;
mod pvg_proxy;
mod rtc;
mod swift_clock;
mod uart;
mod usb_hid;
mod virtual_trackpad;

use anyhow::{Context, Result, bail, ensure};
use base::Tube;
use bdif::Drive;
use clap::Parser;
use devices::{Bus, BusAccessInfo, BusDevice, BusType, IrqChip, Suspendable, virtio::DeviceType};
use hypervisor::kvm::{KvmVcpu, KvmVm};
use hypervisor::{IoOperation, IoParams, Vcpu, VcpuAArch64, VcpuExit, VcpuRegAArch64, Vm};
use irqchip::{GICV2M_BASE, GICV2M_SIZE, GicV2mFrame, GicV2mIrqChip, spawn_control_server};
use kvm::{BUNDLE, CONFIG, FIRMWARE, RAM};
use pci_bus::{PciTopologyBuilder, create_system_allocator};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, mpsc},
};
use sync::Mutex as CrosvmMutex;
use vm_control::{DeviceId, PlatformDeviceId};
use vm_memory::{GuestAddress, GuestMemory};
use vvv_pvg_proto::{PVG_MMIO_BASE, PVG_MMIO_SIZE};

#[derive(Parser)]
#[command(
    version,
    about = "Boot Ambrosia on ARM64 KVM with crosvm virtio devices and Apple PVG"
)]
struct Args {
    /// Prepared VMApple guest directory (created by `tools/vmapple/prepare`).
    #[arg(long, conflicts_with_all = ["firmware", "bundle", "disk", "aux", "ecid"])]
    guest_dir: Option<PathBuf>,
    /// Ambrosia flat binary (disposable read-only mode)
    #[arg(long, required_unless_present = "guest_dir")]
    firmware: Option<PathBuf>,
    /// Ambrosia configuration bundle at RAM + 512 MiB
    #[arg(long)]
    bundle: Option<PathBuf>,
    /// Raw macOS disk (disposable read-only mode)
    #[arg(long, required_unless_present = "guest_dir")]
    disk: Option<PathBuf>,
    /// Raw or Virtualization.framework auxiliary storage (disposable read-only mode)
    #[arg(long, required_unless_present = "guest_dir")]
    aux: Option<PathBuf>,
    /// Decimal chip ID matching the installed system (disposable read-only mode)
    #[arg(long, required_unless_present = "guest_dir")]
    ecid: Option<u64>,
    /// Unix socket bound by standalone `vvv-pvg` daemon (`pvg.sock`)
    #[arg(long)]
    pvg_socket: Option<PathBuf>,
    /// Private boot directory for `display.sock` and `frames.log`
    #[arg(long, default_value = ".")]
    pvg: PathBuf,
    // Accepted from the common launcher. PVG always uses bridge v2 leases.
    #[arg(long, hide = true)]
    shm: bool,
    /// Advertised 4K display refresh rate in Hz
    #[arg(long, default_value_t = 144, value_parser = clap::value_parser!(u16).range(1..))]
    refresh: u16,
    /// Optional Unix socket for sending keystrokes to the guest serial console
    #[arg(long)]
    serial_input: Option<PathBuf>,
    /// Directory containing vvv-bridge virtio-input sockets
    #[arg(long)]
    input_dir: Option<PathBuf>,
    /// Attach an experimental USB multitouch screen to the bridge's touch.sock
    #[arg(
        long, env = "VVV_VMAPPLE_TOUCH",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    touchscreen: bool,
    /// Attach an experimental indirect multitouch device on trackpad.sock
    #[arg(
        long, env = "VVV_VMAPPLE_TRACKPAD",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    trackpad: bool,
    /// vhost-user-net socket provided by vvv-net
    #[arg(long)]
    vhost_user_net: Option<PathBuf>,
    /// vhost-user-snd socket provided by vvv-bridge
    #[arg(long)]
    vhost_user_snd: Option<PathBuf>,
    /// vhost-user-console socket provided by `crosvm device console`
    #[arg(long)]
    vhost_user_console: Option<PathBuf>,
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
    /// Request transparent huge pages for guest RAM.
    #[arg(long)]
    hugepages: bool,
    /// Stop on a serial boot milestone (requires serial=3 -v)
    #[arg(long, value_enum)]
    until: Option<uart::Milestone>,
}

fn read_boot_file(path: &Path, max: u64) -> Result<Vec<u8>> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = Vec::new();
    f.take(max + 1).read_to_end(&mut buf)?;
    ensure!(
        !buf.is_empty() && buf.len() as u64 <= max,
        "{} must contain 1..={max} bytes",
        path.display()
    );
    Ok(buf)
}

// Check the actual Ambrosia boot arguments, including for direct --bundle boots.
fn check_clock_mode(bundle: &[u8], swift_clock: bool) -> Result<()> {
    const MACH24: &[u8] = b"vvv_mach24=1";
    ensure!(
        !swift_clock || !bundle.windows(MACH24.len()).any(|w| w == MACH24),
        "--swift-clock requires a 1 GHz Mach clock"
    );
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

struct ResolvedBoot {
    firmware: PathBuf,
    bundle: Option<PathBuf>,
    ecid: u64,
    swift_clock: bool,
    disk: Arc<Drive>,
    aux: Arc<Drive>,
}

fn parse_guest_manifest(dir: &Path) -> Result<(u64, bool)> {
    let manifest_path = dir.join("guest.json");
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let meta: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing {}", manifest_path.display()))?;
    let ecid = meta
        .get("ecid")
        .and_then(serde_json::Value::as_u64)
        .context("guest.json missing u64 `ecid`")?;
    let swift_clock = meta
        .get("swift_clock")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Ok((ecid, swift_clock))
}

fn resolve_boot(args: &Args) -> Result<ResolvedBoot> {
    if let Some(dir) = &args.guest_dir {
        let (ecid, manifest_clock) = parse_guest_manifest(dir)?;
        let disk = Arc::new(Drive::root_private(&dir.join("disk"))?);
        let aux = Arc::new(Drive::aux_private(&dir.join("aux"))?);
        Ok(ResolvedBoot {
            firmware: dir.join("ambrosia.bin"),
            bundle: Some(dir.join("config.cpio")),
            ecid,
            swift_clock: args.swift_clock || manifest_clock,
            disk,
            aux,
        })
    } else {
        let disk = Arc::new(Drive::root(
            args.disk.as_deref().context("missing --disk")?,
        )?);
        let aux = Arc::new(Drive::aux(args.aux.as_deref().context("missing --aux")?)?);
        Ok(ResolvedBoot {
            firmware: args.firmware.clone().context("missing --firmware")?,
            bundle: args.bundle.clone(),
            ecid: args.ecid.context("missing --ecid")?,
            swift_clock: args.swift_clock,
            disk,
            aux,
        })
    }
}

const FIRMWARE_SIZE: u64 = 1 << 20;
const CONFIG_SIZE: u64 = 1 << 16;
const THP_SIZE: u64 = 2 << 20;

fn guest_memory(size: u64, hugepages: bool) -> Result<GuestMemory> {
    use base::linux::{MemfdSeals, SharedMemoryLinux};
    use base::{AsRawDescriptor, SharedMemory};
    use vm_memory::{FileBackedMappingParameters, MemoryRegionOptions};

    if !hugepages {
        return Ok(GuestMemory::new(&[
            (GuestAddress(FIRMWARE), FIRMWARE_SIZE),
            (GuestAddress(CONFIG), CONFIG_SIZE),
            (GuestAddress(RAM), size),
        ])?);
    }

    // GuestMemory::new packs RAM at 0x110000. Leave a hole in the memfd
    // so the RAM offset matches the 2 MiB alignment of its guest address.
    let ram_offset = (FIRMWARE_SIZE + CONFIG_SIZE).next_multiple_of(THP_SIZE);
    let mut shm = SharedMemory::new("crosvm_guest", ram_offset + size)?;
    // Preserve crosvm's size seals before sharing the descriptor with devices.
    let mut seals = MemfdSeals::new();
    seals.set_shrink_seal();
    seals.set_grow_seal();
    seals.set_seal_seal();
    shm.add_seals(seals)?;
    // File-backed regions let us specify both the memfd offset and the
    // host address alignment. Reopen our own memfd while it is still live.
    let region = |address, size, offset, alignment| {
        let options =
            MemoryRegionOptions::new()
                .align(alignment)
                .file_backed(FileBackedMappingParameters {
                    path: format!("/dev/fd/{}", shm.as_raw_descriptor()).into(),
                    address,
                    size,
                    offset,
                    writable: true,
                    sync: false,
                    align: false,
                    ram: true,
                });
        (GuestAddress(address), size, options)
    };
    let mem = GuestMemory::new_with_options(&[
        region(FIRMWARE, FIRMWARE_SIZE, 0, 0),
        region(CONFIG, CONFIG_SIZE, FIRMWARE_SIZE, 0),
        region(RAM, size, ram_offset, THP_SIZE),
    ])?;
    let (ram, _, _) = mem.find_region(GuestAddress(RAM))?;
    if let Err(err) = ram.use_hugepages() {
        eprintln!("VMApple: failed to request transparent huge pages for RAM: {err}");
    }
    Ok(mem)
}

fn memory(args: &Args, boot: &ResolvedBoot) -> Result<GuestMemory> {
    let size = args.memory_gib << 30;
    let mem = guest_memory(size, args.hugepages)?;
    mem.write_all_at_addr(
        &read_boot_file(&boot.firmware, FIRMWARE_SIZE)?,
        GuestAddress(FIRMWARE),
    )?;
    if let Some(path) = &boot.bundle {
        let bundle = read_boot_file(path, 512 << 20)?;
        check_clock_mode(&bundle, boot.swift_clock)?;
        mem.write_all_at_addr(&bundle, GuestAddress(BUNDLE))?;
    }
    let mut seed = [0; 4];
    File::open("/dev/urandom")?.read_exact(&mut seed)?;
    mem.write_all_at_addr(
        &config(args.cpus, boot.ecid, size, seed),
        GuestAddress(CONFIG),
    )?;
    Ok(mem)
}

// --- Platform MMIO BusDevice wrappers (independently lock-sharded on `devices::Bus`) ---

struct UartBus<W> {
    uart: uart::Uart<W>,
    vm: Arc<KvmVm>,
    until: Option<uart::Milestone>,
    exit_tx: mpsc::Sender<Result<std::process::ExitCode>>,
    notified_milestone: bool,
}

impl<W: Send> Suspendable for UartBus<W> {}

impl<W: Write + Send> BusDevice for UartBus<W> {
    fn debug_label(&self) -> String {
        "pl011".into()
    }

    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::Serial.into()
    }

    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        if let Err(e) = self
            .uart
            .access(info.offset, IoOperation::Read(data))
            .and_then(|()| self.uart.interrupt(&self.vm))
        {
            eprintln!("pl011 read error: {e:#}");
        }
    }

    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if let Err(e) = self
            .uart
            .access(info.offset, IoOperation::Write(data))
            .and_then(|()| self.uart.interrupt(&self.vm))
        {
            eprintln!("pl011 write error: {e:#}");
            return;
        }
        if !self.notified_milestone && self.until.is_some() && self.until == self.uart.milestone {
            self.notified_milestone = true;
            let _ = self.exit_tx.send(Ok(std::process::ExitCode::SUCCESS));
        }
    }
}

struct RtcBus(rtc::Rtc);
impl Suspendable for RtcBus {}
impl BusDevice for RtcBus {
    fn debug_label(&self) -> String {
        "avp-rtc".into()
    }
    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::Pl030.into()
    }
    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        if let Err(e) = self.0.access(info.offset, IoOperation::Read(data)) {
            eprintln!("avp-rtc read error: {e:#}");
        }
    }
    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if let Err(e) = self.0.access(info.offset, IoOperation::Write(data)) {
            eprintln!("avp-rtc write error: {e:#}");
        }
    }
}

struct BdifBus {
    drive: Arc<Drive>,
    mem: GuestMemory,
}
impl Suspendable for BdifBus {}
impl BusDevice for BdifBus {
    fn debug_label(&self) -> String {
        "apple-bdif".into()
    }
    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::Pflash.into()
    }
    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        if let Err(e) = self
            .drive
            .access(&self.mem, info.offset, IoOperation::Read(data))
        {
            eprintln!("bdif read error: {e:#}");
        }
    }
    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if let Err(e) = self
            .drive
            .access(&self.mem, info.offset, IoOperation::Write(data))
        {
            eprintln!("bdif write error: {e:#}");
        }
    }
}

struct AesBus {
    engine: apple_aes::Engine,
    vm: Arc<KvmVm>,
}
impl Suspendable for AesBus {}
impl BusDevice for AesBus {
    fn debug_label(&self) -> String {
        "s8000-aes".into()
    }
    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::DirectMmio.into()
    }
    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        if info.offset >= 0x1_0000 {
            data.fill(0);
            return;
        }
        if let Err(e) = self
            .engine
            .access(&self.vm, info.offset, IoOperation::Read(data))
        {
            eprintln!("s8000-aes read error: {e:#}");
        }
    }
    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if info.offset >= 0x1_0000 {
            return;
        }
        if let Err(e) = self
            .engine
            .access(&self.vm, info.offset, IoOperation::Write(data))
        {
            eprintln!("s8000-aes write error: {e:#}");
        }
    }
}

#[derive(Default)]
struct Pl061Gpio([u8; 9]);
impl Suspendable for Pl061Gpio {}
impl BusDevice for Pl061Gpio {
    fn debug_label(&self) -> String {
        "pl061-gpio".into()
    }
    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::DirectMmio.into()
    }
    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        data.fill(0);
        if (0x400..=0x420).contains(&info.offset)
            && info.offset.is_multiple_of(4)
            && !data.is_empty()
        {
            data[0] = self.0[((info.offset - 0x400) / 4) as usize];
        }
    }
    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if (0x400..=0x420).contains(&info.offset)
            && info.offset.is_multiple_of(4)
            && !matches!(info.offset, 0x414..=0x41c)
            && !data.is_empty()
        {
            self.0[((info.offset - 0x400) / 4) as usize] = data[0];
        }
    }
}

const PVPANIC_BASE: u64 = 0x2007_0000;
const PVPANIC_SIZE: u64 = 0x1000;
const PVPANIC_PANICKED: u8 = 1 << 0;

struct PvPanic;
impl Suspendable for PvPanic {}
impl BusDevice for PvPanic {
    fn debug_label(&self) -> String {
        "pvpanic".into()
    }
    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::DirectMmio.into()
    }
    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        data.fill(0);
        if info.offset == 0 && !data.is_empty() {
            data[0] = PVPANIC_PANICKED;
        }
    }
    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if info.offset == 0 && !data.is_empty() && data[0] != 0 {
            eprintln!("pvpanic: guest reported panic (events={:#x})", data[0]);
        }
    }
}

struct ConfigQueryStub;
impl Suspendable for ConfigQueryStub {}
impl BusDevice for ConfigQueryStub {
    fn debug_label(&self) -> String {
        "ambrosia-cfg-query".into()
    }
    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::FwCfg.into()
    }
}

fn check_devices(args: &Args, virtual_trackpad: bool) -> Result<()> {
    // Clap's "requires" also triggers for explicit environment overrides of 0.
    ensure!(
        !args.touchscreen || args.input_dir.is_some(),
        "--touchscreen requires --input-dir"
    );
    ensure!(
        !args.trackpad || args.input_dir.is_some(),
        "--trackpad requires --input-dir"
    );
    ensure!(
        !virtual_trackpad || args.input_dir.is_some(),
        "VVV_VMAPPLE_VIRTUAL_TRACKPAD requires --input-dir"
    );
    ensure!(
        !(args.trackpad && virtual_trackpad),
        "select only one of --trackpad (USB) and VVV_VMAPPLE_VIRTUAL_TRACKPAD"
    );
    Ok(())
}

fn main() -> Result<std::process::ExitCode> {
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.get(1).map(String::as_str) == Some("device")
        && raw_args.get(2).map(String::as_str) == Some("console")
    {
        use argh::FromArgs;
        let tail: Vec<&str> = raw_args[3..].iter().map(String::as_str).collect();
        let opts = device_virtio_console::vhost_user::Options::from_args(
            &["crosvm-vmapple", "device", "console"],
            &tail,
        )
        .map_err(|early| anyhow::anyhow!("{}", early.output))?;
        device_virtio_console::vhost_user::run_console_device(opts)?;
        return Ok(std::process::ExitCode::SUCCESS);
    }

    let args = Args::parse();
    let virtual_trackpad = std::env::var_os("VVV_VMAPPLE_VIRTUAL_TRACKPAD").as_deref()
        == Some(std::ffi::OsStr::new("1"));
    check_devices(&args, virtual_trackpad)?;
    let ready = args
        .ready_fd
        .map(|fd| {
            use std::os::fd::FromRawFd;
            // SAFETY: the supervisor transfers a dedicated, open pipe descriptor.
            ensure!(
                unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
                "invalid ready fd"
            );
            Ok::<_, anyhow::Error>(unsafe { File::from_raw_fd(fd) })
        })
        .transpose()?;

    let resolved = resolve_boot(&args)?;
    let aux = resolved.aux.clone();
    let disk = resolved.disk.clone();

    let vm = Arc::new(kvm::create_vm(memory(&args, &resolved)?)?);
    vm.enable_hypercalls(kvm::CPU_OFF, 1)?;
    vm.enable_hypercalls(kvm::CPU_ON, 1)?;
    vm.enable_hypercalls(kvm::CPU_ON64, 1)?;
    let mut cpus = (0..args.cpus)
        .map(|id| kvm::create_cpu(&vm, id as usize).map(|c| Some(Arc::new(c))))
        .collect::<Result<Vec<_>>>()?;

    let irq_chip = Arc::new(GicV2mIrqChip::new(vm.clone(), args.cpus as usize)?);
    for (id, vcpu) in cpus.iter().enumerate() {
        irq_chip.add_vcpu(id, vcpu.as_ref().unwrap().clone())?;
    }

    let (tx, rx) = mpsc::channel();
    let (vm_evt_wrtube, vm_evt_rdtube) =
        Tube::directional_pair().context("create vm event tube")?;

    let mmio_bus = Arc::new(Bus::new(BusType::Mmio));
    let io_bus = Arc::new(Bus::new(BusType::Io));

    let gb10_split =
        args.pvg_socket.is_some() && vvv_pvg_proto::gb10::saved_split(&args.pvg, args.cpus);
    if let Some(pvg_sock) = args.pvg_socket.as_ref() {
        let proxy = pvg_proxy::PvgBus::connect(&vm, pvg_sock, &args, gb10_split, tx.clone())?;
        mmio_bus.insert(
            Arc::new(CrosvmMutex::new(proxy)),
            PVG_MMIO_BASE,
            PVG_MMIO_SIZE,
        )?;
        vm.get_memory()
            .write_all_at_addr(b"PVG1", GuestAddress(CONFIG + 0x5a4))?;
    }

    let uart_dev = Arc::new(CrosvmMutex::new(UartBus {
        uart: uart::Uart::new(io::stdout()),
        vm: vm.clone(),
        until: args.until,
        exit_tx: tx.clone(),
        notified_milestone: false,
    }));
    mmio_bus.insert(Arc::new(CrosvmMutex::new(ConfigQueryStub)), 0x004f_fff8, 8)?;
    mmio_bus.insert(
        Arc::new(CrosvmMutex::new(GicV2mFrame::new(vm.clone()))),
        GICV2M_BASE,
        GICV2M_SIZE,
    )?;
    mmio_bus.insert(uart_dev.clone(), uart::BASE, uart::SIZE)?;
    mmio_bus.insert(
        Arc::new(CrosvmMutex::new(Pl061Gpio::default())),
        0x2006_0000,
        0x1000,
    )?;
    mmio_bus.insert(
        Arc::new(CrosvmMutex::new(PvPanic)),
        PVPANIC_BASE,
        PVPANIC_SIZE,
    )?;
    mmio_bus.insert(
        Arc::new(CrosvmMutex::new(BdifBus {
            drive: disk.clone(),
            mem: vm.get_memory().clone(),
        })),
        0x3000_0000,
        0x1_0000,
    )?;
    mmio_bus.insert(
        Arc::new(CrosvmMutex::new(BdifBus {
            drive: aux.clone(),
            mem: vm.get_memory().clone(),
        })),
        0x3001_0000,
        0x1_0000,
    )?;
    mmio_bus.insert(
        Arc::new(CrosvmMutex::new(AesBus {
            engine: apple_aes::Engine::default(),
            vm: vm.clone(),
        })),
        0x3022_0000,
        0x2_0000,
    )?;
    mmio_bus.insert(
        Arc::new(CrosvmMutex::new(RtcBus(rtc::Rtc::default()))),
        0x3024_0000,
        0x1000,
    )?;

    let mut sys_allocator = create_system_allocator()?;
    let mut pci_builder = PciTopologyBuilder::new(vm.get_memory().clone(), vm_evt_wrtube);
    // Keep BDF 00:02.0 (aux) and 00:03.0 (root) stable across reboots.
    pci_builder.add_apple_block(aux.clone(), 2, 2)?;
    pci_builder.add_apple_block(disk.clone(), 1, 3)?;

    if let Some(net_sock) = &args.vhost_user_net {
        pci_builder.add_vhost_user(DeviceType::Net, net_sock, Some(1024))?;
    } else {
        pci_builder.add_offline_net()?;
    }
    if let Some(snd_sock) = &args.vhost_user_snd {
        pci_builder.add_vhost_user(DeviceType::Sound, snd_sock, Some(256))?;
    }
    if let Some(console_sock) = &args.vhost_user_console {
        pci_builder.add_vhost_user(DeviceType::Console, console_sock, Some(256))?;
    }
    if let Some(input_dir) = &args.input_dir {
        pci_builder.add_inputs(input_dir, args.touchscreen, args.trackpad)?;
        if virtual_trackpad {
            pci_builder.add_virtual_trackpad(input_dir)?;
        }
    }

    let (irq_tubes, memory_tubes, device_tubes) =
        pci_builder.install(&vm, &irq_chip, &mmio_bus, &io_bus, &mut sys_allocator)?;

    let _control = spawn_control_server(
        vm.clone(),
        irq_chip.clone(),
        Arc::new(StdMutex::new(sys_allocator)),
        vm_evt_rdtube,
        irq_tubes,
        memory_tubes,
        device_tubes,
        tx.clone(),
    )?;

    let boot = cpus[0].take().unwrap();
    kvm::set_entry(&boot, FIRMWARE)?;
    let machine = Arc::new(Machine {
        mmio_bus,
        gb10_split,
        cpus: StdMutex::new(cpus),
        until: args.until,
        tx,
        unmapped_mmio_logs: std::sync::atomic::AtomicUsize::new(0),
    });

    if let Some(socket) = args.serial_input {
        let listener = vvv_pvg_proto::bind_unix(&socket)?;
        let uart_in = uart_dev;
        let vm_in = vm.clone();
        let err_tx = machine.tx.clone();
        std::thread::Builder::new()
            .name("uart-in".into())
            .spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut data = [0u8; 16];
                    while let Ok(n) = stream.read(&mut data) {
                        if n == 0 {
                            break;
                        }
                        if let Err(e) = uart_in.lock().uart.receive(&vm_in, &data[..n]) {
                            let _ = err_tx.send(Err(e));
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            })?;
    }

    if resolved.swift_clock {
        swift_clock::start(vm.get_memory().clone())?;
    }

    machine.spawn(0, boot)?;
    if let Some(mut pipe) = ready {
        pipe.write_all(b"1").context("notifying supervisor")?;
    }
    let exit = rx.recv()??;
    aux.flush()?;
    disk.flush()?;
    Ok(exit)
}

const MAX_UNMAPPED_MMIO_LOGS: usize = 32;

struct Machine {
    mmio_bus: Arc<Bus>,
    gb10_split: bool,
    cpus: StdMutex<Vec<Option<Arc<KvmVcpu>>>>,
    until: Option<uart::Milestone>,
    tx: mpsc::Sender<Result<std::process::ExitCode>>,
    unmapped_mmio_logs: std::sync::atomic::AtomicUsize,
}

enum VcpuOutcome {
    VmExit(std::process::ExitCode),
    PoweredOff,
}

impl Machine {
    fn spawn(self: &Arc<Self>, id: usize, cpu: Arc<KvmVcpu>) -> Result<()> {
        let m = self.clone();
        std::thread::Builder::new()
            .name(format!("vcpu{id}"))
            .stack_size(16 << 20)
            .spawn(move || {
                // CPU_ON spawns each secondary from a running vCPU, so it
                // inherits this mask. Keep the VMM's I/O threads unrestricted.
                if id == 0 && m.gb10_split {
                    vvv_pvg_proto::gb10::Pool::Vcpu.bind_current();
                }
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| m.run(id, cpu)))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("vCPU panic")));
                match result {
                    Ok(VcpuOutcome::PoweredOff) => {}
                    Ok(VcpuOutcome::VmExit(code)) => {
                        let _ = m.tx.send(Ok(code));
                    }
                    Err(e) => {
                        let _ = m.tx.send(Err(e).with_context(|| format!("vCPU{id}")));
                    }
                }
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

    fn run(self: &Arc<Self>, id: usize, cpu: Arc<KvmVcpu>) -> Result<VcpuOutcome> {
        loop {
            match cpu.run() {
                Err(e) if e.errno() == libc::EINTR => continue,
                Err(e) => return Err(e).context("KVM_RUN"),
                Ok(VcpuExit::Mmio) => {
                    let mut unmapped = None;
                    cpu.handle_mmio(&mut |IoParams { address, operation }| {
                        match operation {
                            IoOperation::Read(data) => {
                                if !self.mmio_bus.read(address, data) {
                                    data.fill(0);
                                    unmapped = Some((false, address, data.len()));
                                }
                            }
                            IoOperation::Write(data) => {
                                if !self.mmio_bus.write(address, data) {
                                    unmapped = Some((true, address, data.len()));
                                }
                            }
                        }
                        Ok(())
                    })?;
                    if let Some((is_write, address, len)) = unmapped {
                        let prev = self
                            .unmapped_mmio_logs
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if prev < MAX_UNMAPPED_MMIO_LOGS {
                            let pc = cpu.get_one_reg(VcpuRegAArch64::Pc).unwrap_or_default();
                            let op = if is_write { "write" } else { "read" };
                            let suffix = if prev + 1 == MAX_UNMAPPED_MMIO_LOGS {
                                " (further unmapped MMIO logs suppressed)"
                            } else {
                                ""
                            };
                            eprintln!(
                                "vCPU{id} PC {pc:#x}: unmapped MMIO {op} {address:#x} ({len}B){suffix}"
                            );
                        }
                    }
                }
                Ok(VcpuExit::Hypercall) => {
                    let function = cpu.get_one_reg(VcpuRegAArch64::X(0))? & 0xffff_ffff;
                    if function == kvm::CPU_OFF {
                        kvm::power_off_cpu(&cpu)?;
                        let all_off = {
                            let mut cpus = self.cpus.lock().unwrap();
                            if let Some(slot) = cpus.get_mut(id) {
                                *slot = Some(cpu);
                            }
                            cpus.iter().all(Option::is_some)
                        };
                        eprintln!("CPU_OFF vCPU{id}");
                        if all_off {
                            ensure!(
                                self.until.is_none(),
                                "guest powered off all CPUs before the requested milestone"
                            );
                            return Ok(VcpuOutcome::VmExit(std::process::ExitCode::SUCCESS));
                        }
                        return Ok(VcpuOutcome::PoweredOff);
                    }
                    self.hypercall(&cpu)?;
                }
                // Same reset status as crosvm. The supervisor keeps streamers alive.
                Ok(VcpuExit::SystemEventReset) => {
                    return Ok(VcpuOutcome::VmExit(std::process::ExitCode::from(32)));
                }
                Ok(VcpuExit::SystemEventShutdown | VcpuExit::Shutdown(Ok(()))) => {
                    ensure!(
                        self.until.is_none(),
                        "guest shut down before the requested milestone"
                    );
                    return Ok(VcpuOutcome::VmExit(std::process::ExitCode::SUCCESS));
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
    fn hugepages_align_ram_without_changing_the_guest_map() -> Result<()> {
        let size = 8 << 20;
        for hugepages in [false, true] {
            let mem = guest_memory(size, hugepages)?;
            let regions: Vec<_> = mem.regions().collect();
            assert_eq!(regions.len(), 3);
            for (region, (address, len, offset)) in regions.iter().zip([
                (FIRMWARE, FIRMWARE_SIZE, 0),
                (CONFIG, CONFIG_SIZE, FIRMWARE_SIZE),
                (RAM, size, if hugepages { THP_SIZE } else { 0x110000 }),
            ]) {
                assert_eq!(region.guest_addr, GuestAddress(address));
                assert_eq!(region.size as u64, len);
                assert_eq!(region.shm_offset, offset);
            }
            if hugepages {
                assert_eq!(regions[2].host_addr as u64 % THP_SIZE, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn hugepage_ram_is_shared_at_the_offset_published_to_pvg() -> Result<()> {
        use base::MemoryMappingBuilder;
        use vm_memory::BackingObject;

        let mem = guest_memory(8 << 20, true)?;
        let ram = mem.regions().find(|r| r.guest_addr.0 == RAM).unwrap();
        let BackingObject::File(file) = ram.shm else {
            panic!("expected file-backed RAM");
        };
        let peer = MemoryMappingBuilder::new(ram.size)
            .from_file(file)
            .offset(ram.shm_offset)
            .build()?;
        mem.write_obj_at_addr(0xaabbccddu32, GuestAddress(RAM))?;
        assert_eq!(peer.read_obj::<u32>(0)?, 0xaabbccdd);
        peer.write_obj(42u32, ram.size - 4)?;
        assert_eq!(
            mem.read_obj_from_addr::<u32>(GuestAddress(RAM + ram.size as u64 - 4))?,
            42
        );
        assert!(file.set_len(0).is_err());
        Ok(())
    }

    #[test]
    fn touch_devices_are_opt_in_and_need_the_bridge() {
        use clap::{CommandFactory, FromArgMatches};
        let devices = |extra: &[&str], virtual_trackpad| -> Result<(bool, bool)> {
            let matches = Args::command()
                .mut_arg("touchscreen", |arg| arg.env(None::<&str>))
                .mut_arg("trackpad", |arg| arg.env(None::<&str>))
                .try_get_matches_from(
                    ["vmm", "--guest-dir", "."]
                        .into_iter()
                        .chain(extra.iter().copied()),
                )?;
            let args = Args::from_arg_matches(&matches)?;
            check_devices(&args, virtual_trackpad)?;
            Ok((args.touchscreen, args.trackpad))
        };
        assert!(devices(&[], true).is_err());
        assert!(devices(&["--input-dir", ".", "--trackpad"], true).is_err());
        assert!(devices(&["--input-dir", ".", "--touchscreen"], true).is_ok());
        let parse = |extra: &[&str]| devices(extra, false);
        assert_eq!(parse(&[]).unwrap(), (false, false));
        assert_eq!(parse(&["--input-dir", "."]).unwrap(), (false, false));
        assert!(parse(&["--touchscreen"]).is_err());
        assert!(parse(&["--trackpad"]).is_err());
        assert_eq!(
            parse(&["--input-dir", ".", "--touchscreen"]).unwrap(),
            (true, false)
        );
        assert_eq!(
            parse(&["--input-dir", ".", "--trackpad"]).unwrap(),
            (false, true)
        );
    }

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

    #[test]
    fn swift_workaround_rejects_scaled_bundle() {
        let bundle = b"serial=3 vvv_mach24=1 wfe_events_sec=24000";
        assert!(check_clock_mode(bundle, true).is_err());
        assert!(check_clock_mode(bundle, false).is_ok());
        assert!(check_clock_mode(b"serial=3", true).is_ok());
    }

    #[test]
    fn guest_manifest_parses_ecid_and_swift_clock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("guest.json"),
            r#"{"ecid": 9876543210, "swift_clock": true}"#,
        )?;
        assert_eq!(parse_guest_manifest(dir.path())?, (9876543210, true));
        Ok(())
    }

    #[test]
    fn pvpanic_exposes_supported_event_bit_on_mmio_bus() -> Result<()> {
        let bus = Bus::new(BusType::Mmio);
        bus.insert(
            Arc::new(CrosvmMutex::new(PvPanic)),
            PVPANIC_BASE,
            PVPANIC_SIZE,
        )?;
        let mut byte = [0u8; 1];
        assert!(bus.read(PVPANIC_BASE, &mut byte));
        assert_eq!(byte, [PVPANIC_PANICKED]);

        let mut word = [0xffu8; 4];
        assert!(bus.read(PVPANIC_BASE, &mut word));
        assert_eq!(word, [PVPANIC_PANICKED, 0, 0, 0]);

        let mut off1 = [0xffu8; 1];
        assert!(bus.read(PVPANIC_BASE + 1, &mut off1));
        assert_eq!(off1, [0]);

        assert!(bus.write(PVPANIC_BASE, &[PVPANIC_PANICKED]));
        assert!(!bus.read(0x2008_0000, &mut byte));
        Ok(())
    }
}
