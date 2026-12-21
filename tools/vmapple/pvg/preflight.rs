//! Read-only Ambrosia boot preparation test for a VirtualMac raw disk.
//! No guest code executes. The mock auxiliary disk only supplies a test bank.
use ambrosia::adt::Node;
use ambrosia::boot::{self, Memory};
use ambrosia::bundle::Bundle;
use ambrosia::config::Config;
use ambrosia::graphics::Framebuffer;
use ambrosia::tree::Machine;
use ambrosia::{BlockDevice, files};
use std::fs::File;
use std::io::{self, Write};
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
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next_if(|a| a == "--read-config").is_some() {
        let bytes = std::fs::read(args.next().ok_or("expected restore config.cpio")?)?;
        let archive = Bundle::parse(&bytes).map_err(|e| e.to_string())?;
        if args.next().is_some()
            || archive.files.len() != 1
            || archive.files[0].path != "config.plist"
        {
            return Err("expected a restore bundle containing only config.plist".into());
        }
        io::stdout().write_all(archive.config())?;
        return Ok(());
    }
    let path = args.next().ok_or("expected a raw disk path")?;
    let metadata = args.next_if(|a| a == "--metadata").is_some();
    let bundle = if args.next_if(|a| a == "--mach-24mhz").is_some() {
        Some(std::fs::read(args.next().ok_or("expected config.cpio")?)?)
    } else {
        None
    };
    if args.next().is_some() {
        return Err("usage: pvg-preflight DISK [--metadata] [--mach-24mhz CONFIG.CPIO]".into());
    }
    let mut disk = Disk::Root(File::open(path)?);
    let mut objects = files::read_all(&mut disk, &mut Disk::Zero, &mut |_| {})
        .map_err(|e| format!("reading boot objects failed with {e}"))?;

    let ecid = if metadata {
        use ambrosia::im4m::{Manifest, Value};
        let manifest = Manifest::parse(&objects.manifest).map_err(|e| e.to_string())?;
        let Some(Value::Int(ecid)) = manifest.get(b"ECID") else {
            return Err("the boot manifest has no ECID".into());
        };
        if bundle.is_none() {
            println!("{ecid}");
            return Ok(());
        }
        Some(ecid)
    } else {
        None
    };
    // A scaled boot must also pass the ordinary kernel patches. Exercise
    // the same bundle and configuration parser that the firmware uses.
    let (config, hz) = if let Some(bytes) = &bundle {
        let archive = Bundle::find(bytes)
            .ok_or("missing configuration archive")?
            .map_err(|e| e.to_string())?;
        (
            Config::read(&archive).map_err(|e| e.to_string())?,
            24_000_000,
        )
    } else {
        (Config::default(), HZ)
    };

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
        display_nodes: config.display_nodes.clone(),
        avp_rtc: true,
        pvg: true,
        timebase_hz: HZ,
    };
    let mut ram = Ram(vec![0; m.ram_size as usize]);
    let handoff = boot::prepare(
        &m,
        &objects.files(),
        &config,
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
        if rate != hz.to_le_bytes() && rate != u64::from(hz).to_le_bytes() {
            return Err(format!("expected {hz} Hz in every CPU's device tree node").into());
        }
    }
    for (path, offset, irq) in [
        ("arm-io/gfx", 0x2020_0000u64, 49u32),
        ("arm-io/iosurface-mapper", 0x2021_0000, 48),
    ] {
        let node = tree.find(path).unwrap();
        assert_eq!(node.get("reg").unwrap()[..8], offset.to_le_bytes());
        assert_eq!(node.get("interrupts").unwrap()[..4], irq.to_le_bytes());
    }
    if let Some(ecid) = ecid {
        // A legacy preflight silently ignores arguments after --metadata.
        // Report the checked rate so the launcher can detect those builds.
        println!("{ecid} {hz}");
    } else {
        println!("Prepared kernel handoff with 4 CPUs, {hz} Hz Mach clock and both PVG nodes");
    }
    Ok(())
}
