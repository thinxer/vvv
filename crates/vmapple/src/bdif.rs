//! Synchronous firmware disk reads. Only locked, private session copies can be written.
use anyhow::{Context, Result, bail, ensure};
use hypervisor::IoOperation;
use std::{
    fs::File,
    os::unix::fs::FileExt,
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
};
use vm_memory::{GuestAddress, GuestMemory};

const AUX_SIZE: u64 = 32 << 20;
const HEADER: u64 = 16 << 10;
const VZ_MAGIC: [u8; 8] = [0xa5, 0xd5, 0xb3, 0xfe, 0x97, 0xad, 0x1d, 0x27];
const CMD_READ: u32 = 0;
const CMD_WRITE: u32 = 1;
const SECTOR_NEXT: u32 = 0x0001_0001;
const STATUS_WRITE: u32 = 0x0002_0001;
const READ: u32 = 0x0003_0001;
const WRITE: u32 = 0x0001_0001;

pub struct Drive {
    file: File,
    pub persistent: bool,
    start: u64,
    len: u64,
    driver_status: AtomicU32,
}

impl Drive {
    pub fn root(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let len = file.metadata()?.len();
        ensure!(
            len >= 512 && len % 512 == 0,
            "expected a sector-aligned raw disk"
        );
        Ok(Self {
            file,
            persistent: false,
            start: 0,
            len,
            driver_status: AtomicU32::new(0),
        })
    }

    pub fn aux(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let len = file.metadata()?.len();
        let mut magic = [0; 8];
        file.read_exact_at(&mut magic, 0)?;
        let start = aux_start(len, magic)?;
        Ok(Self {
            file,
            persistent: false,
            start,
            len: AUX_SIZE,
            driver_status: AtomicU32::new(0),
        })
    }

    fn open_locked_private(path: &Path) -> Result<(File, u64)> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        file.try_lock()
            .with_context(|| format!("lock {}", path.display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "expected unshared regular file at {}",
            path.display()
        );
        Ok((file, meta.len()))
    }

    pub fn root_private(path: &Path) -> Result<Self> {
        let (file, len) = Self::open_locked_private(path)?;
        ensure!(
            len >= 512 && len % 512 == 0,
            "expected a sector-aligned raw disk at {}",
            path.display()
        );
        Ok(Self {
            file,
            persistent: true,
            start: 0,
            len,
            driver_status: AtomicU32::new(0),
        })
    }

    pub fn aux_private(path: &Path) -> Result<Self> {
        let (file, len) = Self::open_locked_private(path)?;
        let mut magic = [0; 8];
        file.read_exact_at(&mut magic, 0)?;
        let start = aux_start(len, magic)?;
        Ok(Self {
            file,
            persistent: true,
            start,
            len: AUX_SIZE,
            driver_status: AtomicU32::new(0),
        })
    }

    pub fn write_at(&self, data: &[u8], offset: u64) -> Result<()> {
        ensure!(
            self.persistent && offset <= self.len && data.len() as u64 <= self.len - offset,
            "invalid disk write"
        );
        self.file.write_all_at(data, self.start + offset)?;
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        if self.persistent {
            self.file.sync_data()?;
        }
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        ensure!(
            offset <= self.len && buf.len() as u64 <= self.len - offset,
            "read beyond disk"
        );
        self.file.read_exact_at(buf, self.start + offset)?;
        Ok(())
    }

    pub fn access(&self, mem: &GuestMemory, offset: u64, op: IoOperation<'_>) -> Result<()> {
        match (offset, op) {
            (0x408, IoOperation::Write(bytes)) => self.submit(
                mem,
                u64::from_le_bytes(bytes.try_into().context("BDIF requires 64-bit writes")?),
            ),
            (_, IoOperation::Read(bytes)) if bytes.len() <= 8 => {
                let value: u64 = match offset {
                    0 | 0x10 | 0x400 => 1, // active, ready
                    4 => 2,
                    8 => 0x420,
                    0x404 => u64::from(self.driver_status.load(Ordering::Relaxed)),
                    0x420 => self.len / 512,
                    0x434 => 0,
                    _ => bail!("unimplemented BDIF read {offset:#x}"),
                };
                bytes.copy_from_slice(&value.to_le_bytes()[..bytes.len()]);
                Ok(())
            }
            (0x404, IoOperation::Write(bytes)) if bytes.len() <= 8 => {
                let mut raw = [0u8; 8];
                raw[..bytes.len()].copy_from_slice(bytes);
                self.driver_status
                    .store(u64::from_le_bytes(raw) as u32, Ordering::Relaxed);
                Ok(())
            }
            (4 | 0x400 | 0x434, IoOperation::Write(_)) => Ok(()),
            (_, op) => bail!("unimplemented BDIF register {offset:#x} {op:?}"),
        }
    }

