//! Read-only Ambrosia boot preparation test for a VirtualMac raw disk.
//! No guest code executes. The mock auxiliary disk only supplies a test bank.
use ambrosia::adt::Node;
use ambrosia::boot::{self, Memory};
use ambrosia::config::Config;
use ambrosia::graphics::Framebuffer;
use ambrosia::tree::Machine;
use ambrosia::{BlockDevice, files};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

const BASE: u64 = 1 << 32;
const SCREEN: u64 = BASE + (3 << 30) - (8 << 20);
const HZ: u32 = 1_000_000_000;

enum Disk {
    Root(File),
    Zero,
}

impl BlockDevice for Disk {
    type Error = io::Error;

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> io::Result<()> {
        match self {
            Self::Root(f) => {
                let pos = sector.checked_mul(512).ok_or(io::ErrorKind::InvalidInput)?;
                f.read_exact_at(buf, pos)
            }
            Self::Zero => {
                buf.fill(0);
                Ok(())
            }
        }
    }
}

struct Ram(Vec<u8>);

impl Memory for Ram {
    fn bytes(&mut self, pa: u64, len: usize) -> Option<&mut [u8]> {
        let offset = usize::try_from(pa.checked_sub(BASE)?).ok()?;
        self.0.get_mut(offset..offset.checked_add(len)?)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("expected a raw disk path")?;
    let mut disk = Disk::Root(File::open(path)?);
    let mut objects = files::read_all(&mut disk, &mut Disk::Zero, &mut |_| {})
        .map_err(|e| format!("reading boot objects failed with {e}"))?;

    // The launcher only needs the chip ID from the boot manifest.
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--metadata")) {
        use ambrosia::im4m::{Manifest, Value};
        let manifest = Manifest::parse(&objects.manifest).map_err(|e| e.to_string())?;
        let Some(Value::Int(ecid)) = manifest.get(b"ECID") else {
            return Err("the boot manifest has no ECID".into());
        };
        println!("{ecid}");
        return Ok(());
    }

    // Two banks, just as boot::prepare expects. Only the first has an NVRAM
    // signature and the Adler-32 checksum of an otherwise empty payload.
    let n = objects.nvram_region.len() / 2;
    if n < 32 {
        return Err("invalid NVRAM region".into());
    }
    let bank = &mut objects.nvram_region[..n];
    bank[0] = 0x5a;
    bank[4..9].copy_from_slice(b"nvram");
    let checksum = ((((n - 0x14) % 65521) as u32) << 16) | 1;
    bank[0x10..0x14].copy_from_slice(&checksum.to_le_bytes());

    let m = Machine {
        ram_base: BASE,
        ram_size: SCREEN - BASE,
        pcie_window: (0x5000_0000, 0xb000_0000),
        cpus: 4,
        ecid: 1,
        rnd: 1,
        serial: "1234".into(),
        model: "VM0001".into(),
        region: "D/A".into(),
        soc_name: "Apple M1 (Virtual)".into(),
        display: Some(Framebuffer {
            base: SCREEN,
            width: 1920,
            height: 1080,
            stride: 7680,
            displays: 1,
        }),
        display_nodes: Vec::new(),
        avp_rtc: true,
        pvg: true,
        timebase_hz: HZ,
    };
    let mut ram = Ram(vec![0; m.ram_size as usize]);
    let handoff = boot::prepare(
        &m,
        &objects.files(),
        &Config::default(),
        &mut ram,
        BASE + (512 << 20),
        &[1; 48],
        &mut |_| {},
    )
    .map_err(|e| format!("preparing kernel handoff failed with {e}"))?;

    let args = ram
        .bytes(handoff.boot_args, ambrosia::bootargs::SIZE)
        .unwrap();
    let u64_at = |i: usize| u64::from_le_bytes(args[i..i + 8].try_into().unwrap());
    assert_eq!(u64_at(40), SCREEN);
    assert_eq!([u64_at(56), u64_at(64), u64_at(72)], [7680, 1920, 1080]);
    let dt = u64_at(96) - u64_at(8) + u64_at(16);
    let size = u32::from_le_bytes(args[104..108].try_into().unwrap()) as usize;
    let tree = Node::parse(ram.bytes(dt, size).unwrap()).unwrap().0;
    let cpus = &tree.find("cpus").unwrap().children;
    assert_eq!(cpus.len(), m.cpus as usize);
    for cpu in cpus {
        let rate = cpu.get("timebase-frequency").unwrap();
        assert!(rate == HZ.to_le_bytes() || rate == u64::from(HZ).to_le_bytes());
    }
    for (path, offset, irq) in [
        ("arm-io/gfx", 0x2020_0000u64, 49u32),
        ("arm-io/iosurface-mapper", 0x2021_0000, 48),
    ] {
        let node = tree.find(path).unwrap();
        assert_eq!(node.get("reg").unwrap()[..8], offset.to_le_bytes());
        assert_eq!(node.get("interrupts").unwrap()[..4], irq.to_le_bytes());
    }
    println!("Prepared kernel handoff with 4 CPUs, 1 GHz timer and both PVG nodes");
    Ok(())
}
