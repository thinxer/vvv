//! Shared guest scanout, presentation and observer updates.
use crate::resize;
use anyhow::Result;
use cuda_scanout::buffer::DmabufBuffer;
use std::{
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use vvv_bridge_proto::InputSender;
use vvv_desktop::{CursorImage, DisplayLayout, Frame, Rect, monotonic_now};
use vvv_session::{ViewerSeat, Views};

type Badge = ((&'static str, usize), Arc<cuda_scanout::overlay::Stamp>);

struct Scanout {
    badge: Option<Badge>,
    seq: u64,
    captured: Duration,
    buffer: Arc<DmabufBuffer>,
}

impl Scanout {
    fn badge_near(&self, pos: Option<(i32, i32)>) -> bool {
        self.badge.as_ref().is_some_and(|(_, s)| {
            !s.avoids(self.buffer.width as usize, self.buffer.height as usize, pos)
        })
    }
}

pub struct Screen {
    pub preferred_layout: Mutex<Option<DisplayLayout>>,
    observer_motion: Arc<tokio::sync::Notify>,
    pub views: OnceLock<tokio::sync::watch::Receiver<Views>>,
    pub seat: OnceLock<Arc<ViewerSeat>>,
    pub output: OnceLock<Weak<dyn DesktopOutput>>,
    pub cursor: Mutex<Option<Arc<CursorImage>>>,
    pub pointer_position: Mutex<Option<(i32, i32)>>,
    pub configured_size: Mutex<(u16, u16)>,
    pub display_dpi: AtomicU32,
    pub display_refresh_hz: AtomicU32,
    frame_seq: tokio::sync::watch::Sender<u64>,
    pub(crate) displays: Mutex<resize::Handoff>,
    pub(crate) display_changed: Condvar,
    latest: Mutex<Option<Scanout>>,
    changed: Condvar,
    pub last_input: Mutex<Option<Instant>>,
    pub audio: vvv_desktop::AudioHub,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            preferred_layout: Mutex::new(None),
            observer_motion: Arc::new(tokio::sync::Notify::new()),
            views: OnceLock::new(),
            seat: OnceLock::new(),
            output: OnceLock::new(),
            cursor: Mutex::new(None),
            pointer_position: Mutex::new(None),
            configured_size: Mutex::new((1280, 720)),
            display_dpi: AtomicU32::new(96),
            display_refresh_hz: AtomicU32::new(vvv_desktop::DEFAULT_REFRESH_HZ),
            frame_seq: tokio::sync::watch::channel(0).0,
            displays: Mutex::new(resize::Handoff::default()),
            display_changed: Condvar::new(),
            latest: Mutex::new(None),
            changed: Condvar::new(),
            last_input: Mutex::new(None),
            audio: vvv_desktop::AudioHub::new(),
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.observer_motion.notify_one();
    }
}

impl Screen {
    /// Update pointer position from a local primary viewer and notify sibling streamers if observing.
    pub fn set_pointer_local(&self, pos: (i32, i32), bridge: &InputSender) {
        let changed = self.pointer_position.lock().unwrap().replace(pos) != Some(pos);
        if changed {
            self.notify_observers();
            if self
                .views
                .get()
                .is_some_and(|v| v.borrow().status().is_some())
            {
                let _ = bridge.pointer_pos(pos.0, pos.1);
            }
        }
    }

    /// Update pointer position locally (used by tests or remote `PrimaryPointer` updates).
    pub fn set_pointer(&self, pos: (i32, i32)) {
        if self.pointer_position.lock().unwrap().replace(pos) != Some(pos) {
            self.notify_observers();
        }
    }

    pub fn notify_observers(&self) {
        if self
            .views
            .get()
            .is_some_and(|v| v.borrow().status().is_some())
        {
            self.observer_motion.notify_one();
        }
    }

    pub(crate) fn set_configured_size(&self, width: u32, height: u32) {
        if let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height))
            && w > 0
            && h > 0
        {
            *self.configured_size.lock().unwrap() = (w, h);
        }
    }

    pub fn size_or_configured(&self) -> (u16, u16) {
        let actual = self.size();
        if actual == (0, 0) {
            *self.configured_size.lock().unwrap()
        } else {
            actual
        }
    }

    pub(crate) fn commit(&self, id: u32, buffer: DmabufBuffer, captured: Duration) {
        let mut handoff = self.displays.lock().unwrap();
        if !handoff.accepts(id, buffer.width, buffer.height) {
            return;
        }
        let prev_size = self.size();
        let new_size = (buffer.width as u16, buffer.height as u16);
        *self.configured_size.lock().unwrap() = new_size;
        self.publish(buffer, captured);
        if handoff.active != Some(id) || new_size != prev_size {
            handoff.active = Some(id);
            self.display_changed.notify_all();
        }
    }

    pub fn remove_scanout(&self, id: u32) {
        let mut handoff = self.displays.lock().unwrap();
        if handoff.active == Some(id) {
            handoff.active = None;
        }
    }

    pub(crate) fn reset_scanouts(&self) {
        self.displays.lock().unwrap().active = None;
    }

    pub fn publish(&self, buffer: DmabufBuffer, captured: Duration) {
        let mut latest = self.latest.lock().unwrap();
        let (buffer, badge) = {
            let desired = self.views.get().and_then(|r| r.borrow().status());
            let previous = latest.as_ref().and_then(|f| f.badge.as_ref());
            let badge = desired.map(|key| {
                let stamp = previous
                    .filter(|(old, _)| *old == key)
                    .map(|(_, s)| s.clone())
                    .unwrap_or_else(|| {
                        Arc::new(cuda_scanout::overlay::Stamp::status(key.0, key.1))
                    });
                let pointer = *self.pointer_position.lock().unwrap();
                let stamp = if stamp.avoids(buffer.width as usize, buffer.height as usize, pointer)
                {
                    stamp
                } else {
                    Arc::new(stamp.next_clear_corner(
                        buffer.width as usize,
                        buffer.height as usize,
                        pointer,
                    ))
                };
                (key, stamp)
            });
            let buffer = Arc::new(buffer.with_badge(badge.as_ref().map(|(_, s)| s.clone())));
            if let Some(output) = self.output.get().and_then(|r| r.upgrade()) {
                output.publish_frame(&buffer);
            }
            (buffer, badge)
        };
        let seq = latest.as_ref().map_or(1, |s| s.seq + 1);
        *latest = Some(Scanout {
            seq,
            captured,
            buffer,
            badge,
        });
        self.frame_seq.send_replace(seq);
        self.changed.notify_all();
    }

    pub fn refresh_hz(&self) -> u32 {
        self.display_refresh_hz.load(Ordering::Acquire)
    }

    pub fn set_refresh_hz(&self, hz: u32) {
        let hz = hz.clamp(vvv_desktop::MIN_REFRESH_HZ, vvv_desktop::MAX_REFRESH_HZ);
        self.display_refresh_hz.store(hz, Ordering::Release);
        if let Some(output) = self.output.get().and_then(|r| r.upgrade()) {
            output.set_refresh_hz(hz);
        }
    }

    pub fn frame_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.frame_seq.subscribe()
    }

    pub fn last_input_elapsed(&self) -> Option<Duration> {
        self.last_input.lock().unwrap().map(|t| t.elapsed())
    }

    pub fn size(&self) -> (u16, u16) {
        self.latest
            .lock()
            .unwrap()
            .as_ref()
            .map_or((0, 0), |s| (s.buffer.width as u16, s.buffer.height as u16))
    }

    pub fn next_frame(&self, after: u64, timeout: Duration) -> Option<Frame<DmabufBuffer>> {
        let (latest, _) = self
            .changed
            .wait_timeout_while(self.latest.lock().unwrap(), timeout, |latest| {
                latest.as_ref().is_none_or(|s| s.seq == after)
            })
            .unwrap();
        let Scanout {
            seq,
            captured,
            buffer,
            ..
        } = latest.as_ref()?;
        if *seq == after {
            return None;
        }
        let now = Instant::now();
        Some(Frame {
            seq: *seq,
            buffer: buffer.clone(),
            damage: vec![Rect {
                x: 0,
                y: 0,
                width: buffer.width,
                height: buffer.height,
            }],
            presented: (after != 0 && *seq != after).then_some(*captured),
            requested_at: now,
            ready_at: now,
        })
    }

    pub fn push_audio(&self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        self.audio.push_s16le(sample_rate, channels, pcm);
        if let Some(output) = self.output.get().and_then(|r| r.upgrade()) {
            output.publish_audio(sample_rate, channels, pcm);
        }
    }

    pub fn attach_output(&self, output: Arc<dyn DesktopOutput>) -> Result<()> {
        let _handoff = self.displays.lock().unwrap();
        self.output
            .set(Arc::downgrade(&output))
            .map_err(|_| anyhow::anyhow!("duplicate desktop output"))?;
        output.set_refresh_hz(self.refresh_hz());
        if let Some(latest) = self.latest.lock().unwrap().as_ref() {
            output.publish_frame(&latest.buffer);
        }
        if let Some(cursor) = self.cursor.lock().unwrap().as_deref() {
            output.publish_cursor(Some(cursor));
        }
        Ok(())
    }
}

