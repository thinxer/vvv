//! All joined viewers receive frames. Only the primary may affect the guest.
use crate::clipboard::ClipboardHub;
use std::sync::{Arc, Condvar, Mutex};
use vvv_desktop::DisplayLayout;

type Action = Arc<dyn Fn() + Send + Sync>;
type Resize = Arc<dyn Fn(DisplayLayout) + Send + Sync>;

/// Optional IPC sink synchronizing this process's `ViewerSeat` with `vvv-bridge`.
pub trait SeatRemote: Send + Sync {
    fn join(&self, client_viewer_id: u64, protocol: &'static str);
    fn leave(&self, client_viewer_id: u64);
    fn layout(&self, client_viewer_id: u64, layout: DisplayLayout);
    fn take_control(&self, client_viewer_id: u64);
    fn hdr(&self, _client_viewer_id: u64, _enabled: bool) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteMember {
    pub global_id: u64,
    pub is_self: bool,
    pub client_viewer_id: u64,
    pub protocol: &'static str,
    pub preferred: Option<DisplayLayout>,
}

struct Member {
    id: u64,
    global_id: Option<u64>,
    protocol: &'static str,
    release: Action,
    resize: Resize,
    preferred: Option<DisplayLayout>,
    hdr: Option<bool>,
    held: u8,
    suppressed: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewEntry {
    local_id: Option<u64>,
    protocol: &'static str,
    preferred: Option<DisplayLayout>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    next_action: u64,
    promotion: Option<u64>,
    remote_promoting: bool,
    remote: Option<Arc<dyn SeatRemote>>,
    edr_capable: bool,
    // Authoritative cross-process ordering when `remote` is active; otherwise derived from `members`.
    entries: Vec<ViewEntry>,
    has_remote_snapshot: bool,
    members: Vec<Member>,
}

// Callers keep their synchronous return values and may borrow their input sinks.
// Reserve in seat decision order; wait and run callbacks after unlocking the seat.
#[derive(Default)]
struct Dispatcher {
    serving: Mutex<u64>,
    changed: Condvar,
}

struct Turn<'a>(&'a Dispatcher);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.serving.lock().unwrap() += 1;
        self.0.changed.notify_all();
    }
}

impl Dispatcher {
    fn run<T>(&self, ticket: u64, action: impl FnOnce() -> T) -> T {
        drop(
            self.changed
                .wait_while(self.serving.lock().unwrap(), |current| *current != ticket)
                .unwrap(),
        );
        let _turn = Turn(self);
        action()
    }
}

impl State {
    fn reserve(&mut self) -> u64 {
        let ticket = self.next_action;
        self.next_action += 1;
        ticket
    }

    fn effective_entries(&self) -> Vec<ViewEntry> {
        if self.remote.is_some() && self.has_remote_snapshot {
            self.entries.clone()
        } else {
            self.members
                .iter()
                .map(|m| ViewEntry {
                    local_id: Some(m.id),
                    protocol: m.protocol,
                    preferred: m.preferred,
                })
                .collect()
        }
    }

    fn local_primary_id(&self) -> Option<u64> {
        self.effective_entries().first().and_then(|e| e.local_id)
    }

    fn effective_index(&self, local_id: u64) -> Option<usize> {
        self.effective_entries()
            .iter()
            .position(|e| e.local_id == Some(local_id))
    }
}

#[derive(Default)]
pub struct ViewerSeat {
    state: Mutex<State>,
    actions: Dispatcher,
    views: tokio::sync::watch::Sender<Views>,
    pub observer_cursor: Mutex<Option<vvv_desktop::ObserverCursor>>,
    pub clipboard: ClipboardHub,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Views {
    entries: Vec<ViewEntry>,
    promoting: bool,
}

impl Views {
    /// A mux seat has exactly one local member, even while observing a
    /// primary connected through another streamer.
    pub(crate) fn local_view(&self) -> ((u16, u16), bool) {
        let local = self
            .entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.local_id.is_some());
        let size = local
            .and_then(|(_, e)| e.preferred)
            .map_or((1280, 720), |l| l.backing);
        (size, local.is_some_and(|(index, _)| index != 0))
    }

