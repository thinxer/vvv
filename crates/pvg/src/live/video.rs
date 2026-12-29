//! AppleVideoToolboxParavirtualization. Only the immutable description of a
//! guest mapping crosses threads. All graphics objects stay on the MMIO thread.
use super::{ram::Ram, surface::Surface};
use crate::memory::Pages;
use anyhow::{Result, ensure};
use reims_vgpu_video_core::{
    backend::{Backend, DecoderBackend},
    device_memory::{DeviceMemory, GuestTarget, HostView, MemoryIdentity, MemoryLife},
    encoder_backend::EncoderBackend,
    fourcc::FourCc,
    host::{GuestSink, HostSession},
    runtime::StdRuntime,
    surfaces::{GuestSurface, MappingId, PlaneLayout, SurfaceError, SurfaceLayout, Surfaces},
};
use reims_vgpu_video_nvidia::{Gpu, GpuSelector, NvidiaDecoders, NvidiaEncoders};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, mpsc},
    thread,
};
use vvv_pvg_proto::video::{self, VideoChannels};

struct Mapping {
    life: MemoryLife,
    layout: SurfaceLayout,
    size: usize,
    pages: Pages,
    read_only: bool,
}

impl DeviceMemory for Mapping {
    fn identity(&self) -> MemoryIdentity {
        self.life.identity()
    }

    fn length(&self) -> usize {
        self.size
    }

    fn host_view(&self) -> Result<HostView, SurfaceError> {
        // The CUDA registration can outlive the mapper entry. Keep its
        // ordered page alias alive until the driver's unregister completes.
        let view = self
            .pages
            .map()
            .map_err(|e| SurfaceError::Unreachable(e.to_string()))?;
        Ok(HostView {
            first: view.base(),
            size: view.len(),
            offset: 0,
            hold: Box::new(Mutex::new(view)),
        })
    }
}

struct Hold(Arc<Mapping>);

impl GuestSurface for Hold {
    fn layout(&self) -> SurfaceLayout {
        self.0.layout.clone()
    }

    fn device_memory(&self) -> Option<&dyn DeviceMemory> {
        (!self.0.read_only).then_some(self.0.as_ref())
    }

    fn source_memory(&self) -> Option<&dyn DeviceMemory> {
        Some(self.0.as_ref())
    }

    fn write(&self, _: &mut dyn FnMut(&mut [u8])) -> Result<(), SurfaceError> {
        Err(SurfaceError::Unreachable("device access only".into()))
    }
}

#[derive(Default)]
pub(super) struct Registry(Mutex<BTreeMap<u32, Arc<Mapping>>>);