pub trait DesktopOutput: Send + Sync {
    fn publish_frame(&self, buffer: &Arc<DmabufBuffer>);
    fn publish_cursor(&self, cursor: Option<&CursorImage>);
    fn publish_audio(&self, sample_rate: u32, channels: u16, pcm: &[u8]);
    fn refresh_views(&self);
    fn set_refresh_hz(&self, hz: u32);
}

pub fn start_view_updates(screen: &Arc<Screen>, seat: &Arc<ViewerSeat>) -> Result<()> {
    screen
        .seat
        .set(seat.clone())
        .map_err(|_| anyhow::anyhow!("duplicate viewer seat"))?;
    let mut updates = seat.subscribe();
    screen
        .views
        .set(updates.clone())
        .map_err(|_| anyhow::anyhow!("duplicate view subscription"))?;
    let weak = Arc::downgrade(screen);
    let motion = screen.observer_motion.clone();
    let cursor_seat = seat.clone();
    tokio::spawn(async move {
        let mut next_motion = tokio::time::Instant::now();
        loop {
            let roles_changed = tokio::select! {
                res = updates.changed() => {
                    if res.is_err() {
                        break;
                    }
                    true
                }
                _ = motion.notified() => {
                    tokio::time::sleep_until(next_motion).await;
                    let hz = weak
                        .upgrade()
                        .map_or(vvv_desktop::DEFAULT_REFRESH_HZ, |s| s.refresh_hz());
                    next_motion = tokio::time::Instant::now()
                        + Duration::from_secs_f64(1.0 / f64::from(hz.max(1)));
                    false
                }
            };
            let Some(screen) = weak.upgrade() else { break };
            let _handoff = screen.displays.lock().unwrap();
            let mut latest = screen.latest.lock().unwrap();
            let Some(last) = latest.as_mut() else {
                continue;
            };
            let views = updates.borrow().clone();
            let desired = views.status();
            let position = *screen.pointer_position.lock().unwrap();
            let near = last.badge_near(position);
            let changed = {
                let shape = screen.cursor.lock().unwrap();
                let mut current = cursor_seat.observer_cursor.lock().unwrap();
                let previous = current.as_ref().map(|c| c.key());
                match (shape.as_ref(), position) {
                    (Some(s), Some(pos)) if desired.is_some() && s.serial != 0 => {
                        if let Some(c) = current.as_mut().filter(|c| c.serial == s.serial) {
                            c.position = pos;
                        } else {
                            *current = Some(cuda_scanout::overlay::ObserverCursor {
                                position: pos,
                                hotspot: s.hotspot,
                                width: s.width,
                                height: s.height,
                                pixels: s.pixels.clone().into(),
                                serial: s.serial,
                            });
                        }
                    }
                    _ => *current = None,
                }
                previous != current.as_ref().map(|c| c.key())
            };
            if !roles_changed && !near {
                if changed && views.observing_protocol("Apple") {
                    last.seq += 1;
                    last.captured = monotonic_now();
                    screen.frame_seq.send_replace(last.seq);
                    screen.changed.notify_all();
                }
                if changed
                    && views.observing_protocol("RDP")
                    && let Some(output) = screen.output.get().and_then(|r| r.upgrade())
                {
                    output.refresh_views();
                }
                continue;
            }
            if !near && desired == last.badge.as_ref().map(|(key, _)| *key) {
                last.seq += 1;
                if let Some(output) = screen.output.get().and_then(|r| r.upgrade()) {
                    output.refresh_views();
                }
                screen.frame_seq.send_replace(last.seq);
                screen.changed.notify_all();
            } else {
                let base = last.buffer.without_badge();
                drop(latest);
                screen.publish(base, monotonic_now());
            }
        }
    });
    Ok(())
}
