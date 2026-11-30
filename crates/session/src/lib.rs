//! All joined viewers receive frames. Only the primary may affect the guest.
use std::sync::{Arc, Condvar, Mutex};
use vvv_desktop::DisplayLayout;

type Action = Arc<dyn Fn() + Send + Sync>;
type Resize = Arc<dyn Fn(DisplayLayout) + Send + Sync>;

struct Member {
    id: u64,
    protocol: &'static str,
    release: Action,
    resize: Resize,
    preferred: Option<DisplayLayout>,
    held: u8,
    suppressed: u8,
}

#[derive(Default)]
struct State {
    next_id: u64,
    next_action: u64,
    promotion: Option<u64>,
    // The primary is first. Disconnect promotes the next connected viewer.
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
}

#[derive(Default)]
pub struct ViewerSeat {
    state: Mutex<State>,
    actions: Dispatcher,
    views: tokio::sync::watch::Sender<Views>,
    pub observer_cursor: Mutex<Option<vvv_desktop::ObserverCursor>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Views {
    members: Vec<(u64, &'static str, Option<DisplayLayout>)>,
    promoting: bool,
}
impl Views {
    pub fn status(&self) -> Option<(&'static str, usize)> {
        (self.members.len() > 1).then(|| (self.members[0].1, self.members.len()))
    }
    fn canvas(&self, index: usize, guest: (u16, u16)) -> Option<(u16, u16)> {
        (index != 0 || self.promoting)
            .then(|| self.members[index].2.map_or(guest, |layout| layout.backing))
    }
    pub fn apple_observing(&self) -> bool {
        self.members.iter().skip(1).any(|v| v.1 == "Apple")
    }
    pub fn rdp_observing(&self) -> bool {
        self.members.iter().skip(1).any(|v| v.1 == "RDP")
    }
    pub fn apple_canvas(&self, guest: (u16, u16)) -> Option<(u16, u16)> {
        self.members
            .iter()
            .position(|v| v.1 == "Apple")
            .and_then(|i| self.canvas(i, guest))
    }
}

pub struct Viewer {
    seat: Arc<ViewerSeat>,
    id: u64,
}

impl ViewerSeat {
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Views> {
        self.views.subscribe()
    }
    fn publish(&self, state: &State) {
        self.views.send_replace(Views {
            promoting: state.promotion.is_some(),
            members: state
                .members
                .iter()
                .map(|m| (m.id, m.protocol, m.preferred))
                .collect(),
        });
    }
    pub fn join(
        self: &Arc<Self>,
        protocol: &'static str,
        release: impl Fn() + Send + Sync + 'static,
        resize: impl Fn(DisplayLayout) + Send + Sync + 'static,
    ) -> Viewer {
        let mut state = self.state.lock().unwrap();
        state.next_id += 1;
        let id = state.next_id;
        eprintln!(
            "{protocol} viewer {id} joined (primary={})",
            state.members.is_empty()
        );
        state.members.push(Member {
            id,
            protocol,
            release: Arc::new(release),
            resize: Arc::new(resize),
            preferred: None,
            held: 0,
            suppressed: 0,
        });
        self.publish(&state);
        Viewer {
            seat: self.clone(),
            id,
        }
    }
}

impl ViewerSeat {
    fn handoff(&self, mut state: std::sync::MutexGuard<'_, State>, release: Action) {
        let resize = state.members.first().and_then(|m| {
            eprintln!("{} viewer {} took control", m.protocol, m.id);
            Some((m.resize.clone(), m.preferred?))
        });
        let ticket = state.reserve();
        state.promotion = Some(ticket);
        self.publish(&state);
        drop(state);
        self.actions.run(ticket, || {
            release();
            if let Some((resize, layout)) = resize {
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
    pub fn observing(&self) -> bool {
        self.seat
            .views
            .borrow()
            .members
            .iter()
            .skip(1)
            .any(|v| v.0 == self.id)
    }
    pub fn canvas(&self, guest: (u16, u16)) -> Option<(u16, u16)> {
        let views = self.seat.views.borrow();
        views
            .members
            .iter()
            .position(|v| v.0 == self.id)
            .and_then(|i| views.canvas(i, guest))
    }
    pub fn input<T>(&self, send: impl FnOnce() -> T) -> Option<T> {
        let mut state = self.seat.state.lock().unwrap();
        if state.members.first()?.id != self.id {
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
        let index = state.members.iter().position(|m| m.id == self.id)?;
        let member = &mut state.members[index];
        let pressed = down & changed_mask & !member.held;
        member.held = (member.held & !changed_mask) | (down & changed_mask);
        let suppressed = member.suppressed & changed_mask != 0;
        member.suppressed &= member.held;
        if index != 0 {
            if pressed & 1 != 0 && vvv_desktop::take_control::hit(position.0, position.1) {
                let old = &mut state.members[0];
                let release = old.release.clone();
                old.suppressed = old.held;
                let mut new = state.members.remove(index);
                new.suppressed = new.held;
                state.members.insert(0, new);
                // Keep both outputs at their preferred canvas until the guest presents
                // the new primary size. This avoids an intermediate HP renegotiation.
                self.seat.handoff(state, release);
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

    pub fn layout(&self, layout: DisplayLayout) -> bool {
        let (w, h) = layout.backing;
        let mut state = self.seat.state.lock().unwrap();
        let Some(index) = state.members.iter().position(|m| m.id == self.id) else {
            return false;
        };
        let member = &mut state.members[index];
        if !(320..=8192).contains(&w) || !(200..=8192).contains(&h) {
            return false;
        }
        let changed = member.preferred != Some(layout);
        member.preferred = Some(layout);
        let resize = (index == 0).then(|| member.resize.clone());
        if changed {
            self.seat.publish(&state);
        }
        if let Some(resize) = resize {
            let ticket = state.reserve();
            drop(state);
            self.seat.actions.run(ticket, || resize(layout));
        }
        index == 0
    }

    /// Release this viewer now. Dropping it also releases ownership.
    pub fn leave(&self) {
        let mut state = self.seat.state.lock().unwrap();
        if let Some(index) = state.members.iter().position(|m| m.id == self.id) {
            let old = state.members.remove(index);
            if index == 0 {
                self.seat.handoff(state, old.release);
            } else {
                self.seat.publish(&state);
            }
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
        assert!(seat.subscribe().borrow().rdp_observing());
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
        assert!(seat.subscribe().borrow().apple_observing());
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
}