    pub fn status(&self) -> Option<(&'static str, usize)> {
        (self.entries.len() > 1).then(|| (self.entries[0].protocol, self.entries.len()))
    }
    fn canvas(&self, index: usize, guest: (u16, u16)) -> Option<(u16, u16)> {
        (index != 0 || self.promoting)
            .then(|| self.entries[index].preferred.map_or(guest, |layout| layout.backing))
    }
    pub fn observing_protocol(&self, protocol: &str) -> bool {
        self.entries.iter().skip(1).any(|v| v.protocol == protocol)
    }
    pub fn canvas_for(&self, protocol: &str, guest: (u16, u16)) -> Option<(u16, u16)> {
        self.entries
            .iter()
            .position(|v| v.protocol == protocol)
            .and_then(|i| self.canvas(i, guest))
    }
}

pub struct Viewer {
    seat: Arc<ViewerSeat>,
    id: u64,
}

impl ViewerSeat {
    /// An observer can resize its own canvas without a guest resize callback.
    pub fn local_layout(&self) -> Option<DisplayLayout> {
        let state = self.state.lock().unwrap();
        state.members.first()?.preferred
    }

    /// Drain queued handoffs and reset local input engines between bridges.
    /// Disconnecting the old socket also releases the bridge's physical keys.
    pub fn reset_inputs(&self) {
        let mut state = self.state.lock().unwrap();
        let releases: Vec<_> = state
            .members
            .iter_mut()
            .map(|member| {
                member.global_id = None;
                member.held = 0;
                member.suppressed = 0;
                member.release.clone()
            })
            .collect();
        let ticket = state.reserve();
        drop(state);
        self.actions.run(ticket, || {
            for release in releases {
                release();
            }
        });
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Views> {
        self.views.subscribe()
    }

    fn publish(&self, state: &State) {
        self.views.send_replace(Views {
            promoting: state.promotion.is_some() || state.remote_promoting,
            entries: state.effective_entries(),
        });
    }

    /// Attach or replace the bridge remote link and replay any currently joined local viewers.
    pub fn attach_remote(&self, remote: Arc<dyn SeatRemote>) {
        let replay: Vec<(u64, &'static str, Option<DisplayLayout>)> = {
            let mut state = self.state.lock().unwrap();
            state.remote = Some(remote.clone());
            state.edr_capable = false;
            if !state.has_remote_snapshot {
                state.has_remote_snapshot = true;
                state.entries = state
                    .members
                    .iter()
                    .map(|m| ViewEntry {
                        local_id: Some(m.id),
                        protocol: m.protocol,
                        preferred: m.preferred,
                    })
                    .collect();
            }
            state
                .members
                .iter()
                .map(|m| (m.id, m.protocol, m.preferred))
                .collect()
        };
        for (id, protocol, preferred) in replay {
            remote.join(id, protocol);
            if let Some(layout) = preferred {
                remote.layout(id, layout);
            }
        }
    }

    // A mux viewer may negotiate HDR before selecting a guest. Replay its
    // preference only after this bridge advertises a switchable display.
    pub(crate) fn set_edr_capable(&self, capable: bool) {
        let mut state = self.state.lock().unwrap();
        if state.edr_capable == capable {
            return;
        }
        state.edr_capable = capable;
        if capable && let Some(remote) = &state.remote {
            for member in &state.members {
                if let Some(hdr) = member.hdr {
                    remote.hdr(member.id, hdr);
                }
            }
        }
    }

    pub fn detach_remote(&self) {
        self.clipboard.detach();
        let mut state = self.state.lock().unwrap();
        state.remote = None;
        state.has_remote_snapshot = false;
        state.remote_promoting = false;
        state.entries.clear();
        self.publish(&state);
    }

    /// Apply an authoritative `SeatState` broadcast from `vvv-bridge`.
    /// Any local release or layout replay callbacks run asynchronously off the caller's thread
    /// so the bridge capture loop never blocks waiting for a guest resize scanout.
    pub fn apply_remote_state(self: &Arc<Self>, promoting: bool, remote_members: &[RemoteMember]) {
        let mut state = self.state.lock().unwrap();
        let prev_local_primary = state.local_primary_id();
        state.has_remote_snapshot = true;
        state.remote_promoting = promoting;

        let mut next_entries = Vec::with_capacity(remote_members.len());
        for rm in remote_members {
            if rm.is_self {
                let Some(local) = state.members.iter_mut().find(|m| m.id == rm.client_viewer_id)
                else {
                    // Viewer already left locally while `SeatState` was in flight.
                    continue;
                };
                local.global_id = Some(rm.global_id);
                let preferred = local.preferred.or(rm.preferred);
                next_entries.push(ViewEntry {
                    local_id: Some(local.id),
                    protocol: local.protocol,
                    preferred,
                });
            } else {
                next_entries.push(ViewEntry {
                    local_id: None,
                    protocol: rm.protocol,
                    preferred: rm.preferred,
                });
            }
        }
        // Preserve optimistic visibility for any brand-new local viewer whose `SeatJoin` is still in flight.
        for local in &state.members {
            if !next_entries.iter().any(|e| e.local_id == Some(local.id)) {
                next_entries.push(ViewEntry {
                    local_id: Some(local.id),
                    protocol: local.protocol,
                    preferred: local.preferred,
                });
            }
        }
        state.entries = next_entries;
        let next_local_primary = state.local_primary_id();

        if prev_local_primary == next_local_primary {
            self.publish(&state);
            return;
        }

        let release = prev_local_primary.and_then(|old_id| {
            let m = state.members.iter_mut().find(|m| m.id == old_id)?;
            m.suppressed = m.held;
            Some(m.release.clone())
        });
        let promoted_resize = next_local_primary.and_then(|new_id| {
            let m = state.members.iter_mut().find(|m| m.id == new_id)?;
            m.suppressed = m.held;
            let disp_id = m.global_id.unwrap_or(m.id);
            tracing::info!("{} viewer {} took control", m.protocol, disp_id);
            Some((m.resize.clone(), m.preferred))
        });

        let ticket = state.reserve();
        if promoted_resize.as_ref().is_some_and(|(_, pref)| pref.is_some()) {
            state.promotion = Some(ticket);
        }
        self.publish(&state);
        drop(state);

        let seat = self.clone();
        let _ = std::thread::Builder::new()
            .name("vvv-seat-handoff".into())
            .spawn(move || {
                seat.actions.run(ticket, || {
                    if let Some(rel) = release {
                        rel();
                    }
                    if let Some((resize, Some(layout))) = promoted_resize {
                        resize(layout);
                    }
                    let mut state = seat.state.lock().unwrap();
                    if state.promotion == Some(ticket) {
                        state.promotion = None;
                        seat.publish(&state);
                    }
                });
            });
    }

    pub fn join(
        self: &Arc<Self>,
        protocol: &'static str,
        release: impl Fn() + Send + Sync + 'static,
        resize: impl Fn(DisplayLayout) + Send + Sync + 'static,
    ) -> Viewer {
        let (id, remote) = {
            let mut state = self.state.lock().unwrap();
            state.next_id += 1;
            let id = state.next_id;
            let primary = state.effective_entries().is_empty();
            tracing::info!("{protocol} viewer {id} joined (primary={primary})");
            state.members.push(Member {
                id,
                global_id: None,
                protocol,
                release: Arc::new(release),
                resize: Arc::new(resize),
                preferred: None,
                hdr: None,
                held: 0,
                suppressed: 0,
            });
            if state.has_remote_snapshot {
                state.entries.push(ViewEntry {
                    local_id: Some(id),
                    protocol,
                    preferred: None,
                });
            }
            self.publish(&state);
            (id, state.remote.clone())
        };
        if let Some(remote) = remote {
            remote.join(id, protocol);
        }
        Viewer {
            seat: self.clone(),
            id,
        }
    }
}

impl ViewerSeat {
    fn handoff(&self, mut state: std::sync::MutexGuard<'_, State>, release: Option<Action>) {
        let resize = state.local_primary_id().and_then(|primary_id| {
            let m = state.members.iter().find(|m| m.id == primary_id)?;
            let disp_id = m.global_id.unwrap_or(m.id);
            tracing::info!("{} viewer {} took control", m.protocol, disp_id);
            Some((m.resize.clone(), m.preferred))
        });
        let ticket = state.reserve();
        state.promotion = Some(ticket);
        self.publish(&state);
        drop(state);
        self.actions.run(ticket, || {
            if let Some(release) = release {
                release();
            }
            if let Some((resize, Some(layout))) = resize {
                resize(layout);
            }
            let mut state = self.state.lock().unwrap();
            if state.promotion == Some(ticket) {
                state.promotion = None;
                self.publish(&state);
            }
        });
    }
}

impl Viewer {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_primary(&self) -> bool {
        self.seat
            .views
            .borrow()
            .entries
            .first()
            .is_some_and(|v| v.local_id == Some(self.id))
    }

