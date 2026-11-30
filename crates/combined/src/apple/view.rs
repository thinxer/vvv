use crate::{Screen, resize::GuestDisplay};
use anyhow::Result;
use apple_screen_sharing::{rfb::Config, server::ExternalScreen};
use cuda_scanout::buffer::DmabufBuffer;
use std::sync::{Arc, Mutex};
use vvv_session::{Viewer, ViewerSeat};
pub(super) fn configure_apple_seat(
    cfg: &mut Config,
    display: Arc<GuestDisplay>,
    seat: Arc<ViewerSeat>,
) {
    let apple_seat = seat.clone();
    let make_input = cfg.input.take().expect("guest input initialized");
    let apple_display = display.clone();
    cfg.viewer_slot = Some(Default::default());
    cfg.input = Some(Arc::new(move |w, h| {
        let sink = Arc::new(Mutex::new(make_input(w, h)?));
        let reset = sink.clone();
        let resize = apple_display.clone();
        let viewer = Arc::new(apple_seat.join(
            "Apple",
            move || {
                if let Err(e) = reset.lock().unwrap().release_all() {
                    tracing::warn!("releasing Apple input: {e:#}");
                }
            },
            move |layout| {
                if let Err(e) = resize.apply_layout(layout) {
                    tracing::warn!("Apple resize: {e:#}");
                }
            },
        ));
        *apple_display.viewer.lock().unwrap() = Arc::downgrade(&viewer);
        Ok(Box::new(AppleInput { viewer, sink }))
    }));
}

use apple_screen_sharing::input::{InputSink, ScrollEvent};

struct AppleInput {
    viewer: Arc<Viewer>,
    sink: Arc<Mutex<Box<dyn InputSink>>>,
}

impl InputSink for AppleInput {
    fn key(&mut self, down: bool, sym: u32, code: Option<u16>) -> Result<()> {
        self.viewer
            .input(|| self.sink.lock().unwrap().key(down, sym, code))
            .unwrap_or(Ok(()))
    }
    fn pointer(&mut self, x: i32, y: i32, buttons: u8) -> Result<()> {
        let send = || {
            self.viewer
                .pointer(7, buttons & 7, (x, y), || {
                    self.sink.lock().unwrap().pointer(x, y, buttons)
                })
                .unwrap_or(Ok(()))
        };
        // Taking control can synchronously hotplug the guest display. Let Tokio
        // keep accepting CUDA scanouts while crosvm waits for their completion.
        if buttons & 1 != 0 && cuda_scanout::overlay::Stamp::hit(x, y) {
            tokio::task::block_in_place(send)
        } else {
            send()
        }
    }
    fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
        self.viewer
            .input(|| self.sink.lock().unwrap().scroll(event))
            .unwrap_or(Ok(()))
    }
    fn set_extent(&mut self, w: u32, h: u32) {
        self.sink.lock().unwrap().set_extent(w, h);
    }
    fn set_input_source(&mut self, _: &str) -> Result<()> {
        Ok(())
    }
    fn release_all(&mut self) -> Result<()> {
        self.viewer
            .input(|| self.sink.lock().unwrap().release_all())
            .unwrap_or(Ok(()))
    }
}

#[derive(Default)]
struct AppleObserverCache {
    canvas: Option<cuda_scanout::overlay::ObserverCanvas>,
    last: Option<(
        u64,
        (u16, u16),
        Option<(u64, (i32, i32))>,
        Arc<DmabufBuffer>,
    )>,
}

