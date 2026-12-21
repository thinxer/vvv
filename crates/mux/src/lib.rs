//! Per-viewer desktop switching shared by Apple Screen Sharing and RDP.
//! Preview captures and memory samples are shared. A selected guest uses the normal bridge
//! path, with its own seat membership, input sender, audio and clipboard.
mod discovery;
mod grid;
mod input;
mod memory;

pub const DEV_USER: &str = "user";
pub const DEV_PASSWORD: &str = "pass";

/// Signal readiness only after the protocol has bound its listening socket.
pub fn notify_listening(listen: std::net::SocketAddr) {
    if let Some(notify) = vvv::systemd::SdNotify::from_env() {
        notify.notify_ready(&format!("Listening on {listen}"));
    }
}

use anyhow::Result;
use cuda_scanout::{buffer::DmabufBuffer, overlay::CanvasPool};
use grid::{Grid, Renderer, Zoom};
use input::View;
pub use input::{Controls, TouchUpdate};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vvv_bridge_client::{
    Capture, GuestDisplay, InputSender, Screen, TouchDevice, ViewerSeat, start_view_updates,
};
use vvv_desktop::monotonic_now;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Guest {
    pub name: String,
    pub socket: PathBuf,
    pub shm: bool,
    pub max_fps: u32,
    pub supervisor_pid: i32,
}

struct Preview {
    capture: Capture,
    screen: Arc<Screen>,
    memory: Mutex<memory::Sampler>,
}

impl Preview {
    fn sample(&self, guest: &Guest, now: Instant) -> memory::Memory {
        guest
            .socket
            .parent()
            .map_or_else(memory::Memory::default, |dir| {
                self.memory.lock().unwrap().sample(dir, now)
            })
    }
}

pub struct Mux {
    discover: Box<dyn Fn() -> Result<Vec<Guest>> + Send + Sync>,
    previews: Mutex<HashMap<Guest, Weak<Preview>>>,
}

impl Mux {
    pub fn new(discover: impl Fn() -> Result<Vec<Guest>> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            discover: Box::new(discover),
            previews: Default::default(),
        })
    }

    fn preview(&self, guest: &Guest) -> Result<Arc<Preview>> {
        let mut previews = self.previews.lock().unwrap();
        previews.retain(|_, v| v.strong_count() > 0);
        if let Some(existing) = previews.get(guest).and_then(Weak::upgrade)
            && !existing.capture.finished()
        {
            return Ok(existing);
        }
        let screen = Arc::new(Screen::default());
        // No local viewer joins this seat. Receiving scanouts cannot promote
        // a preview, change the guest's resolution or take clipboard ownership.
        let capture = Capture::preview(&guest.socket, guest.shm, screen.clone())?;
        let p = Arc::new(Preview {
            screen,
            capture,
            memory: Mutex::default(),
        });
        previews.insert(guest.clone(), Arc::downgrade(&p));
        Ok(p)
    }
}

/// Owned by one protocol connection. No worker or preview subscription is
/// started until the protocol activates the viewer.
pub struct Desktop {
    pub screen: Arc<Screen>,
    pub seat: Arc<ViewerSeat>,
    pub input: InputSender,
    pub touch: Arc<TouchDevice>,
    pub display: Arc<GuestDisplay>,
    pub controls: Arc<Controls>,
    mux: Arc<Mux>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Desktop {
    pub fn new(mux: Arc<Mux>) -> Self {
        let screen = Arc::new(Screen::for_viewer());
        let input = InputSender::new();
        let display = Arc::new(GuestDisplay::new(
            screen.clone(),
            input.clone(),
            vvv_desktop::MAX_REFRESH_HZ,
        ));
        Self {
            screen,
            seat: Arc::default(),
            touch: Arc::new(TouchDevice::new(input.clone())),
            input,
            display,
            controls: Arc::default(),
            mux,
            worker: Mutex::default(),
        }
    }

    pub fn activate(&self) -> Result<()> {
        let mut handle = self.worker.lock().unwrap();
        if handle.is_some() {
            return Ok(());
        }
        start_view_updates(&self.screen, &self.seat)?;
        let worker = Worker {
            screen: self.screen.clone(),
            input: self.input.clone(),
            seat: self.seat.clone(),
            mux: self.mux.clone(),
            controls: self.controls.clone(),
            display: self.display.clone(),
        };
        *handle = Some(
            thread::Builder::new()
                .name("mux-viewer".into())
                .spawn(move || worker.run())?,
        );
        Ok(())
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.controls.state.lock().unwrap().stop = true;
        self.controls.wake.notify_all();
        if let Some(worker) = self.worker.lock().unwrap().take() {
            let _ = worker.join();
        }
    }
}

struct Worker {
    display: Arc<GuestDisplay>,
    screen: Arc<Screen>,
    input: InputSender,
    seat: Arc<ViewerSeat>,
    mux: Arc<Mux>,
    controls: Arc<Controls>,
}

impl Worker {
    fn run(self) {
        let mut outgoing = None;
        loop {
            self.screen.reset_source(grid::pointer());
            let Some((guest, zoom)) = self.picker(outgoing.take()) else {
                return;
            };
            match self.attach(&guest, zoom) {
                Ok(last) => outgoing = last.map(|frame| (guest, Arc::new(frame))),
                Err(e) => tracing::warn!(guest=%guest.name,"cannot attach guest: {e:#}"),
            };
            // Discard any scanout received between stopping presentation and EOF.
            self.screen.take_guest();
            // Capture has joined its receive thread and detached clipboard, seat and input.
            let mut state = self.controls.state.lock().unwrap();
            state.reset_after_guest();
            state.layout = self.seat.local_layout().or(state.layout);
            state.painted = None;
            state.guests.clear();
            state.grid = Default::default();
            if state.stop {
                return;
            }
        }
    }