    pub fn observing(&self) -> bool {
        self.seat
            .views
            .borrow()
            .entries
            .iter()
            .skip(1)
            .any(|v| v.local_id == Some(self.id))
    }

    pub fn canvas(&self, guest: (u16, u16)) -> Option<(u16, u16)> {
        let views = self.seat.views.borrow();
        views
            .entries
            .iter()
            .position(|v| v.local_id == Some(self.id))
            .and_then(|i| views.canvas(i, guest))
    }

    pub fn input<T>(&self, send: impl FnOnce() -> T) -> Option<T> {
        let mut state = self.seat.state.lock().unwrap();
        if state.local_primary_id() != Some(self.id) {
            return None;
        }
        let ticket = state.reserve();
        drop(state);
        Some(self.seat.actions.run(ticket, send))
    }

    /// Update the indicated physical button bits. Suppress the full takeover gesture,
    /// including repeats and its release. Wheel bits never participate in ownership.
    pub fn pointer<T>(
        &self,
        changed_mask: u8,
        down: u8,
        position: (i32, i32),
        send: impl FnOnce() -> T,
    ) -> Option<T> {
        let mut state = self.seat.state.lock().unwrap();
        let member_idx = state.members.iter().position(|m| m.id == self.id)?;
        let eff_idx = state.effective_index(self.id)?;
        let pressed = {
            let member = &mut state.members[member_idx];
            let pressed = down & changed_mask & !member.held;
            member.held = (member.held & !changed_mask) | (down & changed_mask);
            pressed
        };
        let suppressed = state.members[member_idx].suppressed & changed_mask != 0;
        state.members[member_idx].suppressed &= state.members[member_idx].held;

        if eff_idx != 0 {
            if pressed & 0x09 != 0 && vvv_desktop::take_control::hit(position.0, position.1) {
                let prev_local_primary = state.local_primary_id();
                let release = prev_local_primary.and_then(|old_id| {
                    let old = state.members.iter_mut().find(|m| m.id == old_id)?;
                    old.suppressed = old.held;
                    Some(old.release.clone())
                });
                if state.remote.is_some() && state.has_remote_snapshot {
                    state.members[member_idx].suppressed = state.members[member_idx].held;
                    let entry = state.entries.remove(eff_idx);
                    state.entries.insert(0, entry);
                    if let Some(remote) = state.remote.clone() {
                        remote.take_control(self.id);
                    }
                    self.seat.handoff(state, release);
                } else {
                    let mut new = state.members.remove(member_idx);
                    new.suppressed = new.held;
                    state.members.insert(0, new);
                    // Keep both outputs at their preferred canvas until the guest presents
                    // the new primary size. This avoids an intermediate HP renegotiation.
                    self.seat.handoff(state, release);
                }
            }
            return None;
        }
        if suppressed {
            return None;
        }
        let ticket = state.reserve();
        drop(state);
        Some(self.seat.actions.run(ticket, send))
    }