    fn submit(&self, mem: &GuestMemory, request: u64) -> Result<()> {
        // Copy descriptors once. Neither their addresses nor lengths are trusted.
        let mut bytes = [[0u8; 16]; 3];
        mem.read_exact_at_addr(bytes.as_flattened_mut(), GuestAddress(request))?;
        let [sector, data, status] = bytes.map(Descriptor::parse);
        ensure!(
            status.len == 1
                && matches!(status.flags, 0 | STATUS_WRITE)
                && mem.address_in_range(status.addr),
            "invalid BDIF status pointer"
        );
        let result = self.transfer(mem, sector, data);
        mem.write_obj_at_addr(u8::from(result.is_err()), status.addr)?;
        result
    }

    fn transfer(&self, mem: &GuestMemory, sector: Descriptor, data: Descriptor) -> Result<()> {
        ensure!(
            sector.len == 16
                && matches!(sector.flags, 0 | SECTOR_NEXT)
                && mem.is_valid_range(sector.addr, 16),
            "unsupported BDIF sector descriptor"
        );
        let mut block = [0u8; 16];
        mem.read_exact_at_addr(&mut block, sector.addr)?;
        let cmd = u32::from_le_bytes(block[0..4].try_into().unwrap());
        let sector_num = u64::from_le_bytes(block[8..16].try_into().unwrap());
        let offset = sector_num.checked_mul(512).context("BDIF sector overflow")?;
        let len = u64::from(data.len);
        ensure!(
            len <= 128 << 20 && mem.is_valid_range(data.addr, len),
            "invalid BDIF destination"
        );
        match (cmd, data.flags) {
            (CMD_READ, READ) => {
                ensure!(
                    offset <= self.len && len <= self.len - offset,
                    "BDIF read beyond disk"
                );
                let mut buf = vec![0u8; data.len as usize];
                self.read_at(&mut buf, offset)?;
                mem.write_all_at_addr(&buf, data.addr)?;
                Ok(())
            }
            (CMD_READ | CMD_WRITE, WRITE) => {
                ensure!(self.persistent, "BDIF write on read-only drive");
                ensure!(
                    offset <= self.len && len <= self.len - offset,
                    "BDIF write beyond disk"
                );
                let mut buf = vec![0u8; data.len as usize];
                mem.read_exact_at_addr(&mut buf, data.addr)?;
                self.write_at(&buf, offset)?;
                self.flush()?;
                Ok(())
            }
            _ => bail!(
                "unsupported BDIF request (cmd {cmd:#x}, flags {:#x})",
                data.flags
            ),
        }
    }
}

fn aux_start(len: u64, magic: [u8; 8]) -> Result<u64> {
    if len == AUX_SIZE {
        return Ok(0);
    }
    ensure!(
        len >= AUX_SIZE + HEADER && magic == VZ_MAGIC,
        "expected raw 32 MiB aux or Virtualization.framework storage"
    );
    Ok(HEADER)
}

struct Descriptor {
    addr: GuestAddress,
    len: u32,
    flags: u32,
}