pub struct AppleView {
    screen: Arc<Screen>,
    cache: Mutex<AppleObserverCache>,
}
impl AppleView {
    pub fn new(screen: Arc<Screen>) -> Self {
        Self {
            screen,
            cache: Default::default(),
        }
    }
    fn canvas(&self, guest: (u16, u16)) -> Option<(u16, u16)> {
        self.screen.views.get()?.borrow().apple_canvas(guest)
    }
}
impl ExternalScreen<DmabufBuffer> for AppleView {
    fn display(&self) -> apple_screen_sharing::rfb::AppliedDisplay {
        self.screen.apple_display(self.size())
    }
    fn size(&self) -> (u16, u16) {
        let guest = self.screen.size();
        self.canvas(guest).unwrap_or(guest)
    }
    fn refresh_hz(&self) -> u32 {
        self.screen.refresh_hz()
    }
    fn frame_updates(&self) -> Option<apple_screen_sharing::source::FrameUpdates> {
        Some(self.screen.frame_updates())
    }
    fn last_input_elapsed(&self) -> Option<std::time::Duration> {
        self.screen.last_input_elapsed()
    }
    fn next_frame(
        &self,
        after: u64,
        timeout: std::time::Duration,
    ) -> Option<vvv_desktop::Frame<DmabufBuffer>> {
        let mut frame = self.screen.next_frame(after, timeout)?;
        let mut cache = self.cache.lock().unwrap();
        let Some(canvas_size) = self.canvas((frame.buffer.width as u16, frame.buffer.height as u16))
        else {
            *cache = Default::default();
            return Some(frame);
        };
        let cursor = self
            .screen
            .views
            .get()
            .filter(|v| v.borrow().apple_observing())
            .and_then(|_| self.screen.seat.get())
            .and_then(|seat| seat.observer_cursor.lock().unwrap().clone());
        let cursor_key = cursor.as_ref().map(|c| c.key());
        if let Some((seq, size, prev_cursor, buffer)) = &cache.last
            && (*seq, *size, *prev_cursor) == (frame.seq, canvas_size, cursor_key)
        {
            frame.buffer = buffer.clone();
        } else {
            let fitted = if frame.buffer.is_gpu() {
                let need_new = cache
                    .canvas
                    .as_ref()
                    .is_none_or(|c| c.size() != canvas_size);
                if need_new {
                    cache.canvas = match cuda_scanout::overlay::ObserverCanvas::new(
                        canvas_size.0,
                        canvas_size.1,
                    ) {
                        Ok(c) => Some(c),
                        Err(e) => {
                            tracing::warn!("allocating Apple observer canvas: {e:#}");
                            return None;
                        }
                    };
                }
                let canvas = cache.canvas.as_mut().unwrap();
                if let Err(e) = frame
                    .buffer
                    .with_gpu_source(|src, badge| canvas.fit(src, badge, cursor.as_ref()))
                    .transpose()
                {
                    tracing::warn!("fitting Apple view: {e:#}");
                    return None;
                }
                Arc::new(DmabufBuffer::from_fitted(canvas.frame().clone()))
            } else {
                cache.canvas = None;
                match frame
                    .buffer
                    .fitted_cpu(canvas_size.0, canvas_size.1, cursor.as_ref())
                {
                    Ok(b) => Arc::new(b),
                    Err(e) => {
                        tracing::warn!("fitting Apple view: {e:#}");
                        return None;
                    }
                }
            };
            cache.last = Some((frame.seq, canvas_size, cursor_key, fitted.clone()));
            frame.buffer = fitted;
        }
        frame.damage = vec![apple_screen_sharing::encode::Rect {
            x: 0,
            y: 0,
            width: canvas_size.0.into(),
            height: canvas_size.1.into(),
        }];
        Some(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use apple_screen_sharing::source::CursorImage;
    use std::time::Duration;

    #[tokio::test]
    async fn idle_observer_cursor_moves_and_clears_on_handoff() -> Result<()> {
        let screen = Arc::new(Screen::default());
        let seat = Arc::new(ViewerSeat::default());
        crate::desktop::start_view_updates(&screen, &seat)?;
        let size = (320, 200);
        screen.publish(
            DmabufBuffer::from_bgrx(size.0, size.1, vec![0; 320 * 200 * 4])?,
            apple_screen_sharing::capture::monotonic_now(),
        );
        let rdp = seat.join("RDP", || {}, |_| {});
        let apple = seat.join("Apple", || {}, |_| {});
        let view = AppleView::new(screen.clone());
        screen.cursor.lock().unwrap().replace(Arc::new(CursorImage {
            serial: 17,
            width: 1,
            height: 1,
            hotspot: (0, 0),
            pixels: vec![0xff123456],
        }));
        let mut after = 0;
        for (old, new) in [(100usize, 120usize), (120, 180)] {
            screen.set_pointer((new as i32, 100));
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    if let Some(f) = view.next_frame(after, Duration::ZERO) {
                        after = f.seq;
                        if f.buffer
                            .with_read(|g| {
                                let i = 100 * g.stride;
                                g.bytes()[i + new * 4..i + new * 4 + 3] == [0x56, 0x34, 0x12]
                                    && g.bytes()[i + old * 4..i + old * 4 + 3] == [0; 3]
                            })
                            .unwrap()
                        {
                            break;
                        }
                    }
                }
            })
            .await?;
        }
        apple.pointer(1, 1, (20, 20), || {});
        assert!(rdp.observing());
        let f = view.next_frame(0, Duration::ZERO).unwrap();
        f.buffer
            .with_read(|g| assert_eq!(&g.bytes()[100 * g.stride + 180 * 4..][..3], &[0; 3]))?;
        Ok(())
    }
}