    /// Remember the negotiated stream range even while observing another viewer.
    pub fn set_hdr(&self, enabled: bool) {
        let mut state = self.seat.state.lock().unwrap();
        let Some(member) = state.members.iter_mut().find(|m| m.id == self.id) else {
            return;
        };
        if member.hdr == Some(enabled) {
            return;
        }
        member.hdr = Some(enabled);
        if state.edr_capable
            && let Some(remote) = &state.remote
        {
            remote.hdr(self.id, enabled);
        }
    }

    pub fn layout(&self, layout: DisplayLayout) -> bool {
        let (w, h) = layout.backing;
        if !vvv_desktop::is_valid_display_size(w.into(), h.into())
            || layout.logical.0 == 0
            || layout.logical.1 == 0
        {
            return false;
        }
        let layout = layout.with_refresh_hz(layout.refresh_hz);
        let (is_primary, resize, remote) = {
            let mut state = self.seat.state.lock().unwrap();
            let Some(member_idx) = state.members.iter().position(|m| m.id == self.id) else {
                return false;
            };
            let is_primary = state.local_primary_id() == Some(self.id);
            let changed = state.members[member_idx].preferred != Some(layout);
            state.members[member_idx].preferred = Some(layout);
            if let Some(entry) = state
                .entries
                .iter_mut()
                .find(|e| e.local_id == Some(self.id))
            {
                entry.preferred = Some(layout);
            }
            let resize = is_primary.then(|| state.members[member_idx].resize.clone());
            if changed {
                self.seat.publish(&state);
            }
            (is_primary, resize, state.remote.clone())
        };
        if let Some(remote) = remote {
            remote.layout(self.id, layout);
        }
        if let Some(resize) = resize {
            let ticket = {
                let mut state = self.seat.state.lock().unwrap();
                state.reserve()
            };
            self.seat.actions.run(ticket, || resize(layout));
        }
        is_primary
    }

