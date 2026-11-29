use crate::driver::*;
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

#[repr(C)]
#[derive(Default)]
struct ResourceInfo {
    handle: u32,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    flags: u32,
    texture: u32,
    stride: u32,
    fourcc: u32,
    fd: i32,
}

fn texture(resource: u32, w: u32, h: u32) -> Result<(u32, Option<bool>)> {
    type Query = unsafe extern "C" fn(i32, *mut ResourceInfo) -> i32;
    static QUERY: OnceLock<Option<Query>> = OnceLock::new();
    let query = QUERY
        .get_or_init(|| unsafe {
            libloading::os::unix::Library::this()
                .get::<Query>(b"virgl_renderer_resource_get_info")
                .ok()
                .map(|s| *s)
        })
        .context("virgl unavailable")?;
    let mut info = ResourceInfo::default();
    unsafe {
        ensure!(
            query(resource as i32, &mut info) == 0,
            "virgl texture query"
        );
    }
    // A fourcc identifies precision and layout only. The producer explicitly
    // declares the compositor output color space before we accept PQ samples.
    let pq = if std::env::var_os("VVV_CUDA_P3_PQ").is_some_and(|v| v == "1") {
        // virgl can back both logical channel orders with an AB30 host texture.
        // transfer_read_iov returns the guest resource layout from virgl_hw.h.
        match info.format {
            8 | 308 => Some(false),  // R10G10B10A2 / R10G10B10X2
            131 | 233 => Some(true), // B10G10R10A2 / B10G10R10X2
            _ => None,
        }
    } else {
        None
    };
    ensure!(
        info.width == w
            && info.height == h
            && info.texture != 0
            && (info.fourcc == u32::from_le_bytes(*b"AB24") || pq.is_some()),
        "unsupported scanout format or size"
    );
    Ok((info.texture, pq))
}
fn blit(tex: u32, ptr: u64, w: u32, h: u32) -> Result<()> {
    let d = driver()?;
    let mut resource = 0;
    unsafe {
        ok(
            (d.register)(&mut resource, tex, 0x0de1, 1),
            "register GL texture",
        )?;
        let result = (|| {
            ok((d.map)(1, &mut resource, 0), "map texture")?;
            let result = (|| {
                let mut array = 0;
                ok((d.array)(&mut array, resource, 0, 0), "texture array")?;
                let width = w as usize * 4;
                let copy = Copy2D {
                    src: CopySide {
                        kind: 3,
                        array,
                        ..Default::default()
                    },
                    dst: CopySide {
                        kind: 2,
                        device: ptr,
                        pitch: width.next_multiple_of(256),
                        ..Default::default()
                    },
                    width,
                    height: h as usize,
                };
                ok((d.copy)(&copy), "scanout blit")
            })();
            let unmap = ok((d.unmap)(1, &mut resource, 0), "unmap texture");
            result.and(unmap)
        })();
        let unregister = ok((d.unregister)(resource), "unregister texture");
        result.and(unregister)?;
        ok((d.sync)(), "blit completion")
    }
}
// Packed RGB10_A2 textures are not registerable with CUDA on every GL driver.
// virgl can read them in their original format before we copy into the IPC allocation.
fn read_packed_pq(resource: u32, ptr: u64, w: u32, h: u32, swap: bool) -> Result<()> {
    #[repr(C)]
    struct Iovec {
        base: *mut u32,
        len: usize,
    }
    type ReadResource =
        unsafe extern "C" fn(u32, u32, u32, u32, u32, *const [u32; 6], u64, *mut Iovec, i32) -> i32;
    let mut pixels = vec![0u32; w as usize * h as usize];
    let row = w as usize * 4;
    let mut iov = Iovec {
        base: pixels.as_mut_ptr(),
        len: row * h as usize,
    };
    let region = [0, 0, 0, w, h, 1];
    let lib = libloading::os::unix::Library::this();
    let read = unsafe { lib.get::<ReadResource>(b"virgl_renderer_transfer_read_iov")? };
    ensure!(
        unsafe { read(resource, 0, 0, w * 4, 0, &region, 0, &mut iov, 1) } == 0,
        "read packed PQ scanout"
    );
    if swap {
        for pixel in &mut pixels {
            *pixel = (*pixel & 1023) << 20 | (*pixel & (1023 << 10)) | ((*pixel >> 20) & 1023);
        }
    }
    let copy = Copy2D {
        src: CopySide {
            kind: 1,
            host: pixels.as_ptr() as usize,
            pitch: row,
            ..Default::default()
        },
        dst: CopySide {
            kind: 2,
            device: ptr,
            pitch: row.next_multiple_of(256),
            ..Default::default()
        },
        width: row,
        height: h as usize,
    };
    let d = driver()?;
    unsafe {
        ok((d.copy)(&copy), "upload packed PQ scanout")?;
        ok((d.sync)(), "PQ upload completion")
    }
}
fn present(id: u32, resource: u32, w: u32, h: u32) -> Result<()> {
    static SOCKET: OnceLock<Option<PathBuf>> = OnceLock::new();
    let path = SOCKET
        .get_or_init(|| std::env::var_os("VVV_CUDA_SOCKET").map(PathBuf::from))
        .as_ref()
        .context("no CUDA socket")?;
    let (tex, pq) = texture(resource, w, h)?;
    let mut socket = UnixStream::connect(path)?;
    let timeout = Some(Duration::from_secs(3));
    socket.set_read_timeout(timeout)?;
    socket.set_write_timeout(timeout)?;
    let mut request = Vec::from(if pq.is_some() { *b"P3PQ" } else { *b"GPU1" });
    for word in [id, w, h] {
        request.extend_from_slice(&word.to_le_bytes());
    }
    socket.write_all(&request)?;
    let mut handle = IpcHandle([0; 64]);
    socket.read_exact(&mut handle.0)?;
    let d = driver()?;
    let _ctx = d.enter()?;
    let mut ptr = 0;
    unsafe {
        ok((d.import)(&mut ptr, handle, 1), "open frame")?;
    }
    let result = match pq {
        Some(true) => read_packed_pq(resource, ptr, w, h, true),
        Some(false) => blit(tex, ptr, w, h).or_else(|_| read_packed_pq(resource, ptr, w, h, false)),
        None => blit(tex, ptr, w, h),
    };
    let close = unsafe { ok((d.close)(ptr), "release frame") };
    result.and(close)?;
    socket.write_all(&[1])?;
    Ok(())
}
#[unsafe(no_mangle)]
pub extern "C" fn vvv_cuda_present_v1(id: u32, resource: u32, w: u32, h: u32) -> i32 {
    match present(id, resource, w, h) {
        Ok(()) => 1,
        Err(e) => {
            static ERRORS: AtomicU64 = AtomicU64::new(0);
            let n = ERRORS.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                eprintln!("CUDA scanout fallback ({n}): {e:#}");
            }
            0
        }
    }
}