    fn zoom(&self, zoom: &Zoom, opening: bool) {
        let mut pool = CanvasPool::default();
        self.animate(zoom.size(), opening, |t| zoom.frame(&mut pool, t).map(Some));
    }

    fn animate(
        &self,
        size: (u16, u16),
        opening: bool,
        mut paint: impl FnMut(f32) -> Result<Option<DmabufBuffer>>,
    ) {
        const DURATION: Duration = Duration::from_millis(200);
        const STEP: Duration = Duration::from_nanos(1_000_000_000 / 60);
        let start = Instant::now();
        loop {
            let elapsed = start.elapsed();
            let t = (elapsed.as_secs_f32() / DURATION.as_secs_f32()).min(1.);
            let state = self.controls.state.lock().unwrap();
            if state.stop || state.size() != size || (!opening && t >= 1.) {
                return;
            }
            drop(state);
            match paint(if opening { t } else { 1. - t }) {
                Ok(Some(frame)) => self.screen.publish(frame, monotonic_now()),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("skipping zoom: {e:#}");
                    return;
                }
            }
            if t >= 1. {
                return;
            }
            // Drop missed steps instead of making slow encoders stretch the animation.
            let deadline = start + (elapsed + STEP).min(DURATION);
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
    }

    fn attach(&self, guest: &Guest, zoom: Option<Zoom>) -> Result<Option<DmabufBuffer>> {
        anyhow::ensure!((self.mux.discover)()?.contains(guest), "session ended");
        let capture = Capture::connect_once(
            &guest.socket,
            guest.shm,
            self.screen.clone(),
            self.input.clone(),
            self.seat.clone(),
            guest.max_fps,
        )?;
        tracing::info!(guest=%guest.name,"mux connected");
        let c = &self.controls;
        let initial = c.state.lock().unwrap().layout;
        // SeatJoin precedes the resize, so the bridge can gate it on ownership.
        // The viewer canvas also works when the guest keeps its existing size.
        let resize = |layout: vvv_desktop::DisplayLayout| {
            let layout = layout.with_refresh_hz(layout.refresh_hz.min(guest.max_fps));
            if let Err(e) = self.display.replay_layout(layout) {
                tracing::warn!(guest=%guest.name, "could not request guest resize: {e:#}");
            }
        };
        if let Some(layout) = initial {
            resize(layout);
        }
        if let Some(zoom) = zoom {
            self.zoom(&zoom, true);
        }
        let mut state = c.state.lock().unwrap();
        if let Some(layout) = state.layout.filter(|_| state.layout != initial) {
            resize(layout);
        }
        self.screen.show_guest()?;
        state.previous = Some(guest.clone());
        state.transitioning = false;
        while state.attached().is_some() && !state.stop && !capture.finished() {
            // A stationary hand may send no more reports until it lifts.
            let mut timeout = Duration::from_millis(200);
            if let Some(deadline) = state.hold_deadline() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    tracing::debug!("mux touch hold completed");
                    break;
                }
                timeout = timeout.min(remaining);
            }
            state = c.wake.wait_timeout(state, timeout).unwrap().0;
        }
        state.switch_to(View::Grid);
        drop(state);
        self.seat.reset_inputs();
        let last = self.screen.take_guest();
        drop(capture);
        tracing::info!(guest=%guest.name,"mux disconnected");
        Ok(last)
    }

    // Animate the same card and caption in both directions. Keep only
    // the expanded guest's subscription once the other cards recede.
    fn expand_card(
        &self,
        grid: &Grid,
        guests: &[Guest],
        focus: usize,
        previews: &HashMap<Guest, Arc<Preview>>,
    ) {
        let mut small = Grid::new(grid.size, guests.len(), focus);
        small.hints = grid.hints;
        let visible = &guests[small.first..small.first + small.cards.len()];
        let frames: Vec<_> = visible
            .iter()
            .map(|g| {
                let f = previews.get(g)?.screen.next_frame(0, Duration::ZERO)?;
                Some((f.seq, f.buffer))
            })
            .collect();
        let now = Instant::now();
        let memory: Vec<_> = visible
            .iter()
            .map(|g| {
                previews
                    .get(g)
                    .map_or_else(memory::Memory::default, |p| p.sample(g, now))
            })
            .collect();
        let mut renderer = Renderer::default();
        self.animate(grid.size, grid.expanded, |t| {
            renderer.render(&small.expansion(focus, t), guests, focus, &frames, &memory)
        });
    }

    fn opening_zoom(
        &self,
        state: &input::State,
        guest: &Guest,
        preview: Option<&Arc<Preview>>,
    ) -> Option<Zoom> {
        let index = state.guests.iter().position(|g| g == guest)?;
        let tile = *state
            .grid
            .previews
            .get(index.checked_sub(state.grid.first)?)?;
        let background = self.screen.next_frame(0, Duration::ZERO)?.buffer;
        let desktop = preview?.screen.next_frame(0, Duration::ZERO)?.buffer;
        // The first GPU preview may have arrived just after the placeholder
        // grid. Never read it back for zoom.
        if desktop.is_gpu() && !background.is_gpu() {
            return None;
        }
        let zoom = Zoom {
            background: (*background).clone(),
            desktop,
            tile,
        };
        (zoom.size() == state.grid.size).then_some(zoom)
    }

    fn picker(
        &self,
        mut outgoing: Option<(Guest, Arc<DmabufBuffer>)>,
    ) -> Option<(Guest, Option<Zoom>)> {
        let mut next_scan = Instant::now();
        let mut previews = HashMap::<Guest, Arc<Preview>>::new();
        let mut interests = HashMap::new();
        let mut renderer = Renderer::default();
        let mut pressed_at = None;
        let c = &self.controls;
        loop {
            let start = Instant::now();
            let scan = if start >= next_scan {
                next_scan = start + Duration::from_secs(1);
                match (self.mux.discover)() {
                    Ok(mut guests) => {
                        guests.sort_by(|a, b| a.name.cmp(&b.name));
                        Some(guests)
                    }
                    Err(e) => {
                        tracing::warn!("cannot list sessions: {e:#}");
                        None
                    }
                }
            } else {
                None
            };
            let (grid, guests, focus, view, confirm, animate, interval) = {
                let mut state = c.state.lock().unwrap();
                if state.stop {
                    return None;
                }
                let countdown = if state.transitioning {
                    None
                } else {
                    state.tick_preview(start)
                };
                // A tap may begin and end between two renders. Keep the old
                // layout until its pressed state has actually been published.
                let confirm = state.transitioning && state.grid.pressed.is_some();
                let expanded = state.grid.expanded;
                if !confirm {
                    if let View::Open(guest) = &state.view {
                        let zoom = self.opening_zoom(&state, guest, previews.get(guest));
                        return Some((guest.clone(), zoom));
                    }
                    if let View::Observe(guest) = &state.view
                        && (state.hold_deadline().is_some_and(|d| d <= start)
                            || previews.get(guest).is_some_and(|p| p.capture.finished()))
                    {
                        state.switch_to(View::Grid);
                    }
                    if let Some(guests) = scan {
                        state.update(guests);
                    } else {
                        state.reflow();
                    }
                }
                let animate = expanded != state.grid.expanded
                    && !state.guests.is_empty()
                    && state.painted == Some(state.size());
                let interval = if state.grid.expanded {
                    let fps = state
                        .layout
                        .map_or(60, |l| l.refresh_hz)
                        .min(state.guests[state.focus].max_fps)
                        .max(1);
                    Duration::from_nanos(1_000_000_000 / u64::from(fps))
                } else {
                    Duration::from_millis(100)
                };
                let interval = countdown.map_or(interval, |d| d.min(interval));
                state.dirty = false;
                (
                    state.grid.clone(),
                    state.guests.clone(),
                    state.focus,
                    state.view.clone(),
                    confirm,
                    animate,
                    interval,
                )
            };
            let visible = &guests[grid.first..grid.first + grid.cards.len()];
            // An arrow, swipe or page change may select a guest without a
            // current preview. Revalidate its supervisor before connecting.
            if grid.expanded
                && !confirm
                && !previews.contains_key(&guests[focus])
                && !(self.mux.discover)().is_ok_and(|list| list.contains(&guests[focus]))
            {
                let mut state = c.state.lock().unwrap();
                if state.view == view {
                    state.switch_to(View::Grid);
                }
                next_scan = Instant::now();
                continue;
            }
            if animate && grid.expanded {
                self.expand_card(&grid, &guests, focus, &previews);
            }
            interests.retain(|g, _| {
                visible.contains(g) && previews.get(g).is_some_and(|p| !p.capture.finished())
            });
            // An observed capture that ends mid-animation must bring us
            // back to the grid on the next tick, even if the name is reused.
            previews.retain(|guest, p| {
                visible.contains(guest) && (grid.expanded || !p.capture.finished())
            });
            for guest in visible {
                if !previews.contains_key(guest) {
                    match self.mux.preview(guest) {
                        Ok(p) => {
                            previews.insert(guest.clone(), p);
                        }
                        Err(e) => {
                            tracing::debug!(guest=%guest.name,"preview unavailable: {e:#}");
                            continue;
                        }
                    }
                }
                let interest = interests
                    .entry(guest.clone())
                    .or_insert_with(|| previews[guest].capture.watch());
                if let Err(e) = interest.request() {
                    tracing::debug!(guest=%guest.name,"preview request failed: {e:#}");
                }
            }
            let mut frames: Vec<_> = visible
                .iter()
                .map(|guest| {
                    let screen = &previews.get(guest)?.screen;
                    let frame = screen.next_frame(0, Duration::ZERO)?;
                    Some((frame.seq, frame.buffer))
                })
                .collect();
            // Give all newly opened previews a shared, short deadline so
            // the other desktops can fade in behind the departing one.
            if let Some((previous, _)) = &outgoing {
                let deadline = start + Duration::from_millis(35);
                for (guest, frame) in visible.iter().zip(&mut frames) {
                    if guest != previous
                        && frame.is_none()
                        && let Some(p) = previews.get(guest)
                    {
                        *frame = p
                            .screen
                            .next_frame(0, deadline.saturating_duration_since(Instant::now()))
                            .map(|f| (f.seq, f.buffer));
                    }
                }
            }
            let returning = outgoing.as_ref().and_then(|(guest, frame)| {
                let i = visible.iter().position(|g| g == guest)?;
                frames[i] = Some((u64::MAX, frame.clone()));
                Some((grid.previews[i], frame.clone()))
            });
            if grid.expanded && !confirm && !previews.contains_key(&guests[focus]) {
                let mut state = c.state.lock().unwrap();
                if state.view == view {
                    state.switch_to(View::Grid);
                }
                next_scan = Instant::now();
                continue;
            }
            if animate && !grid.expanded {
                self.expand_card(&grid, &guests, focus, &previews);
            }
            let memory: Vec<_> = visible
                .iter()
                .map(|guest| {
                    previews
                        .get(guest)
                        .map_or_else(memory::Memory::default, |p| p.sample(guest, start))
                })
                .collect();
            match renderer.render(&grid, &guests, focus, &frames, &memory) {
                Ok(Some(buffer)) => {
                    if let Some((tile, desktop)) = returning {
                        self.zoom(
                            &Zoom {
                                background: buffer.clone(),
                                desktop,
                                tile,
                            },
                            false,
                        );
                    }
                    outgoing = None;
                    let mut state = c.state.lock().unwrap();
                    if state.size() != grid.size {
                        renderer = Renderer::default();
                        continue;
                    }
                    self.screen.publish(buffer, monotonic_now());
                    state.painted = Some(grid.size);
                    if grid.pressed != pressed_at.map(|(target, _)| target) {
                        pressed_at = grid.pressed.map(|target| (target, Instant::now()));
                    }
                    c.wake.notify_all();
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("cannot render session grid: {e:#}"),
            }
            drop(frames);
            let mut state = c.state.lock().unwrap();
            if state.view != view || state.size() != grid.size || state.stop {
                continue;
            }
            if confirm {
                if let Some((_, since)) = pressed_at {
                    let delay = Duration::from_millis(80).saturating_sub(since.elapsed());
                    state = c
                        .wake
                        .wait_timeout_while(state, delay, |s| !s.stop)
                        .unwrap()
                        .0;
                }
                state.grid.pressed = None;
                state.grid.progress = 0;
                continue;
            }
            state.transitioning = false;
            let delay = interval.saturating_sub(start.elapsed());
            let _wait = c
                .wake
                .wait_timeout_while(state, delay, |s| !s.dirty && !s.stop)
                .unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grid::PAGE;
    use std::os::fd::AsFd;
    use std::{
        io::{Read, Write},
        os::unix::net::{UnixListener, UnixStream},
    };
    use vvv_bridge_proto::protocol;

    struct Bridge {
        guest: Guest,
        listener: UnixListener,
    }

    impl Bridge {
        fn new(name: &str) -> Result<Self> {
            let dir = PathBuf::from("target");
            std::fs::create_dir_all(&dir)?;
            let socket = dir.join(format!("mux-{}-{}.sock", std::process::id(), name));
            let listener = UnixListener::bind(&socket)?;
            listener.set_nonblocking(true)?;
            Ok(Self {
                listener,
                guest: Guest {
                    name: name.into(),
                    socket,
                    shm: true,
                    max_fps: 60,
                    supervisor_pid: 2,
                },
            })
        }

        fn connect(&self, color: [u8; 4], joined: bool) -> Result<UnixStream> {
            let mut stream = until(|| self.listener.accept().ok().map(|v| v.0));
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let role = if joined {
                protocol::Subscription::Viewer
            } else {
                protocol::Subscription::Preview
            };
            let mut sub = [0; 8];
            stream.read_exact(&mut sub)?;
            assert_eq!(sub.as_slice(), protocol::subscribe(role).bytes);
            if joined {
                let mut header = [0; 8];
                stream.read_exact(&mut header)?;
                let (tag, _, len) = protocol::decode_header(&header)?;
                assert_eq!(tag, protocol::TAG_SEAT_JOIN);
                stream.read_exact(&mut vec![0; len])?;
            } else {
                expect_request(&mut stream, protocol::PreviewRequest::Replay)?;
            }
            frame(&mut stream, color)?;
            Ok(stream)
        }
    }

    fn expect_request(stream: &mut UnixStream, request: protocol::PreviewRequest) -> Result<()> {
        let mut msg = [0; 8];
        stream.read_exact(&mut msg)?;
        assert_eq!(msg.as_slice(), protocol::next_frame(request).bytes);
        Ok(())
    }

    fn preview_closed(stream: &UnixStream) -> Result<()> {
        // Previews may only send demand changes. In particular no seat or input.
        while let Some((tag, _, payload, fd)) = protocol::read_frame(stream.as_fd())? {
            assert_eq!(tag, protocol::TAG_NEXT_FRAME);
            assert!(payload.is_empty() && fd.is_none());
        }
        Ok(())
    }

    fn frame(stream: &mut UnixStream, color: [u8; 4]) -> Result<()> {
        let fd = vvv_bridge_proto::shm::LeasePool::default()
            .publish(&color.repeat(64 * 64))?
            .unwrap();
        protocol::send_msg_blocking(stream.as_fd(), protocol::leased_frame(3, 64, 64, 1, fd))?;
        Ok(())
    }

    impl Drop for Bridge {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.guest.socket);
        }
    }

    fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(Instant::now() < deadline, "mux transition timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[tokio::test]
    async fn shared_preview_retains_a_lease_through_the_last_render() -> Result<()> {
        use rustix::fs::{MemfdFlags, memfd_create};
        use std::{fs::File, os::fd::AsFd};
        use vvv_bridge_proto::shm;

        let bridge = Bridge::new("lease")?;
        let mux = Mux::new(|| Ok(Vec::new()));
        let preview = mux.preview(&bridge.guest)?;
        let observer = mux.preview(&bridge.guest)?;
        assert!(Arc::ptr_eq(&preview, &observer));
        let mut stream = until(|| bridge.listener.accept().ok().map(|v| v.0));
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut sub = [0; 8];
        stream.read_exact(&mut sub)?;
        assert_eq!(
            sub.as_slice(),
            protocol::subscribe(protocol::Subscription::Preview).bytes
        );
        let demand = preview.capture.watch();
        demand.request()?;
        expect_request(&mut stream, protocol::PreviewRequest::Replay)?;

        let mut owner = File::from(memfd_create(
            "preview",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        let pixels = [10, 20, 30, 255].repeat(64 * 64);
        owner.write_all(&pixels)?;
        shm::seal(&owner)?;
        protocol::send_msg_blocking(
            stream.as_fd(),
            protocol::leased_frame(3, 64, 64, 1, shm::lend(&owner)?),
        )?;
        let image = until(|| preview.screen.next_frame(0, Duration::ZERO));
        let deferred = image.buffer.as_ref().clone();
        demand.request()?;
        expect_request(&mut stream, protocol::PreviewRequest::Next)?;
        frame(&mut stream, [0; 4])?;
        until(|| observer.screen.next_frame(image.seq, Duration::ZERO));
        drop(image);
        drop(demand);
        drop(preview);
        drop(observer);
        preview_closed(&stream)?;
        assert!(!shm::released(&owner));
        deferred.with_read(|p| assert_eq!(p.bytes(), pixels))?;
        drop(deferred);
        assert!(shm::released(&owner));
        Ok(())
    }

    #[tokio::test]
    async fn space_can_select_a_new_page_before_its_first_preview() -> Result<()> {
        let bridge = Bridge::new("page")?;
        let mut guests: Vec<_> = (0..PAGE)
            .map(|i| Guest {
                name: i.to_string(),
                ..bridge.guest.clone()
            })
            .collect();
        guests.push(bridge.guest.clone());
        let list = guests.clone();
        let desktop = Desktop::new(Mux::new(move || Ok(list.clone())));
        let c = &desktop.controls;
        c.state.lock().unwrap().update(guests);
        for code in [109, 57] {
            c.key(code, true);
            c.key(code, false);
        }
        desktop.activate()?;
        let preview = bridge.connect([0; 4], false)?;
        until(|| {
            let s = c.state.lock().unwrap();
            (s.view == View::Observe(bridge.guest.clone()) && !s.transitioning).then_some(())
        });
        drop(desktop);
        preview_closed(&preview)?;
        Ok(())
    }

    #[tokio::test]
    async fn observing_shares_live_frames_and_never_attaches_until_open() -> Result<()> {
        let bridge = Bridge::new("observe")?;
        let guest = bridge.guest.clone();
        let mux = Mux::new(move || Ok(vec![guest.clone()]));
        let desktop = Desktop::new(mux.clone());
        let viewer = desktop.seat.join("RDP", || {}, |_| {});
        let controls = &desktop.controls;
        desktop.activate()?;
        let mut preview = bridge.connect([0, 0, 255, 255], false)?;
        let grid = Desktop::new(mux.clone());
        grid.activate()?;
        until(|| {
            let shared = mux.previews.lock().unwrap();
            (shared.get(&bridge.guest)?.strong_count() == 2).then_some(())
        });
        let wait_view = |view: View| {
            until(|| {
                let state = controls.state.lock().unwrap();
                (state.view == view && !state.transitioning).then_some(())
            })
        };
        let press = |key| {
            assert!(controls.key(key, true));
            assert!(controls.key(key, false));
        };
        press(57);
        wait_view(View::Observe(bridge.guest.clone()));
        assert!(controls.handles_input() && controls.current_guest().is_none());
        assert!(desktop.screen.viewport().is_none());
        // A controller joining and leaving cannot promote a preview.
        let primary = protocol::SeatMemberWire {
            global_id: 1,
            conn_id: 1,
            client_viewer_id: 1,
            protocol: protocol::SeatProtocol::Apple,
            preferred: None,
        };
        preview.write_all(&protocol::encode_seat_state(2, false, &[primary]).bytes)?;
        preview.write_all(&protocol::encode_seat_state(2, false, &[]).bytes)?;
        let old = desktop.screen.next_frame(0, Duration::ZERO).unwrap();
        expect_request(&mut preview, protocol::PreviewRequest::Next)?;
        frame(&mut preview, [0, 255, 0, 255])?;
        let next = until(|| desktop.screen.next_frame(old.seq, Duration::ZERO));
        next.buffer.with_read(|p| {
            let offset = 360 * p.stride + 640 * 4;
            assert_eq!(&p.bytes()[offset..offset + 3], &[0, 255, 0]);
        })?;
        let size = (640, 480);
        assert!(
            controls
                .layout(vvv_desktop::DisplayLayout::from_rdp(size, None))
                .is_none()
        );
        assert_eq!(desktop.screen.size(), size);
        assert!(desktop.screen.viewport().is_none());
        assert!(controls.pointer(320, 240, Some(true), None));
        assert!(controls.pointer(20, 20, Some(false), None));
        assert!(controls.interrupt());
        press(30);
        desktop.seat.clipboard.grab(viewer.id(), 1);
        press(1);
        wait_view(View::Grid);
        assert!(grid.controls.current_guest().is_none());
        assert_eq!(
            mux.previews.lock().unwrap()[&bridge.guest].strong_count(),
            2
        );
        drop(grid);
        let button = controls.state.lock().unwrap().grid.previews[0];
        for down in [true, false] {
            assert!(controls.pointer(button.x as i32 + 5, button.y as i32 + 5, None, Some(down)));
        }
        wait_view(View::Observe(bridge.guest.clone()));
        let open = controls.state.lock().unwrap().grid.previews[0];
        for down in [true, false] {
            assert!(controls.pointer(open.x as i32 + 5, open.y as i32 + 5, Some(down), None));
        }
        // The shared preview closes without joining the seat.
        preview_closed(&preview)?;
        let _selected = bridge.connect([255, 0, 0, 255], true)?;
        assert_eq!(until(|| controls.current_guest()), bridge.guest);
        Ok(())
    }

    #[tokio::test]
    async fn observe_hold_eof_and_replacement_return_to_grid() -> Result<()> {
        let bridge = Bridge::new("observe-exit")?;
        let guest = Arc::new(Mutex::new(bridge.guest.clone()));
        let discover = guest.clone();
        let desktop = Desktop::new(Mux::new(move || Ok(vec![discover.lock().unwrap().clone()])));
        let _viewer = desktop.seat.join("Apple", || {}, |_| {});
        let c = &desktop.controls;
        desktop.activate()?;
        let preview = bridge.connect([0; 4], false)?;
        let observe = || {
            until(|| {
                let s = c.state.lock().unwrap();
                (!s.transitioning && s.view == View::Grid && s.painted.is_some()).then_some(())
            });
            c.key(57, true);
            c.key(57, false);
            until(|| {
                let s = c.state.lock().unwrap();
                (!s.transitioning && matches!(s.view, View::Observe(_))).then_some(())
            });
        };
        observe();
        let fingers = [1, 2, 3].map(|id| vvv_bridge_client::TouchContact { id, x: 100, y: 100 });
        assert!(c.touch(fingers, TouchUpdate::Snapshot));
        until(|| (c.state.lock().unwrap().view == View::Grid).then_some(()));
        assert!(c.touch([], TouchUpdate::Snapshot));
        observe();
        let open = c.state.lock().unwrap().grid.previews[0];
        for down in [true, false] {
            assert!(c.pointer(open.x as i32 + 5, open.y as i32 + 5, None, Some(down)));
        }
        observe();
        guest.lock().unwrap().supervisor_pid += 1;
        for down in [true, false] {
            assert!(c.pointer(open.x as i32 + 5, open.y as i32 + 5, Some(down), None));
        }
        preview_closed(&preview)?;
        let replacement = bridge.connect([1; 4], false)?;
        observe();
        assert!(c.current_guest().is_none());
        replacement.shutdown(std::net::Shutdown::Write)?;
        preview_closed(&replacement)?;
        let _new_preview = bridge.connect([2; 4], false)?;
        until(|| {
            let state = c.state.lock().unwrap();
            (state.view == View::Grid && !state.transitioning).then_some(())
        });
        assert!(c.current_guest().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_skips_previews_and_revalidates_the_running_guest() -> Result<()> {
        let bridge = Bridge::new("resume")?;
        let guest = bridge.guest.clone();
        let mux = Mux::new(move || Ok(vec![guest.clone()]));
        let first = Desktop::new(mux.clone());
        let viewer = first.seat.join("RDP", || {}, |_| {});
        first.activate()?;
        let _preview = bridge.connect([0; 4], false)?;
        assert!(first.controls.current_guest().is_none());
        first.controls.key(28, true);
        let _selected = bridge.connect([1; 4], true)?;
        let selected = until(|| first.controls.current_guest());
        drop(viewer);
        drop(first);

        let next = Desktop::new(mux.clone());
        let _viewer = next.seat.join("RDP", || {}, |_| {});
        next.controls.resume(selected.clone());
        next.activate()?;
        // The first bridge connection must send SeatJoin, unlike a preview.
        let _resumed = bridge.connect([2; 4], true)?;
        assert_eq!(until(|| next.controls.current_guest()), selected);
        assert_eq!(until(|| next.screen.viewport()).guest, (64, 64));
        for _ in 0..3 {
            next.controls.key(1, true);
            next.controls.key(1, false);
        }
        assert!(next.controls.current_guest().is_none());
        let _preview = bridge.connect([3; 4], false)?;
        drop(next);

        let stale = Desktop::new(mux);
        let _viewer = stale.seat.join("RDP", || {}, |_| {});
        stale.controls.resume(Guest {
            supervisor_pid: selected.supervisor_pid + 1,
            ..selected
        });
        stale.activate()?;
        let _preview = bridge.connect([4; 4], false)?;
        until(|| stale.controls.state.lock().unwrap().painted);
        assert!(stale.controls.current_guest().is_none());
        assert!(stale.screen.viewport().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn viewers_share_a_preview_but_choose_independently() -> Result<()> {
        let bridge = Bridge::new("shared")?;
        let guest = bridge.guest.clone();
        let mux = Mux::new(move || Ok(vec![guest.clone()]));
        let first = Desktop::new(mux.clone());
        let second = Desktop::new(mux);
        let _viewer = first.seat.join("RDP", || {}, |_| {});
        first.activate()?;
        let mut preview = bridge.connect([0, 0, 255, 255], false)?;
        second.activate()?;
        until(|| {
            let shared = first.mux.previews.lock().unwrap();
            (shared.get(&bridge.guest)?.strong_count() == 2).then_some(())
        });
        assert!(first.controls.key(28, true));
        let _selected = bridge.connect([255, 0, 0, 255], true)?;
        until(|| (!first.controls.handles_input()).then_some(()));
        assert!(first.controls.key(28, false));
        assert!(second.controls.handles_input());
        let old = until(|| second.screen.next_frame(0, Duration::ZERO));
        expect_request(&mut preview, protocol::PreviewRequest::Next)?;
        frame(&mut preview, [0, 255, 0, 255])?;
        until(|| second.screen.next_frame(old.seq, Duration::ZERO));
        assert_eq!(until(|| first.screen.viewport()).guest, (64, 64));
        assert_eq!(first.screen.size(), (1280, 720));
        for key in [15, 28] {
            assert!(second.controls.key(key, true));
            assert!(second.controls.key(key, false));
        }
        assert!(second.controls.disconnect_requested());
        assert!(!first.controls.disconnect_requested());
        drop(second);
        preview_closed(&preview)?;
        assert!(!first.controls.handles_input());
        Ok(())
    }

    #[tokio::test]
    async fn stationary_hold_returns_to_grid_without_another_report() -> Result<()> {
        let bridge = Bridge::new("hold")?;
        let guest = bridge.guest.clone();
        let desktop = Desktop::new(Mux::new(move || Ok(vec![guest.clone()])));
        let _viewer = desktop.seat.join("RDP", || {}, |_| {});
        let controls = &desktop.controls;
        desktop.activate()?;
        let _preview = bridge.connect([0, 0, 255, 255], false)?;
        assert!(controls.key(28, true));
        assert!(controls.key(28, false));
        let mut selected = bridge.connect([255, 0, 0, 255], true)?;
        until(|| (!controls.handles_input()).then_some(()));
        let fingers = [1, 2, 3, 4].map(|id| {
            vvv_bridge_client::TouchContact::from_pixel(
                id,
                540 + i32::from(id) * 40,
                360,
                (1280, 720),
            )
        });
        let start = Instant::now();
        assert!(!controls.touch(fingers, TouchUpdate::Snapshot));
        assert_eq!(selected.read(&mut [0; 1])?, 0);
        assert!(start.elapsed() >= Duration::from_millis(800));
        let _new_preview = bridge.connect([0, 0, 255, 255], false)?;
        until(|| (!controls.state.lock().unwrap().transitioning).then_some(()));
        assert!(controls.handles_input());
        assert!(controls.touch([fingers[0]], TouchUpdate::Snapshot));
        assert!(controls.touch([], TouchUpdate::Snapshot));
        assert_eq!(controls.state.lock().unwrap().view, View::Grid);
        let start = Instant::now();
        assert!(controls.touch([fingers[0]], TouchUpdate::Snapshot));
        until(|| {
            let s = controls.state.lock().unwrap();
            (s.grid.expanded && !s.transitioning).then_some(())
        });
        assert!(start.elapsed() >= Duration::from_millis(450));
        assert!(controls.touch([], TouchUpdate::Snapshot));
        assert_eq!(
            controls.state.lock().unwrap().view,
            View::Observe(bridge.guest.clone())
        );
        Ok(())
    }

    #[tokio::test]
    async fn previews_switch_and_guest_eof_preserve_the_viewer() -> Result<()> {
        let a = Bridge::new("alpha")?;
        let b = Bridge::new("beta")?;
        let guests = vec![b.guest.clone(), a.guest.clone()];
        let desktop = Desktop::new(Mux::new(move || Ok(guests.clone())));
        let controls = &desktop.controls;
        let viewer = desktop.seat.join("RDP", || {}, |_| {});
        desktop.activate()?;
        let red = [0, 0, 255, 255];
        let blue = [255, 0, 0, 255];
        let mut preview_a = a.connect(red, false)?;
        let mut preview_b = b.connect(blue, false)?;
        let grid = until(|| {
            let s = controls.state.lock().unwrap();
            (s.grid.cards.len() == 2).then(|| s.grid.clone())
        });
        let tile = |index: usize, expected: [u8; 4]| {
            let r = grid.previews[index];
            until(|| {
                let f = desktop.screen.next_frame(0, Duration::ZERO)?;
                f.buffer
                    .with_read(|p| {
                        let offset = p.stride * (r.y + r.height / 2) as usize
                            + 4 * (r.x + r.width / 2) as usize;
                        (p.bytes().get(offset..offset + 4) == Some(expected.as_slice()))
                            .then_some(())
                    })
                    .unwrap()
            });
        };
        tile(0, red);
        tile(1, blue);
        expect_request(&mut preview_a, protocol::PreviewRequest::Next)?;
        frame(&mut preview_a, blue)?;
        tile(0, blue);
        let click = grid.previews[0];
        for down in [true, false] {
            assert!(controls.pointer(click.x as i32, click.y as i32, Some(down), None));
        }
        let mut selected_a = a.connect(red, true)?;
        // All preview sockets closed without sending even a SeatJoin.
        for p in [&mut preview_a, &mut preview_b] {
            preview_closed(p)?;
        }
        assert_eq!(until(|| desktop.screen.viewport()).guest, (64, 64));
        assert_eq!(desktop.screen.size(), (1280, 720));
        // A remote primary gates guest input, but the local viewer must
        // still be able to switch away without requesting control.
        let members = [
            protocol::SeatMemberWire {
                global_id: 1,
                conn_id: 1,
                client_viewer_id: 1,
                protocol: protocol::SeatProtocol::Apple,
                preferred: None,
            },
            protocol::SeatMemberWire {
                global_id: 2,
                conn_id: 2,
                client_viewer_id: viewer.id(),
                protocol: protocol::SeatProtocol::Rdp,
                preferred: None,
            },
        ];
        selected_a.write_all(&protocol::encode_seat_state(2, false, &members).bytes)?;
        until(|| viewer.observing().then_some(()));
        assert!(viewer.input(|| ()).is_none());
        for _ in 0..3 {
            controls.key(1, true);
            controls.key(1, false);
        }
        assert_eq!(selected_a.read(&mut [0; 1])?, 0);
        let _a = a.connect(red, false)?;
        let _b = b.connect(blue, false)?;
        until(|| (!controls.state.lock().unwrap().transitioning).then_some(()));
        tile(1, blue);
        assert!(viewer.is_primary());
        // A fourth Esc must not reopen the guest we just left.
        assert!(controls.key(1, true));
        assert!(controls.key(1, false));
        assert_eq!(controls.state.lock().unwrap().view, View::Grid);
        assert!(controls.key(3, true));
        let selected_b = b.connect(blue, true)?;
        assert!(controls.key(3, false));
        assert_eq!(until(|| desktop.screen.viewport()).guest, (64, 64));
        assert_eq!(desktop.screen.size(), (1280, 720));
        drop(selected_b);
        until(|| {
            let state = controls.state.lock().unwrap();
            (state.view == View::Grid
                && !state.transitioning
                && desktop.screen.viewport().is_none())
            .then_some(())
        });
        assert_eq!(desktop.screen.size(), (1280, 720));
        Ok(())
    }
}