impl Registry {
    pub fn map(&self, ram: &Ram, id: u32, s: &Surface, dimensions: [(u64, u64); 2]) -> Result<()> {
        ensure!(
            id != 0 && s.planes.len() == 2 && !s.pages.is_empty(),
            "not a guest video surface"
        );
        let planes = s
            .planes
            .iter()
            .zip(dimensions)
            .map(|(&(offset, pitch), (w, h))| {
                Ok(PlaneLayout {
                    offset: offset.try_into()?,
                    bytes_per_row: pitch.try_into()?,
                    width: w.try_into()?,
                    height: h.try_into()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let layout = SurfaceLayout {
            pixel_format: FourCc(s.format),
            width: s.width.try_into()?,
            height: s.height.try_into()?,
            bytes_per_row: s.stride.try_into()?,
            planes,
        };
        ensure!(
            layout.width != 0
                && layout.height != 0
                && layout.planes[0].width >= layout.width
                && layout.planes[1].width >= layout.width.div_ceil(2),
            "bad video plane dimensions"
        );
        let mapping = Arc::new(Mapping {
            life: MemoryLife::new(),
            layout,
            size: s.size.try_into()?,
            pages: ram.backing(s.pages.clone())?,
            read_only: s.read_only,
        });
        // Validate offsets, pitches, heights and non-overlap against the
        // allocation size, not the rounded-up last page.
        GuestTarget::new(&mapping.layout, mapping.as_ref()).map_err(anyhow::Error::msg)?;
        self.0.lock().unwrap().insert(id, mapping);
        Ok(())
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    pub fn unmap(&self, id: u32) -> bool {
        let mut table = self.0.lock().unwrap();
        if table.get(&id).is_some_and(|m| Arc::strong_count(m) > 1) {
            return false;
        }
        table.remove(&id);
        true
    }
}

impl Surfaces for Registry {
    fn retain(&self, MappingId(id): MappingId) -> Result<Box<dyn GuestSurface>, SurfaceError> {
        let key = u32::try_from(id).map_err(|_| SurfaceError::Unknown(id))?;
        let mapping = self
            .0
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or(SurfaceError::Unknown(id))?;
        Ok(Box::new(Hold(mapping)))
    }
}

struct VideoLog;
impl log::Log for VideoLog {
    fn enabled(&self, meta: &log::Metadata<'_>) -> bool {
        meta.level() <= log::Level::Info && meta.target().starts_with("reims_vgpu_video")
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("videotoolbox: {}", record.args());
        }
    }
    fn flush(&self) {}
}

pub(super) fn start(stream: &UnixStream) -> Result<Arc<Registry>> {
    if log::set_logger(&VideoLog).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let gpu = Arc::new(Gpu::open(&GpuSelector::parse(""))?);
    let mut backend = Backend::none(format!(
        "NVIDIA ({}, {})",
        gpu.info().name,
        gpu.info().pci_bus_id
    ));
    let decoders = NvidiaDecoders::new(gpu.clone(), &StdRuntime::shared());
    if !decoders.capabilities().is_empty() {
        backend.decoders = Some(Arc::new(decoders));
    }
    match NvidiaEncoders::new(gpu) {
        Ok(encoders) if !encoders.encoders().is_empty() => {
            backend.encoders = Some(Arc::new(encoders))
        }
        Ok(_) => {}
        Err(error) => eprintln!("videotoolbox: NVENC unavailable: {error}"),
    }
    ensure!(
        backend.decoders.is_some() || backend.encoders.is_some(),
        "no hardware video codecs"
    );
    eprintln!("videotoolbox: {}", backend.summary());
    let control = stream.try_clone()?;
    let registry = Arc::new(Registry::default());
    let surfaces = registry.clone();
    thread::Builder::new()
        .name("pvg-video".into())
        .spawn(move || {
            loop {
                match VideoChannels::accept(&control) {
                    Ok(Some(channels)) => {
                        if let Err(err) = serve(channels, surfaces.clone(), &backend)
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
    Ok(registry)
}

struct Replies {
    sender: mpsc::SyncSender<Vec<u8>>,
    channels: Arc<VideoChannels>,
}

impl GuestSink for Replies {
    fn send(&self, message: Vec<u8>) {
        // A callback can run synchronously inside deliver(). Never wait
        // for the guest to post buffers while it waits for a status.
        if message.len() > video::MAX_REPLY || self.sender.try_send(message).is_err() {
            eprintln!("videotoolbox: callback exceeds buffer or queue limit");
            self.channels.shutdown();
        }
    }
}

fn serve(channels: VideoChannels, surfaces: Arc<Registry>, backend: &Backend) -> io::Result<()> {
    let channels = Arc::new(channels);
    let (sender, rx) = mpsc::sync_channel::<Vec<u8>>(512);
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
    let sink = Arc::new(Replies {
        sender,
        channels: channels.clone(),
    });
    let session = HostSession::with_backend(StdRuntime::shared(), sink, surfaces, backend);
    let result = requests(&channels, &session);
    channels.shutdown();
    session.invalidate();
    session.complete_invalidate();
    drop(session);
    let _ = replies.join();
    result
}

fn requests(channels: &VideoChannels, session: &HostSession) -> io::Result<()> {
    let mut data = Vec::new();
    loop {
        video::receive(&channels.requests, &mut data, video::MAX_REQUEST)?;
        let status = session.deliver(&data);
        (&channels.requests).write_all(&status.to_le_bytes())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reims_vgpu_video_core::wire::message::{GuestUuid, Message, MessageFlags, MessageWriter};
    use std::time::Duration;

    #[test]
    fn session_answers_inline_queries_and_isolates_reset() -> Result<()> {
        let (control, listener) = UnixStream::pair()?;
        let surfaces = Arc::new(Registry::default());
        for id in [17, 18] {
            let client = VideoChannels::activate(&control)?;
            let server = VideoChannels::accept(&listener)?.unwrap();
            let surfaces = surfaces.clone();
            let worker = thread::spawn(move || serve(server, surfaces, &Backend::none("test")));
            for socket in [&client.requests, &client.replies] {
                socket.set_read_timeout(Some(Duration::from_secs(3)))?;
            }
            let mut query = MessageWriter::new(
                FourCc::new(*b"decs"),
                MessageFlags::GUEST_EXPECTS_REPLY,
                Some(GuestUuid::ZERO),
                id,
            );
            query.u32(FourCc::new(*b",ver"), 6);
            assert_ne!(client.request(b"malformed")?, 0);
            assert_eq!(client.request(&query.finish())?, 0);
            let mut reply = vec![];
            video::receive(&client.replies, &mut reply, video::MAX_REPLY)?;
            let header = Message::parse(&reply)?.header();
            assert_eq!(header.message_type, FourCc::new(*b"decs"));
            assert_eq!(header.flags, MessageFlags::REPLY_TO_GUEST);
            assert_eq!(header.reply_id, id);
            client.shutdown();
            assert_eq!(
                worker.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
        Ok(())
    }
}