    /// Release this viewer now. Dropping it also releases ownership.
    pub fn leave(&self) {
        self.seat.clipboard.unsubscribe(self.id);
        let mut state = self.seat.state.lock().unwrap();
        let Some(member_idx) = state.members.iter().position(|m| m.id == self.id) else {
            return;
        };
        let was_primary = state.local_primary_id() == Some(self.id);
        let old = state.members.remove(member_idx);
        if let Some(pos) = state
            .entries
            .iter()
            .position(|e| e.local_id == Some(self.id))
        {
            state.entries.remove(pos);
        }
        if let Some(remote) = state.remote.clone() {
            remote.leave(self.id);
        }
        if was_primary {
            self.seat.handoff(state, Some(old.release));
        } else {
            self.seat.publish(&state);
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mux_replays_hdr_only_to_capable_guests() {
        #[derive(Default)]
        struct Remote(Mutex<Vec<(u64, bool)>>);
        impl SeatRemote for Remote {
            fn join(&self, _: u64, _: &'static str) {}
            fn leave(&self, _: u64) {}
            fn layout(&self, _: u64, _: DisplayLayout) {}
            fn take_control(&self, _: u64) {}
            fn hdr(&self, id: u64, enabled: bool) {
                self.0.lock().unwrap().push((id, enabled));
            }
        }

        let seat = Arc::new(ViewerSeat::default());
        let viewer = seat.join("Apple", || {}, |_| {});
        viewer.set_hdr(true);
        let sdr = Arc::new(Remote::default());
        seat.attach_remote(sdr.clone());
        seat.set_edr_capable(false);
        assert!(sdr.0.lock().unwrap().is_empty());
        seat.detach_remote();
        let hdr = Arc::new(Remote::default());
        seat.attach_remote(hdr.clone());
        seat.set_edr_capable(true);
        seat.set_edr_capable(true);
        viewer.set_hdr(true);
        viewer.set_hdr(false);
        assert_eq!(*hdr.0.lock().unwrap(), [(1, true), (1, false)]);
        viewer.set_hdr(true);
        seat.detach_remote();
        seat.attach_remote(sdr.clone());
        viewer.set_hdr(false);
        assert!(sdr.0.lock().unwrap().is_empty());
        seat.detach_remote();
        seat.attach_remote(hdr.clone());
        seat.set_edr_capable(true);
        assert_eq!(
            *hdr.0.lock().unwrap(),
            [(1, true), (1, false), (1, true), (1, false)]
        );

        let next = seat.join("Apple", || {}, |_| {});
        assert_eq!(hdr.0.lock().unwrap().len(), 4);
        next.set_hdr(false);
        assert_eq!(hdr.0.lock().unwrap().last(), Some(&(2, false)));
    }

    #[test]
    fn handoff_releases_state_but_orders_guest_input_after_release() {
        use std::sync::mpsc;
        use std::time::Duration;
        let seat = Arc::new(ViewerSeat::default());
        let (started, releasing) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let paused = Mutex::new(paused);
        let old = seat.join(
            "Apple",
            move || {
                started.send(()).unwrap();
                paused.lock().unwrap().recv().unwrap();
            },
            |_| {},
        );
        let new = seat.join("RDP", || {}, |_| {});
        std::thread::scope(|scope| {
            scope.spawn(|| old.leave());
            releasing.recv_timeout(Duration::from_secs(2)).unwrap();
            // Admission and observer decisions must still work during guest I/O.
            assert!(seat.state.try_lock().is_ok());
            let observer = seat.join("Apple", || {}, |_| {});
            assert!(observer.input(|| ()).is_none());
            let (sent, received) = mpsc::channel();
            scope.spawn(move || new.input(|| sent.send(()).unwrap()));
            assert!(received.recv_timeout(Duration::from_millis(20)).is_err());
            resume.send(()).unwrap();
            received.recv_timeout(Duration::from_secs(2)).unwrap();
        });
    }

    #[test]
    fn clicks_transfer_control_and_replay_only_the_new_primary_layout() {
        let seat = Arc::new(ViewerSeat::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let join = |name| {
            let reset = log.clone();
            let resize = log.clone();
            seat.join(
                name,
                move || reset.lock().unwrap().push((name, 0, 0, 0)),
                move |layout| {
                    resize.lock().unwrap().push((
                        name,
                        layout.backing.0,
                        layout.backing.1,
                        layout.refresh_hz,
                    ))
                },
            )
        };
        let apple = join("Apple");
        let rdp = join("RDP");
        assert!(!apple.observing() && rdp.observing());
        assert!(seat.subscribe().borrow().observing_protocol("RDP"));
        assert!(apple.layout(DisplayLayout::from_rdp((1280, 720), None).with_refresh_hz(120)));
        assert!(!rdp.layout(DisplayLayout::from_rdp((900, 600), Some(150))));
        assert!(rdp.input(|| ()).is_none());
        assert!(rdp.pointer(1, 0, (20, 20), || ()).is_none());
        assert!(rdp.pointer(1, 1, (200, 200), || ()).is_none());
        assert!(rdp.pointer(1, 0, (200, 200), || ()).is_none());
        assert!(apple.input(|| ()).is_some());
        assert!(apple.pointer(7, 2, (20, 20), || ()).is_some());
        assert!(rdp.pointer(1, 1, (20, 20), || ()).is_none());
        assert!(apple.observing() && !rdp.observing());
        assert!(seat.subscribe().borrow().observing_protocol("Apple"));
        // The old primary is still dragging. Repeated button masks cannot reclaim the seat.
        assert!(apple.pointer(7, 2, (20, 20), || ()).is_none());
        assert!(rdp.pointer(1, 1, (20, 20), || ()).is_none());
        assert!(rdp.pointer(1, 0, (20, 20), || ()).is_none());
        assert!(rdp.pointer(1, 1, (20, 20), || ()).is_some());
        assert!(apple.pointer(7, 0, (20, 20), || ()).is_none());
        assert!(apple.pointer(7, 1, (20, 20), || ()).is_none());
        assert!(apple.pointer(7, 0, (20, 20), || ()).is_none());
        assert!(apple.input(|| ()).is_some());
        drop(apple);
        assert!(rdp.input(|| ()).is_some());
        assert_eq!(
            *log.lock().unwrap(),
            [
                ("Apple", 1280, 720, 120),
                ("Apple", 0, 0, 0),
                ("RDP", 900, 600, 60),
                ("RDP", 0, 0, 0),
                ("Apple", 1280, 720, 120),
                ("Apple", 0, 0, 0),
                ("RDP", 900, 600, 60)
            ]
        );
    }

    #[test]
    fn remote_seat_state_synchronizes_two_separate_processes() {
        use std::sync::mpsc;
        use std::time::Duration;

        #[derive(Default)]
        struct LogRemote(Mutex<Vec<(&'static str, u64)>>);
        impl SeatRemote for LogRemote {
            fn join(&self, id: u64, proto: &'static str) {
                self.0.lock().unwrap().push((proto, id));
            }
            fn leave(&self, id: u64) {
                self.0.lock().unwrap().push(("leave", id));
            }
            fn layout(&self, id: u64, _layout: DisplayLayout) {
                self.0.lock().unwrap().push(("layout", id));
            }
            fn take_control(&self, id: u64) {
                self.0.lock().unwrap().push(("take", id));
            }
        }

        let vnc_seat = Arc::new(ViewerSeat::default());
        let rdp_seat = Arc::new(ViewerSeat::default());
        let vnc_remote = Arc::new(LogRemote::default());
        let rdp_remote = Arc::new(LogRemote::default());
        vnc_seat.attach_remote(vnc_remote.clone());
        rdp_seat.attach_remote(rdp_remote.clone());

        let (vnc_released_tx, vnc_released_rx) = mpsc::channel();
        let apple = vnc_seat.join(
            "Apple",
            move || {
                let _ = vnc_released_tx.send(());
            },
            |_| {},
        );
        // Initial bridge broadcast: Apple is primary, RDP hasn't joined yet.
        let snap1_vnc = [RemoteMember {
            global_id: 1,
            is_self: true,
            client_viewer_id: 1,
            protocol: "Apple",
            preferred: None,
        }];
        let snap1_rdp = [RemoteMember {
            global_id: 1,
            is_self: false,
            client_viewer_id: 1,
            protocol: "Apple",
            preferred: None,
        }];
        vnc_seat.apply_remote_state(false, &snap1_vnc);
        rdp_seat.apply_remote_state(false, &snap1_rdp);

        let (rdp_resized_tx, rdp_resized_rx) = mpsc::channel();
        let rdp = rdp_seat.join(
            "RDP",
            || {},
            move |layout| {
                let _ = rdp_resized_tx.send(layout.backing);
            },
        );
        // Immediately observing because `snap1_rdp` already had Apple at index 0.
        assert!(rdp.observing());
        assert!(!rdp.layout(DisplayLayout::from_rdp((864, 1024), None)));
        assert_eq!(rdp_seat.subscribe().borrow().status(), Some(("Apple", 2)));

        // Bridge broadcasts both members.
        let snap2_vnc = [
            RemoteMember {
                global_id: 1,
                is_self: true,
                client_viewer_id: 1,
                protocol: "Apple",
                preferred: None,
            },
            RemoteMember {
                global_id: 2,
                is_self: false,
                client_viewer_id: 1,
                protocol: "RDP",
                preferred: Some(DisplayLayout::from_rdp((864, 1024), None)),
            },
        ];
        vnc_seat.apply_remote_state(false, &snap2_vnc);
        assert_eq!(vnc_seat.subscribe().borrow().status(), Some(("Apple", 2)));

        // RDP clicks Take Control: sends take_control, replays 864x1024 resize, and bridge demotes Apple.
        assert!(rdp.pointer(1, 1, (20, 20), || ()).is_none());
        assert_eq!(
            rdp_resized_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (864, 1024)
        );
        assert!(rdp_remote.0.lock().unwrap().contains(&("take", 1)));

        let snap3_vnc = [
            RemoteMember {
                global_id: 2,
                is_self: false,
                client_viewer_id: 1,
                protocol: "RDP",
                preferred: Some(DisplayLayout::from_rdp((864, 1024), None)),
            },
            RemoteMember {
                global_id: 1,
                is_self: true,
                client_viewer_id: 1,
                protocol: "Apple",
                preferred: None,
            },
        ];
        vnc_seat.apply_remote_state(true, &snap3_vnc);
        vnc_released_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(apple.observing());
        assert!(apple.input(|| ()).is_none());
    }
}
