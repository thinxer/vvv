//! Pure-Rust SVR4 `newc` (`070701`) cpio archive builder for appending guest initramfs overlays.
use anyhow::{Context, Result, bail};
use std::{
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::Path,
};

const NEWC_MAGIC: &[u8; 6] = b"070701";
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;

#[derive(Clone, Debug)]
pub enum CpioEntry {
    Dir {
        archive_path: String,
        mode: u32,
    },
    File {
        archive_path: String,
        mode: u32,
        data: Vec<u8>,
    },
}

impl CpioEntry {
    pub fn dir(archive_path: impl Into<String>, mode: u32) -> Self {
        Self::Dir {
            archive_path: normalize_path(&archive_path.into()),
            mode,
        }
    }

    pub fn file_from_disk(
        archive_path: impl Into<String>,
        host_path: &Path,
        mode: u32,
    ) -> Result<Self> {
        let data =
            fs::read(host_path).with_context(|| format!("reading {}", host_path.display()))?;
        Ok(Self::File {
            archive_path: normalize_path(&archive_path.into()),
            mode,
            data,
        })
    }
}

fn normalize_path(raw: &str) -> String {
    raw.trim_matches('/').to_owned()
}

fn write_record<W: Write>(
    out: &mut W,
    ino: u32,
    mode: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> Result<()> {
    if name.is_empty() || name.as_bytes().contains(&0) {
        bail!("invalid cpio entry name {name:?}");
    }
    let filesize = u32::try_from(data.len()).context("cpio entry exceeds 4 GiB")?;
    let namesize = u32::try_from(name.len() + 1).context("cpio path too long")?;

    let mut hdr = Vec::with_capacity(110);
    hdr.extend_from_slice(NEWC_MAGIC);
    for field in [
        ino, mode, 0u32, // uid
        0u32, // gid
        nlink, 0u32, // mtime (deterministic)
        filesize, 0u32, // devmajor
        0u32, // devminor
        0u32, // rdevmajor
        0u32, // rdevminor
        namesize, 0u32, // check
    ] {
        write!(&mut hdr, "{field:08X}")?;
    }
    debug_assert_eq!(hdr.len(), 110);
    out.write_all(&hdr)?;
    out.write_all(name.as_bytes())?;
    out.write_all(&[0])?;

    let head_total = 110 + name.len() + 1;
    let head_pad = (4 - (head_total % 4)) % 4;
    if head_pad > 0 {
        out.write_all(&[0u8; 3][..head_pad])?;
    }

    if !data.is_empty() {
        out.write_all(data)?;
        let data_pad = (4 - (data.len() % 4)) % 4;
        if data_pad > 0 {
            out.write_all(&[0u8; 3][..data_pad])?;
        }
    }
    Ok(())
}

/// Encode `entries` into a complete `070701` cpio archive terminated by `TRAILER!!!`.
pub fn build_newc_archive(entries: &[CpioEntry]) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut ino = 1u32;
    for entry in entries {
        match entry {
            CpioEntry::Dir { archive_path, mode } => {
                write_record(
                    &mut buf,
                    ino,
                    S_IFDIR | (mode & 0o7777),
                    2,
                    archive_path,
                    &[],
                )?;
            }
            CpioEntry::File {
                archive_path,
                mode,
                data,
            } => {
                write_record(
                    &mut buf,
                    ino,
                    S_IFREG | (mode & 0o7777),
                    1,
                    archive_path,
                    data,
                )?;
            }
        }
        ino = ino.saturating_add(1);
    }
    write_record(&mut buf, 0, 0, 1, "TRAILER!!!", &[])?;
    Ok(buf)
}

/// Align `image_path` to a 4-byte boundary (as required by Linux `initramfs.c`) and append a `newc` cpio overlay.
pub fn append_newc_overlay(image_path: &Path, entries: &[CpioEntry]) -> Result<()> {
    let archive = build_newc_archive(entries)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(image_path)
        .with_context(|| format!("opening {}", image_path.display()))?;
    let len = file.seek(SeekFrom::End(0))?;
    let pad = (4 - (len % 4)) % 4;
    if pad > 0 {
        file.write_all(&[0u8; 3][..pad as usize])?;
    }
    file.write_all(&archive)?;
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newc_archive_maintains_four_byte_alignment_and_trailer() {
        let archive = build_newc_archive(&[
            CpioEntry::dir("vvv-overlay/usr/bin", 0o755),
            CpioEntry::File {
                archive_path: "vvv-overlay/usr/bin/hello".into(),
                mode: 0o755,
                data: b"abcde".to_vec(),
            },
        ])
        .unwrap();
        assert_eq!(archive.len() % 4, 0);
        assert_eq!(&archive[..6], b"070701");
        assert!(
            archive
                .windows(b"TRAILER!!!\0".len())
                .any(|w| w == b"TRAILER!!!\0")
        );
    }
}
