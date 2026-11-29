//! Linux DMA-BUF import for live capture streams.
use super::{Capture, CaptureMode, Dmabuf, Output};
use std::{fs::File, io, os::fd::AsFd, sync::Mutex};
use wayland_protocols::wp::linux_dmabuf::zv1::server::{
    zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1 as dma,
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::ClientId, protocol::wl_buffer::WlBuffer,
};

const AB24: u32 = u32::from_le_bytes(*b"AB24");
const XB24: u32 = u32::from_le_bytes(*b"XB24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const XR24: u32 = u32::from_le_bytes(*b"XR24");

pub(super) fn register(d: &DisplayHandle) {
    d.create_global::<Capture, dma::ZwpLinuxDmabufV1, _>(1, ());
}

#[derive(Default)]
struct Params {
    plane: Option<Plane>,
    used: bool,
    planes: u8,
}

struct Plane {
    file: File,
    offset: u32,
    stride: u32,
    modifier: u64,
}

pub(super) struct StreamImage {
    pub(super) id: u64,
    pub(super) info: Dmabuf,
    pub(super) file: File,
}

fn validate_layout(
    width: i32,
    height: i32,
    format: u32,
    stride: u32,
    offset: u32,
    modifier: u64,
) -> Option<Dmabuf> {
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) || stride < width as u32 * 4 {
        return None;
    }
    Some(Dmabuf {
        width: width as u32,
        height: height as u32,
        fourcc: format,
        stride,
        offset,
        modifier,
    })
}

impl GlobalDispatch<dma::ZwpLinuxDmabufV1, ()> for Capture {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        id: New<dma::ZwpLinuxDmabufV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let res = init.init(id, ());
        if matches!(
            state.output,
            Output::Stream {
                mode: CaptureMode::Dmabuf,
                ..
            }
        ) {
            for format in [AB24, XB24, AR24, XR24] {
                res.format(format);
            }
            if std::env::var_os("VVV_CUDA_P3_PQ").as_deref() == Some(std::ffi::OsStr::new("1")) {
                for format in [*b"AB30", *b"XB30", *b"AR30", *b"XR30"] {
                    res.format(u32::from_le_bytes(format));
                }
            }
        }
    }
}

impl Dispatch<dma::ZwpLinuxDmabufV1, ()> for Capture {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &dma::ZwpLinuxDmabufV1,
        req: dma::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let dma::Request::CreateParams { params_id } = req {
            init.init(params_id, Mutex::new(Params::default()));
        }
    }
}

impl Dispatch<params::ZwpLinuxBufferParamsV1, Mutex<Params>> for Capture {
    fn request(
        state: &mut Self,
        client: &Client,
        res: &params::ZwpLinuxBufferParamsV1,
        req: params::Request,
        data: &Mutex<Params>,
        dh: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let mut p = data.lock().unwrap();
        if p.used && !matches!(req, params::Request::Destroy) {
            res.post_error(params::Error::AlreadyUsed, "parameters already used");
            return;
        }
        match req {
            params::Request::Add {
                fd,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            } => {
                if plane_idx >= 4 {
                    res.post_error(params::Error::PlaneIdx, "invalid plane index");
                    return;
                }
                if p.planes & (1 << plane_idx) != 0 {
                    res.post_error(params::Error::PlaneSet, "duplicate plane");
                    return;
                }
                p.planes |= 1 << plane_idx;
                if plane_idx == 0 {
                    p.plane = Some(Plane {
                        file: fd.into(),
                        offset,
                        stride,
                        modifier: (u64::from(modifier_hi) << 32) | u64::from(modifier_lo),
                    });
                }
            }
            params::Request::Create {
                width,
                height,
                format,
                flags,
            } => {
                p.used = true;
                let plane = p.plane.take();
                let valid = p.planes == 1 && matches!(flags, WEnum::Value(f) if f.is_empty());
                let Output::Stream {
                    mode: CaptureMode::Dmabuf,
                    sink,
                } = &mut state.output
                else {
                    res.failed();
                    return;
                };
                if valid
                    && let Some(plane) = plane
                    && let Some(info) = validate_layout(
                        width,
                        height,
                        format,
                        plane.stride,
                        plane.offset,
                        plane.modifier,
                    )
                {
                    let id = state.next_dmabuf_id;
                    state.next_dmabuf_id += 1;
                    match sink.import_dmabuf(id, &info, plane.file.as_fd()) {
                        Ok(()) => {
                            let image = StreamImage {
                                id,
                                info,
                                file: plane.file,
                            };
                            if let Ok(buffer) =
                                client.create_resource::<WlBuffer, _, Self>(dh, 1, image)
                            {
                                res.created(&buffer);
                            } else {
                                sink.destroy_dmabuf(id);
                                res.failed();
                                state
                                    .fatal
                                    .get_or_insert_with(|| io::Error::other("create wl_buffer"));
                            }
                        }
                        Err(err) => {
                            res.failed();
                            state.fatal.get_or_insert(err);
                        }
                    }
                } else {
                    res.failed();
                    state
                        .fatal
                        .get_or_insert_with(|| io::Error::other("unsupported DMA-BUF layout"));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, StreamImage> for Capture {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlBuffer,
        _: wayland_server::protocol::wl_buffer::Request,
        _: &StreamImage,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &WlBuffer, data: &StreamImage) {
        if let Output::Stream { sink, .. } = &mut state.output {
            sink.destroy_dmabuf(data.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_single_plane_dmabuf_layout_and_modifiers() {
        let info = validate_layout(1280, 720, AB24, 5120, 0, 0x0300_0000_00e0_8014).unwrap();
        assert_eq!(info.width, 1280);
        assert_eq!(info.height, 720);
        assert_eq!(info.fourcc, AB24);
        assert_eq!(info.stride, 5120);
        assert_eq!(info.offset, 0);
        assert_eq!(info.modifier, 0x0300_0000_00e0_8014);

        assert!(validate_layout(0, 720, AB24, 5120, 0, 0).is_none());
        assert!(validate_layout(1280, 8193, AB24, 5120, 0, 0).is_none());
        assert!(validate_layout(1280, 720, AB24, 5116, 0, 0).is_none());
    }
}