impl Descriptor {
    fn parse(raw: [u8; 16]) -> Self {
        Self {
            addr: GuestAddress(u64::from_le_bytes(raw[..8].try_into().unwrap())),
            len: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            flags: u32::from_le_bytes(raw[12..].try_into().unwrap()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aux_layout_checks_header_and_excludes_trailer() {
        assert_eq!(aux_start(AUX_SIZE, [0; 8]).unwrap(), 0);
        assert_eq!(
            aux_start(AUX_SIZE + HEADER + 300, VZ_MAGIC).unwrap(),
            HEADER
        );
        assert!(aux_start(AUX_SIZE + HEADER, [0; 8]).is_err());
        assert!(aux_start(AUX_SIZE + HEADER - 1, VZ_MAGIC).is_err());
    }

    #[test]
    fn private_drive_excludes_other_writers_and_preserves_aux_metadata() -> Result<()> {
        let copy = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        copy.as_file().set_len(HEADER + AUX_SIZE + 512)?;
        copy.as_file().write_all_at(&VZ_MAGIC, 0)?;
        let open = || Drive::aux_private(copy.path());
        let drive = open()?;
        assert!(open().is_err());
        drive.write_at(&[0x42; 512], AUX_SIZE - 512)?;
        assert!(drive.write_at(&[1], AUX_SIZE).is_err());
        drive.flush()?;
        drop(drive);
        let mut data = [0; 512];
        open()?.read_at(&mut data, AUX_SIZE - 512)?;
        assert_eq!(data, [0x42; 512]);
        copy.as_file().read_exact_at(&mut data, HEADER + AUX_SIZE)?;
        assert_eq!(data, [0; 512]);
        Ok(())
    }

    #[test]
    fn read_only_aux_requests_are_bounded() -> Result<()> {
        let file = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        file.as_file().set_len(HEADER + AUX_SIZE + 512)?;
        file.as_file().write_all_at(&VZ_MAGIC, 0)?;
        file.as_file().write_all_at(&[0xa5; 512], HEADER + 512)?;
        let drive = Drive::aux(file.path())?;
        let mem = GuestMemory::new(&[(GuestAddress(0), 0x10000)])?;
        let submit = |sector: u32, dest: u64, len: u32, flags: u32| -> Result<()> {
            for (slot, (addr, size, kind)) in [(64u64, 16u32, 0u32), (dest, len, flags), (80, 1, 0)]
                .into_iter()
                .enumerate()
            {
                let at = slot as u64 * 16;
                mem.write_obj_at_addr(addr, GuestAddress(at))?;
                mem.write_obj_at_addr(size, GuestAddress(at + 8))?;
                mem.write_obj_at_addr(kind, GuestAddress(at + 12))?;
            }
            mem.write_obj_at_addr(sector, GuestAddress(72))?;
            mem.write_obj_at_addr(0xffu8, GuestAddress(80))?;
            drive.access(&mem, 0x408, IoOperation::Write(&[0; 8]))
        };
        submit(1, 512, 512, READ)?;
        assert_eq!(mem.read_obj_from_addr::<u8>(GuestAddress(80))?, 0);
        let mut payload = [0; 512];
        mem.read_exact_at_addr(&mut payload, GuestAddress(512))?;
        assert_eq!(payload, [0xa5; 512]);
        for (sector, dest, len, flags) in [
            (0, 512, 512, 0x10001),                    // write
            ((AUX_SIZE / 512) as u32, 512, 512, READ), // metadata trailer
            (0, u64::MAX, 512, READ),
            (0, 0xffff, 512, READ),
            (0, 512, u32::MAX, READ),
        ] {
            assert!(submit(sector, dest, len, flags).is_err());
            assert_eq!(mem.read_obj_from_addr::<u8>(GuestAddress(80))?, 1);
        }
        Ok(())
    }

    #[test]
    fn xnu_paniclog_descriptors_and_reg_404_work_on_persistent_aux() -> Result<()> {
        let file = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        file.as_file().set_len(HEADER + AUX_SIZE + 512)?;
        file.as_file().write_all_at(&VZ_MAGIC, 0)?;
        let drive = Drive::aux_private(file.path())?;
        let mem = GuestMemory::new(&[(GuestAddress(0), 0x10000)])?;

        drive.access(&mem, 0x400, IoOperation::Write(&1u32.to_le_bytes()))?;
        let mut reg = [0u8; 4];
        drive.access(&mem, 0x400, IoOperation::Read(&mut reg))?;
        assert_eq!(u32::from_le_bytes(reg), 1);

        drive.access(&mem, 0x404, IoOperation::Write(&3u32.to_le_bytes()))?;
        drive.access(&mem, 0x404, IoOperation::Read(&mut reg))?;
        assert_eq!(u32::from_le_bytes(reg), 3);

        drive.access(&mem, 0x10, IoOperation::Read(&mut reg))?;
        assert_eq!(u32::from_le_bytes(reg), 1);

        let submit = |cmd: u32, sector_num: u64, buf_addr: u64, data_flags: u32| -> Result<()> {
            for (slot, (addr, size, kind)) in [
                (64u64, 16u32, SECTOR_NEXT),
                (buf_addr, 512u32, data_flags),
                (80u64, 1u32, STATUS_WRITE),
            ]
            .into_iter()
            .enumerate()
            {
                let at = slot as u64 * 16;
                mem.write_obj_at_addr(addr, GuestAddress(at))?;
                mem.write_obj_at_addr(size, GuestAddress(at + 8))?;
                mem.write_obj_at_addr(kind, GuestAddress(at + 12))?;
            }
            mem.write_obj_at_addr(cmd, GuestAddress(64))?;
            mem.write_obj_at_addr(0u32, GuestAddress(68))?;
            mem.write_obj_at_addr(sector_num, GuestAddress(72))?;
            mem.write_obj_at_addr(1u8, GuestAddress(80))?;
            drive.access(&mem, 0x408, IoOperation::Write(&0u64.to_le_bytes()))
        };

        mem.write_all_at_addr(&[0x5a; 512], GuestAddress(512))?;
        submit(CMD_WRITE, 64, 512, WRITE)?;
        assert_eq!(mem.read_obj_from_addr::<u8>(GuestAddress(80))?, 0);

        mem.write_all_at_addr(&[0; 512], GuestAddress(1024))?;
        submit(CMD_READ, 64, 1024, READ)?;
        assert_eq!(mem.read_obj_from_addr::<u8>(GuestAddress(80))?, 0);
        let mut read_back = [0u8; 512];
        mem.read_exact_at_addr(&mut read_back, GuestAddress(1024))?;
        assert_eq!(read_back, [0x5a; 512]);

        let mut header = [0u8; 8];
        file.as_file().read_exact_at(&mut header, 0)?;
        assert_eq!(header, VZ_MAGIC);
        let mut trailer = [0xffu8; 512];
        file.as_file()
            .read_exact_at(&mut trailer, HEADER + AUX_SIZE)?;
        assert_eq!(trailer, [0; 512]);

        assert!(submit(CMD_WRITE, AUX_SIZE / 512, 512, WRITE).is_err());
        assert_eq!(mem.read_obj_from_addr::<u8>(GuestAddress(80))?, 1);
        Ok(())
    }
}
