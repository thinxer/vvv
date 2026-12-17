//! Serve one VideoToolbox session per guest DRIVER_OK. All calls that may
//! wait on a codec or on the guest are kept off the graphics MMIO thread.
use reims_vgpu::{IoSurfaceDevice, VideoDevice, VideoDeviceConfig};
use std::{
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::{Arc, mpsc},
    thread,
};
use vvv_pvg_proto::video::{self, VideoChannels};

// The VMM and the separately linked decoder agree on the guest ABI.
const _: () = {
    assert!(video::MAX_REQUEST == reims_vgpu::MAX_MESSAGE_SIZE);
    assert!(video::INVALID_SESSION == reims_vgpu::INVALID_SESSION);
    assert!(video::ALLOCATION_FAILED == reims_vgpu::ALLOCATION_FAILED);
};

// Reims is linked as a standalone rlib. Install the logger in its copy of
// log so gpu.log records backend selection and per-session frame counts.
struct VideoLog;
impl reims_log::Log for VideoLog {
    fn enabled(&self, meta: &reims_log::Metadata<'_>) -> bool {
        meta.level() <= reims_log::Level::Info && meta.target().starts_with("reims_vgpu::video")
    }

    fn log(&self, record: &reims_log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("videotoolbox: {}", record.args());
        }
    }

    fn flush(&self) {}
}

pub fn spawn(control: UnixStream, surface: IoSurfaceDevice) -> io::Result<()> {
    if reims_log::set_logger(&VideoLog).is_ok() {
        reims_log::set_max_level(reims_log::LevelFilter::Info);
    }
    thread::Builder::new()
        .name("pvg-video".into())
        .spawn(move || {
            loop {
                match VideoChannels::accept(&control) {
                    Ok(Some(channels)) => {
                        if let Err(err) = serve(channels, &surface)
                            && err.kind() != io::ErrorKind::UnexpectedEof
                        {
                            eprintln!("videotoolbox session: {err}");
                        }
                    }
                    Ok(None) => return,
                    Err(err) => {
                        eprintln!("videotoolbox control: {err}");
                        return;
                    }
                }
            }
        })?;
    Ok(())
}

fn serve(channels: VideoChannels, surface: &IoSurfaceDevice) -> io::Result<()> {
    // A callback can run inside deliver() before it returns a status. Never
    // block it on the guest posting more buffers or on the request thread.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(512);
    let channels = Arc::new(channels);
    let writer = channels.clone();
    let replies = thread::Builder::new()
        .name("pvg-video-rx".into())
        .spawn(move || {
            for msg in rx {
                if video::send(&writer.replies, &msg).is_err() {
                    writer.shutdown();
                    return;
                }
            }
        })?;
    // A decoder that outlives reset must not keep the reply thread alive.
    let sender = Arc::new(tx);
    let weak = Arc::downgrade(&sender);
    let sink = channels.clone();
    let device = VideoDevice::new(VideoDeviceConfig {
        iosurface_device: Some(surface.clone_ref()),
        send_to_guest: Some(Arc::new(move |msg| {
            let Some(tx) = weak.upgrade() else { return };
            if msg.len() > video::MAX_REPLY || tx.try_send(msg.to_vec()).is_err() {
                eprintln!("videotoolbox: callback exceeds buffer or queue limit");
                sink.shutdown();
            }
        })),
    });
    device.start();
    let result = requests(&channels, &device);
    drop(sender);
    channels.shutdown();
    device.reset();
    let _ = replies.join();
    result
}

fn requests(channels: &VideoChannels, device: &VideoDevice) -> io::Result<()> {
    let mut data = Vec::new();
    loop {
        video::receive(&channels.requests, &mut data, video::MAX_REQUEST)?;
        let status = device.deliver(&data);
        (&channels.requests).write_all(&status.to_le_bytes())?;
    }
}
