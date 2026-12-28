//! Sans-IO bridge state machine: scanout/cursor fanout, DMA-BUF replay, and seat arbitration.
use crate::audio::MAX_AUDIO_QUEUE;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::sync::Arc;
use vvv_bridge_proto::{
    ClipboardFormat, Dmabuf, MAX_CLIPBOARD_PAYLOAD, SeatLayoutWire, SeatMemberWire, SeatProtocol,
    VirtioInputEvent,
    input::{
        ABS_MT_SLOT, ABS_MT_TRACKING_ID, EV_ABS, EV_KEY, ScrollPhase, encode_report, iter_events,
    },
    mac_gesture::{ActiveMacGestures, MacGesture},
    protocol::{
        self, DecodeFrame, InputDevice, OutMsg, PreviewRequest, StreamerCommand, Subscription,
        decode_streamer_command,
    },
    vdagent::{
        self, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, VD_AGENT_CLIPBOARD_NONE,
        VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, VDP_CLIENT_PORT, VdagentCodec, VdagentMessage,
        default_host_caps, normalize_utf8_lf,
    },
};

pub(crate) const MAX_CONTROL_QUEUE: usize = 256;
const PROMOTION_TIMEOUT_NS: u64 = 4_000_000_000;
const CLIPBOARD_TIMEOUT_NS: u64 = 4_000_000_000;
const MAX_VDAGENT_OUT_BYTES: usize = MAX_CLIPBOARD_PAYLOAD + 1024 * 1024;
const MAX_PENDING_CLIPBOARD_REQS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardOwner {
    None,
    Guest {
        formats: u8,
    },
    Viewer {
        conn_id: u64,
        client_viewer_id: u64,
        formats: u8,
    },
}

#[derive(Clone, Copy, Debug)]
struct PendingGuestReq {
    conn_id: u64,
    client_viewer_id: u64,
    viewer_req_id: u32,
    format: ClipboardFormat,
    deadline_ns: u64,
    sent_to_guest: bool,
    abandoned: bool,
}

#[derive(Clone, Copy, Debug)]
struct PendingViewerReq {
    bridge_req_id: u32,
    conn_id: u64,
    client_viewer_id: u64,
    format: ClipboardFormat,
    deadline_ns: u64,
}

struct LiveDmabuf<F> {
    info: Dmabuf,
    fd: F,
}

/// One latest descriptor per display, shared by push viewers and pull previews.
struct LiveScanout<F> {
    // Buffer ID and original presentation time, retained for white updates.
    dma_present: Option<(u64, u64)>,
    size: (u32, u32),
    frame: Outbound<F>,
}

#[derive(Clone)]
enum LiveCursor {
    Dmabuf {
        buf_id: u64,
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    },
    Shm {
        width: u32,
        height: u32,
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
        pixels: Vec<u8>,
    },
    Hidden,
}

impl LiveCursor {
    fn to_out_msg<F>(&self) -> OutMsg<F> {
        match self {
            Self::Dmabuf {
                buf_id,
                x,
                y,
                hot_x,
                hot_y,
            } => protocol::encode_cursor_dmabuf(*buf_id, *x, *y, *hot_x, *hot_y).cast_no_fd(),
            Self::Shm {
                width,
                height,
                x,
                y,
                hot_x,
                hot_y,
                pixels,
            } => protocol::encode_cursor_shm(*width, *height, *x, *y, *hot_x, *hot_y, pixels)
                .cast_no_fd(),
            Self::Hidden => protocol::encode_cursor_hide().cast_no_fd(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VirtioWrite {
    pub(crate) device: InputDevice,
    pub(crate) bytes: Vec<u8>,
}

impl VirtioWrite {
    pub(crate) fn scroll(&self) -> Option<(Option<ScrollPhase>, &[u8])> {
        if self.device != InputDevice::Tablet {
            return None;
        }
        let report = self
            .bytes
            .strip_prefix(&VirtioInputEvent::SCROLL_GESTURE.to_le_bytes())?;
        Some(ScrollPhase::split(report))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StreamerFeedResult {
    pub(crate) writes: Vec<VirtioWrite>,
    pub(crate) resizes: Vec<(u32, u32, u32, u32)>,
    pub(crate) disconnected: bool,
}

pub(crate) type Outbound<F> = OutMsg<F, Arc<Vec<u8>>>;

pub(crate) struct StreamerCore<F> {
    read_buf: Vec<u8>,
    out_queue: VecDeque<Outbound<F>>,
    role: Option<Subscription>,
    // Only mark dirty here. Hidden previews never hold a queue of leases.
    dirty: BTreeSet<u32>,
    requested: bool,
    format: vvv_bridge_proto::shm::Format,
    viewer_hdr: BTreeMap<u64, bool>,
    pending_audio: VecDeque<(u32, u16, Vec<u8>)>,
    pending_cursor: Option<LiveCursor>,
    pending_pointer: Option<(i32, i32)>,
    pub(crate) pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u16>,
    pressed_mouse_buttons: BTreeSet<u16>,
    pressed_gamepad_buttons: BTreeSet<u16>,
    pressed_touch_buttons: BTreeSet<u16>,
    active_touch_slots: BTreeSet<u16>,
    current_touch_slot: u16,
    scrolling: bool,
    mac_gestures: ActiveMacGestures,
}

impl<F> Default for StreamerCore<F> {
    fn default() -> Self {
        Self {
            read_buf: Vec::new(),
            out_queue: VecDeque::new(),
            role: None,
            dirty: BTreeSet::new(),
            requested: false,
            format: Default::default(),
            viewer_hdr: BTreeMap::new(),
            pending_audio: VecDeque::new(),
            pending_cursor: None,
            pending_pointer: None,
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            pressed_mouse_buttons: BTreeSet::new(),
            pressed_gamepad_buttons: BTreeSet::new(),
            pressed_touch_buttons: BTreeSet::new(),
            active_touch_slots: BTreeSet::new(),
            current_touch_slot: 0,
            scrolling: false,
            mac_gestures: ActiveMacGestures::default(),
        }
    }
}

impl<F> StreamerCore<F> {
    fn viewer(&self) -> bool {
        self.role == Some(Subscription::Viewer)
    }

    fn has_pending_output(&self) -> bool {
        !self.out_queue.is_empty()
            || ((self.viewer() || self.requested) && !self.dirty.is_empty())
            || !self.pending_audio.is_empty()
            || self.pending_cursor.is_some()
            || self.pending_pointer.is_some()
    }

    fn clear_held_inputs(&mut self) {
        self.pressed_keys.clear();
        self.pressed_buttons.clear();
        self.pressed_mouse_buttons.clear();
        self.pressed_gamepad_buttons.clear();
        self.pressed_touch_buttons.clear();
        self.active_touch_slots.clear();
        self.current_touch_slot = 0;
        self.scrolling = false;
        self.mac_gestures = ActiveMacGestures::default();
    }

    #[cfg(test)]
    pub(crate) fn has_held_inputs(&self) -> bool {
        !self.pressed_keys.is_empty()
            || !self.pressed_buttons.is_empty()
            || !self.pressed_mouse_buttons.is_empty()
            || !self.pressed_gamepad_buttons.is_empty()
            || !self.pressed_touch_buttons.is_empty()
            || !self.active_touch_slots.is_empty()
            || self.current_touch_slot != 0
            || self.scrolling
            || !self.mac_gestures.is_empty()
    }

    fn release_all_inputs(&mut self) -> Vec<VirtioWrite> {
        let mut writes = Vec::new();
        for end in std::mem::take(&mut self.mac_gestures).release() {
            writes.push(VirtioWrite {
                device: InputDevice::MacGesture,
                bytes: end.to_le_bytes().to_vec(),
            });
        }
        if std::mem::take(&mut self.scrolling) {
            writes.push(VirtioWrite {
                device: InputDevice::Tablet,
                bytes: encode_report(&[
                    VirtioInputEvent::SCROLL_GESTURE,
                    ScrollPhase::Cancel.marker(),
                ]),
            });
        }
        for (device, held) in [
            (InputDevice::Keyboard, &mut self.pressed_keys),
            (InputDevice::Tablet, &mut self.pressed_buttons),
            (InputDevice::Mouse, &mut self.pressed_mouse_buttons),
            (InputDevice::Gamepad, &mut self.pressed_gamepad_buttons),
        ] {
            if let Some(pkt) = build_release_packet(held) {
                writes.push(VirtioWrite { device, bytes: pkt });
            }
        }
        if !self.active_touch_slots.is_empty() || !self.pressed_touch_buttons.is_empty() {
            let mut events = Vec::new();
            for slot in std::mem::take(&mut self.active_touch_slots) {
                events.push(VirtioInputEvent::abs(ABS_MT_SLOT, i32::from(slot)));
                events.push(VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1));
            }
            for code in std::mem::take(&mut self.pressed_touch_buttons) {
                events.push(VirtioInputEvent::key(code, false));
            }
            self.current_touch_slot = 0;
            writes.push(VirtioWrite {
                device: InputDevice::Touch,
                bytes: encode_report(&events),
            });
        }
        writes
    }
}

pub(crate) struct BridgeCore<F> {
    next_conn_id: u64,
    next_seat_id: u64,
    live_dmabufs: BTreeMap<u64, LiveDmabuf<F>>,
    live_scanouts: BTreeMap<u32, LiveScanout<F>>,
    // A viewer joining after the last removal must also blank its canvas.
    last_removal: Option<u32>,
    live_cursor: Option<LiveCursor>,
    display_config: (u32, u32, u32, u32),
    trackpad_connected: bool,
    pub(crate) vmapple: bool,
    pub(crate) edr_capable: bool,
    linux_white_nits: u16,
    seat_members: Vec<SeatMemberWire>,
    pub(crate) seat_promoting: Option<(u32, u32, u64)>,
    primary_pointer: Option<(i32, i32)>,
    pub(crate) streamers: BTreeMap<u64, StreamerCore<F>>,
    last_now_ns: u64,
    vdagent_connected: bool,
    vdagent_codec: VdagentCodec,
    pub(crate) vdagent_out: VecDeque<u8>,
    clipboard_owner: ClipboardOwner,
    next_clipboard_req_id: u32,
    pending_guest_reqs: VecDeque<PendingGuestReq>,
    pending_viewer_reqs: VecDeque<PendingViewerReq>,
}

impl<F: Clone> BridgeCore<F> {
    pub(crate) fn new() -> Self {
        Self {
            next_conn_id: 0,
            next_seat_id: 0,
            live_dmabufs: BTreeMap::new(),
            live_scanouts: BTreeMap::new(),
            last_removal: None,
            live_cursor: None,
            display_config: (1280, 720, 96, 60),
            trackpad_connected: false,
            vmapple: false,
            edr_capable: false,
            linux_white_nits: 0,
            seat_members: Vec::new(),
            seat_promoting: None,
            primary_pointer: None,
            streamers: BTreeMap::new(),
            last_now_ns: 0,
            vdagent_connected: false,
            vdagent_codec: VdagentCodec::new(default_host_caps()),
            vdagent_out: VecDeque::new(),
            clipboard_owner: ClipboardOwner::None,
            next_clipboard_req_id: 0,
            pending_guest_reqs: VecDeque::new(),
            pending_viewer_reqs: VecDeque::new(),
        }
    }

    pub(crate) fn set_initial_display_config(&mut self, cfg: (u32, u32, u32, u32)) {
        self.display_config = cfg;
    }

    pub(crate) fn clear_held_inputs(&mut self) {
        for conn in self.streamers.values_mut() {
            conn.clear_held_inputs();
        }
    }

    pub(crate) fn is_connected(&self, conn_id: u64) -> bool {
        self.streamers.contains_key(&conn_id)
    }

    pub(crate) fn has_any_pending_output(&self) -> bool {
        self.streamers
            .values()
            .any(StreamerCore::has_pending_output)
    }

    pub(crate) fn has_pending_output(&self, conn_id: u64) -> bool {
        self.streamers
            .get(&conn_id)
            .is_some_and(StreamerCore::has_pending_output)
    }

    fn is_primary_conn(&self, conn_id: u64) -> bool {
        self.seat_members
            .first()
            .is_none_or(|m| m.conn_id == conn_id)
    }

    pub(crate) fn primary_refresh_hz(&self) -> Option<u32> {
        self.seat_members.first().map(|member| {
            member
                .preferred
                .map_or(60, |layout| u32::from(layout.refresh_hz))
        })
    }

    /// No controller or a pending Apple negotiation leaves the display alone.
    pub(crate) fn primary_hdr(&self) -> Option<bool> {
        if !self.edr_capable {
            return None;
        }
        let primary = self.seat_members.first()?;
        match primary.protocol {
            SeatProtocol::Rdp => Some(false),
            SeatProtocol::Apple => self.streamers[&primary.conn_id]
                .viewer_hdr
                .get(&primary.client_viewer_id)
                .copied(),
        }
    }

    fn primary_member(&self) -> Option<(u64, u64)> {
        self.seat_members
            .first()
            .map(|m| (m.conn_id, m.client_viewer_id))
    }

    fn is_primary_member(&self, conn_id: u64, client_viewer_id: u64) -> bool {
        self.primary_member() == Some((conn_id, client_viewer_id))
    }

    fn current_active_dimensions(&self) -> (u32, u32) {
        if let Some(frame) = self.live_scanouts.values().next() {
            return frame.size;
        }
        (self.display_config.0, self.display_config.1)
    }

    fn update_promotion_for_new_primary(&mut self, now_ns: u64) {
        let Some(primary) = self.seat_members.first() else {
            self.seat_promoting = None;
            return;
        };
        if let Some(pref) = primary.preferred {
            let target = (u32::from(pref.backing.0), u32::from(pref.backing.1));
            if self.current_active_dimensions() != target {
                self.seat_promoting = Some((
                    target.0,
                    target.1,
                    now_ns.saturating_add(PROMOTION_TIMEOUT_NS),
                ));
                return;
            }
        }
        self.seat_promoting = None;
    }

    fn check_promotion_on_present(&mut self, width: u32, height: u32) -> Vec<VirtioWrite> {
        if let Some((tw, th, _)) = self.seat_promoting
            && (tw, th) == (width, height)
        {
            self.seat_promoting = None;
            return self.broadcast_seat_state();
        }
        Vec::new()
    }

    pub(crate) fn expire_seat_promotion(&mut self, now_ns: u64) -> Vec<VirtioWrite> {
        self.last_now_ns = now_ns;
        let mut writes = Vec::new();
        if let Some((_, _, deadline)) = self.seat_promoting
            && now_ns >= deadline
        {
            self.seat_promoting = None;
            writes.extend(self.broadcast_seat_state());
        }
        writes.extend(self.expire_clipboard_requests(now_ns));
        writes
    }

    fn broadcast_seat_state(&mut self) -> Vec<VirtioWrite> {
        let promoting = self.seat_promoting.is_some();
        let ids: Vec<u64> = self
            .streamers
            .iter()
            .filter_map(|(&id, c)| c.viewer().then_some(id))
            .collect();
        let mut writes = Vec::new();
        for conn_id in ids {
            let msg =
                protocol::encode_seat_state(conn_id, promoting, &self.seat_members).cast_no_fd();
            writes.extend(self.enqueue_control_to(conn_id, msg));
        }
        writes
    }

    // Only viewers influence the native scanout format.
    pub(crate) fn scanout_format(&self) -> vvv_bridge_proto::shm::Format {
        let mut formats = self
            .streamers
            .values()
            .filter(|c| c.viewer())
            .map(|c| c.format);
        let Some(first) = formats.next() else {
            // Retain native pixels for idle replay and previews. An sRGB
            // display automatically substitutes BGRA for a PQ request.
            return if self.edr_capable {
                vvv_bridge_proto::shm::Format::Bt2020Pq10
            } else {
                Default::default()
            };
        };
        if formats.all(|f| f == first) {
            first
        } else {
            Default::default()
        }
    }

    pub(crate) fn connect_streamer(&mut self) -> u64 {
        self.next_conn_id += 1;
        let conn_id = self.next_conn_id;
        self.streamers.insert(conn_id, StreamerCore::default());
        conn_id
    }

    #[cfg(test)]
    pub(crate) fn connect_viewer(&mut self) -> u64 {
        let id = self.connect_streamer();
        self.subscribe(id, Subscription::Viewer);
        id
    }

    fn subscribe(&mut self, conn_id: u64, role: Subscription) {
        let config = self.display_message();
        let conn = self.streamers.get_mut(&conn_id).unwrap();
        conn.role = Some(role);
        conn.out_queue.push_back(config.cast_no_fd().into());
        if conn.viewer() && !self.seat_members.is_empty() {
            conn.out_queue.push_back(
                protocol::encode_seat_state(
                    conn_id,
                    self.seat_promoting.is_some(),
                    &self.seat_members,
                )
                .cast_no_fd()
                .into(),
            );
            conn.pending_pointer = self.primary_pointer;
        }
        for (&buf_id, live) in &self.live_dmabufs {
            conn.out_queue.push_back(
                protocol::encode_import_dmabuf_with_fd(buf_id, &live.info, live.fd.clone()).into(),
            );
        }
        conn.dirty.extend(self.live_scanouts.keys().copied());
        if conn.viewer() {
            if let Some(id) = self.last_removal {
                conn.out_queue
                    .push_back(protocol::encode_scanout_removed(id).cast_no_fd().into());
            }
            conn.pending_cursor = self.live_cursor.clone();
        }
    }

    pub(crate) fn disconnect_streamer(&mut self, conn_id: u64, now_ns: u64) -> Vec<VirtioWrite> {
        self.last_now_ns = now_ns;
        let old_primary = self.primary_member();
        let Some(mut removed) = self.streamers.remove(&conn_id) else {
            return Vec::new();
        };
        let mut writes = removed.release_all_inputs();
        let was_primary = self
            .seat_members
            .first()
            .is_some_and(|m| m.conn_id == conn_id);
        let prev_len = self.seat_members.len();
        self.seat_members.retain(|m| m.conn_id != conn_id);
        if self.seat_members.len() != prev_len {
            if was_primary {
                self.update_promotion_for_new_primary(now_ns);
            }
            writes.extend(self.broadcast_seat_state());
        }
        writes.extend(self.on_primary_changed(old_primary));
        writes
    }

    pub(crate) fn enqueue_control_to(&mut self, conn_id: u64, msg: OutMsg<F>) -> Vec<VirtioWrite> {
        let overflow = match self.streamers.get_mut(&conn_id) {
            Some(conn) if conn.out_queue.len() >= MAX_CONTROL_QUEUE => true,
            Some(conn) => {
                conn.out_queue.push_back(msg.into());
                false
            }
            None => false,
        };
        if overflow {
            eprintln!("vvv-bridge: streamer {conn_id} control queue stalled, disconnecting");
            self.disconnect_streamer(conn_id, self.last_now_ns)
        } else {
            Vec::new()
        }
    }

    pub(crate) fn enqueue_control_all(&mut self, msg: OutMsg<F>) -> Vec<VirtioWrite> {
        let ids: Vec<u64> = self
            .streamers
            .iter()
            .filter_map(|(&id, c)| c.role.map(|_| id))
            .collect();
        let mut writes = Vec::new();
        for conn_id in ids {
            writes.extend(self.enqueue_control_to(conn_id, msg.clone()));
        }
        writes
    }

    pub(crate) fn next_outbound(&mut self, conn_id: u64) -> Option<Outbound<F>> {
        let conn = self.streamers.get_mut(&conn_id)?;
        if let Some(front) = conn.out_queue.pop_front() {
            return Some(front);
        }
        if (conn.viewer() || conn.requested)
            && let Some(id) = conn.dirty.pop_first()
        {
            conn.requested = false;
            return Some(self.live_scanouts[&id].frame.clone());
        }
        if let Some((sample_rate, channels, pcm)) = conn.pending_audio.pop_front() {
            return Some(
                protocol::encode_audio_pcm(sample_rate, channels, &pcm)
                    .cast_no_fd()
                    .into(),
            );
        }
        if let Some((x, y)) = conn.pending_pointer.take() {
            return Some(protocol::encode_primary_pointer(x, y).cast_no_fd().into());
        }
        conn.pending_cursor.take().map(|c| c.to_out_msg().into())
    }

    pub(crate) fn requeue_outbound(&mut self, conn_id: u64, msg: Outbound<F>) {
        if let Some(conn) = self.streamers.get_mut(&conn_id) {
            conn.out_queue.push_front(msg);
        }
    }

    fn display_message(&self) -> OutMsg {
        let (w, h, dpi, refresh_hz) = self.display_config;
        let mut config = protocol::encode_display_config(w, h, dpi, refresh_hz);
        if self.edr_capable {
            config.bytes[1] |= protocol::DISPLAY_FLAG_EDR;
        }
        // The Mac flag selects a wire format even while guest HID is offline.
        // Clearing it would make the viewer synthesize wheel and key events.
        if self.vmapple {
            config.bytes[1] |= protocol::DISPLAY_FLAG_MAC_GESTURES;
        } else if self.trackpad_connected {
            config.bytes[1] |= protocol::DISPLAY_FLAG_TRACKPAD;
        }
        config
    }

    pub(crate) fn set_trackpad_connected(&mut self, connected: bool) -> Vec<VirtioWrite> {
        if self.trackpad_connected == connected {
            return Vec::new();
        }
        self.trackpad_connected = connected;
        if self.vmapple {
            if !connected {
                for conn in self.streamers.values_mut() {
                    conn.mac_gestures = ActiveMacGestures::default();
                }
            }
            return Vec::new();
        }
        self.enqueue_control_all(self.display_message().cast_no_fd())
    }

    pub(crate) fn set_display_config(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        refresh_hz: u32,
    ) -> Vec<VirtioWrite> {
        self.display_config = (width, height, dpi, refresh_hz);
        self.enqueue_control_all(self.display_message().cast_no_fd())
    }

    pub(crate) fn set_linux_white(&mut self, nits: u16) {
        let nits = if self.edr_capable && !self.vmapple {
            nits
        } else {
            0
        };
        if self.linux_white_nits == nits {
            return;
        }
        self.linux_white_nits = nits;
        // Re-publish static PQ desktops too. Keep the current lease, any
        // in-flight packets and preview pull semantics intact.
        for (&display, live) in &mut self.live_scanouts {
            let Some((id, timestamp)) = live.dma_present else {
                continue;
            };
            if self.live_dmabufs[&id].info.color != vvv_bridge_proto::ScanoutColor::Bt2020Pq {
                continue;
            }
            live.frame.bytes =
                Arc::new(protocol::encode_present_with_white(display, id, timestamp, nits).bytes);
            for conn in self.streamers.values_mut().filter(|c| c.role.is_some()) {
                conn.dirty.insert(display);
            }
        }
    }

    pub(crate) fn import_dmabuf(&mut self, id: u64, dmabuf: &Dmabuf, fd: F) -> Vec<VirtioWrite> {
        let writes = if !self.streamers.is_empty() {
            self.enqueue_control_all(protocol::encode_import_dmabuf_with_fd(
                id,
                dmabuf,
                fd.clone(),
            ))
        } else {
            Vec::new()
        };
        self.live_dmabufs
            .insert(id, LiveDmabuf { info: *dmabuf, fd });
        writes
    }

    #[cfg(test)]
    pub(crate) fn frame_dmabuf(
        &mut self,
        display: u32,
        id: u64,
        timestamp_ns: u64,
    ) -> io::Result<Vec<VirtioWrite>> {
        self.present_with_lease(display, id, timestamp_ns, None)
    }

    pub(crate) fn present_with_lease(
        &mut self,
        display: u32,
        id: u64,
        timestamp_ns: u64,
        lease: Option<F>,
    ) -> io::Result<Vec<VirtioWrite>> {
        self.last_now_ns = timestamp_ns;
        let Some(live) = self.live_dmabufs.get(&id) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown DMA-BUF {id} on present"),
            ));
        };
        let (w, h) = (live.info.width, live.info.height);
        let nits = if live.info.color == vvv_bridge_proto::ScanoutColor::Bt2020Pq {
            self.linux_white_nits
        } else {
            0
        };
        let mut msg =
            protocol::encode_present_with_white(display, id, timestamp_ns, nits).cast_no_fd();
        msg.fd = lease;
        Ok(self.publish(display, (w, h), Some((id, timestamp_ns)), msg))
    }

    pub(crate) fn publish(
        &mut self,
        display: u32,
        size: (u32, u32),
        dma_present: Option<(u64, u64)>,
        msg: OutMsg<F>,
    ) -> Vec<VirtioWrite> {
        self.last_removal = None;
        self.live_scanouts.insert(
            display,
            LiveScanout {
                size,
                dma_present,
                frame: msg.into(),
            },
        );
        for conn in self.streamers.values_mut().filter(|c| c.role.is_some()) {
            conn.dirty.insert(display);
        }
        self.check_promotion_on_present(size.0, size.1)
    }

    pub(crate) fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        for conn in self.streamers.values_mut().filter(|c| c.viewer()) {
            if conn.pending_audio.len() >= MAX_AUDIO_QUEUE {
                conn.pending_audio.pop_front();
            }
            conn.pending_audio
                .push_back((sample_rate, channels, pcm.to_vec()));
        }
    }

    pub(crate) fn cursor_dmabuf(
        &mut self,
        id: u64,
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    ) -> io::Result<()> {
        if !self.live_dmabufs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown cursor DMA-BUF {id}"),
            ));
        }
        let cursor = LiveCursor::Dmabuf {
            buf_id: id,
            x,
            y,
            hot_x,
            hot_y,
        };
        for conn in self.streamers.values_mut().filter(|c| c.viewer()) {
            conn.pending_cursor = Some(cursor.clone());
        }
        self.live_cursor = Some(cursor);
        Ok(())
    }

    pub(crate) fn cursor_shm(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    ) {
        let cursor = if width == 0 || height == 0 || pixels.is_empty() {
            LiveCursor::Hidden
        } else {
            LiveCursor::Shm {
                width,
                height,
                x,
                y,
                hot_x,
                hot_y,
                pixels: pixels.to_vec(),
            }
        };
        for conn in self.streamers.values_mut().filter(|c| c.viewer()) {
            conn.pending_cursor = Some(cursor.clone());
        }
        self.live_cursor = Some(cursor);
    }

    pub(crate) fn begin_destroy_dmabuf(&mut self, id: u64) -> Option<OutMsg<F>> {
        self.live_dmabufs.remove(&id);
        self.live_scanouts
            .retain(|_, s| !matches!(s.dma_present, Some((buf_id, _)) if buf_id == id));
        if matches!(
            self.live_cursor,
            Some(LiveCursor::Dmabuf { buf_id, .. }) if buf_id == id
        ) {
            self.live_cursor = Some(LiveCursor::Hidden);
        }
        if self.streamers.is_empty() {
            return None;
        }
        for conn in self.streamers.values_mut() {
            conn.dirty.retain(|d| self.live_scanouts.contains_key(d));
            if matches!(
                conn.pending_cursor,
                Some(LiveCursor::Dmabuf { buf_id, .. }) if buf_id == id
            ) {
                conn.pending_cursor = Some(LiveCursor::Hidden);
            }
        }
        Some(protocol::encode_destroy_dmabuf(id).cast_no_fd())
    }

    #[cfg(test)]
    pub(crate) fn destroy_dmabuf(&mut self, id: u64) -> Vec<VirtioWrite> {
        if let Some(msg) = self.begin_destroy_dmabuf(id) {
            self.enqueue_control_all(msg)
        } else {
            Vec::new()
        }
    }

    pub(crate) fn begin_scanout_removed(&mut self, display: u32) -> Option<OutMsg<F>> {
        self.live_scanouts.remove(&display);
        if self.live_scanouts.is_empty() {
            self.last_removal = Some(display);
        }
        if self.streamers.is_empty() {
            return None;
        }
        for conn in self.streamers.values_mut() {
            conn.dirty.remove(&display);
        }
        Some(protocol::encode_scanout_removed(display).cast_no_fd())
    }

    #[cfg(test)]
    pub(crate) fn scanout_removed(&mut self, display: u32) -> Vec<VirtioWrite> {
        if let Some(msg) = self.begin_scanout_removed(display) {
            self.enqueue_control_all(msg)
        } else {
            Vec::new()
        }
    }

    pub(crate) fn apply_input(
        &mut self,
        conn_id: u64,
        device: InputDevice,
        payload: &[u8],
    ) -> Option<VirtioWrite> {
        if !self.is_primary_conn(conn_id) {
            return None;
        }
        let conn = self.streamers.get_mut(&conn_id)?;
        if device == InputDevice::MacGesture {
            if !self.vmapple || !self.trackpad_connected {
                return None;
            }
            conn.mac_gestures.observe(MacGesture::decode(payload)?);
        } else if device == InputDevice::Trackpad {
            if self.vmapple {
                return None;
            }
            let update = vvv_bridge_proto::input::TrackpadTransform::decode(payload)?;
            conn.scrolling = update.scale != 0.0;
        } else if device == InputDevice::Touch {
            for ev in iter_events(payload) {
                if ev.kind == EV_ABS {
                    if ev.code == ABS_MT_SLOT
                        && let Ok(slot) = u16::try_from(ev.value)
                        && slot <= 10
                    {
                        conn.current_touch_slot = slot;
                    } else if ev.code == ABS_MT_TRACKING_ID {
                        if ev.value >= 0 {
                            conn.active_touch_slots.insert(conn.current_touch_slot);
                        } else {
                            conn.active_touch_slots.remove(&conn.current_touch_slot);
                        }
                    }
                } else if ev.kind == EV_KEY {
                    if ev.value != 0 {
                        conn.pressed_touch_buttons.insert(ev.code);
                    } else {
                        conn.pressed_touch_buttons.remove(&ev.code);
                    }
                }
            }
        } else {
            let held = match device {
                InputDevice::Keyboard => &mut conn.pressed_keys,
                InputDevice::Tablet => &mut conn.pressed_buttons,
                InputDevice::Mouse => &mut conn.pressed_mouse_buttons,
                InputDevice::Gamepad => &mut conn.pressed_gamepad_buttons,
                InputDevice::Touch | InputDevice::Trackpad | InputDevice::MacGesture => {
                    unreachable!()
                }
            };
            for ev in iter_events(payload) {
                if ev.kind == EV_KEY {
                    if ev.value != 0 {
                        held.insert(ev.code);
                    } else {
                        held.remove(&ev.code);
                    }
                }
            }
        }
        let write = VirtioWrite {
            device,
            bytes: payload.to_vec(),
        };
        if let Some((Some(phase), _)) = write.scroll() {
            // Older streamers can mark phased motion in a tablet report.
            // It must never reach the mouse on the direct Mac route.
            if self.vmapple {
                return None;
            }
            conn.scrolling = matches!(
                phase,
                ScrollPhase::Begin | ScrollPhase::Update | ScrollPhase::Momentum
            );
        }
        Some(write)
    }

    fn seat_join(
        &mut self,
        conn_id: u64,
        client_viewer_id: u64,
        protocol: SeatProtocol,
    ) -> Vec<VirtioWrite> {
        if self
            .seat_members
            .iter()
            .any(|m| m.conn_id == conn_id && m.client_viewer_id == client_viewer_id)
        {
            return Vec::new();
        }
        if self.seat_members.len() >= protocol::MAX_SEAT_MEMBERS {
            return Vec::new();
        }
        let old_primary = self.primary_member();
        self.next_seat_id += 1;
        let global_id = self.next_seat_id;
        self.seat_members.push(SeatMemberWire {
            global_id,
            conn_id,
            client_viewer_id,
            protocol,
            preferred: None,
        });
        let mut writes = self.broadcast_seat_state();
        if self.seat_members.len() > 1
            && let Some((x, y)) = self.primary_pointer
        {
            for (&other_id, other_conn) in &mut self.streamers {
                if other_conn.viewer()
                    && Some(other_id) != self.seat_members.first().map(|m| m.conn_id)
                {
                    other_conn.pending_pointer = Some((x, y));
                }
            }
        }
        writes.extend(self.on_primary_changed(old_primary));
        writes
    }

    fn seat_leave(&mut self, conn_id: u64, client_viewer_id: u64, now_ns: u64) -> Vec<VirtioWrite> {
        let old_primary = self.primary_member();
        let Some(idx) = self
            .seat_members
            .iter()
            .position(|m| m.conn_id == conn_id && m.client_viewer_id == client_viewer_id)
        else {
            return Vec::new();
        };
        self.seat_members.remove(idx);
        self.streamers
            .get_mut(&conn_id)
            .unwrap()
            .viewer_hdr
            .remove(&client_viewer_id);
        let mut writes = Vec::new();
        if idx == 0 {
            if let Some(conn) = self.streamers.get_mut(&conn_id) {
                writes.extend(conn.release_all_inputs());
            }
            self.update_promotion_for_new_primary(now_ns);
        }
        writes.extend(self.broadcast_seat_state());
        writes.extend(self.on_primary_changed(old_primary));
        writes
    }

    fn seat_layout(
        &mut self,
        conn_id: u64,
        client_viewer_id: u64,
        layout: SeatLayoutWire,
    ) -> Vec<VirtioWrite> {
        let Some(member) = self
            .seat_members
            .iter_mut()
            .find(|m| m.conn_id == conn_id && m.client_viewer_id == client_viewer_id)
        else {
            return Vec::new();
        };
        if member.preferred == Some(layout) {
            return Vec::new();
        }
        member.preferred = Some(layout);
        self.broadcast_seat_state()
    }

    fn seat_take_control(
        &mut self,
        conn_id: u64,
        client_viewer_id: u64,
        now_ns: u64,
    ) -> Vec<VirtioWrite> {
        let Some(idx) = self
            .seat_members
            .iter()
            .position(|m| m.conn_id == conn_id && m.client_viewer_id == client_viewer_id)
        else {
            return Vec::new();
        };
        if idx == 0 {
            return Vec::new();
        }
        let old_primary = self.primary_member();
        let old_primary_conn = self.seat_members[0].conn_id;
        let promoted = self.seat_members.remove(idx);
        self.seat_members.insert(0, promoted);
        let mut writes = Vec::new();
        if let Some(old_conn) = self.streamers.get_mut(&old_primary_conn) {
            writes.extend(old_conn.release_all_inputs());
        }
        self.update_promotion_for_new_primary(now_ns);
        writes.extend(self.broadcast_seat_state());
        writes.extend(self.on_primary_changed(old_primary));
        writes
    }

    fn queue_vdagent_bytes(&mut self, bytes: &[u8]) {
        if !self.vdagent_connected {
            return;
        }
        if self.vdagent_out.len() + bytes.len() <= MAX_VDAGENT_OUT_BYTES {
            self.vdagent_out.extend(bytes);
        } else {
            eprintln!("vvv-bridge: vdagent output queue full, dropping message");
        }
    }

    fn queue_vdagent_msg(&mut self, msg: &VdagentMessage) {
        if !self.vdagent_connected {
            return;
        }
        let encoded = self.vdagent_codec.encode(VDP_CLIENT_PORT, msg);
        self.queue_vdagent_bytes(&encoded);
    }

    pub(crate) fn connect_vdagent(&mut self) {
        self.vdagent_connected = true;
        self.vdagent_codec.reset();
        self.vdagent_out.clear();
        let announce = self.vdagent_codec.encode_announce(VDP_CLIENT_PORT, true);
        self.queue_vdagent_bytes(&announce);
    }

    pub(crate) fn disconnect_vdagent(&mut self) -> Vec<VirtioWrite> {
        self.vdagent_connected = false;
        self.vdagent_codec.reset();
        self.vdagent_out.clear();
        let mut writes = Vec::new();
        while let Some(req) = self.pending_guest_reqs.pop_front() {
            if !req.abandoned && self.streamers.contains_key(&req.conn_id) {
                let msg = protocol::encode_clipboard_data(
                    req.client_viewer_id,
                    req.viewer_req_id,
                    None,
                    &[],
                )
                .cast_no_fd();
                writes.extend(self.enqueue_control_to(req.conn_id, msg));
            }
        }
        self.pending_viewer_reqs.clear();
        if matches!(self.clipboard_owner, ClipboardOwner::Guest { .. }) {
            self.clipboard_owner = ClipboardOwner::None;
            if let Some((c, v)) = self.primary_member() {
                let msg = protocol::encode_clipboard_grab(v, 0).cast_no_fd();
                writes.extend(self.enqueue_control_to(c, msg));
            }
        }
        writes
    }

    fn pump_next_guest_clipboard_req(&mut self) {
        if !self.vdagent_connected
            || !self
                .vdagent_codec
                .negotiated_cap(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND)
        {
            return;
        }
        if let Some(front) = self.pending_guest_reqs.front_mut()
            && !front.sent_to_guest
        {
            front.sent_to_guest = true;
            let data_type = front.format.vdagent_type();
            self.queue_vdagent_msg(&VdagentMessage::ClipboardRequest {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                data_type,
            });
        }
    }

    fn expire_clipboard_requests(&mut self, now_ns: u64) -> Vec<VirtioWrite> {
        let mut writes = Vec::new();
        let mut front_popped = false;
        while let Some(front) = self.pending_guest_reqs.front() {
            if now_ns < front.deadline_ns {
                break;
            }
            let req = self.pending_guest_reqs.pop_front().unwrap();
            front_popped = true;
            if !req.abandoned && self.streamers.contains_key(&req.conn_id) {
                let msg = protocol::encode_clipboard_data(
                    req.client_viewer_id,
                    req.viewer_req_id,
                    None,
                    &[],
                )
                .cast_no_fd();
                writes.extend(self.enqueue_control_to(req.conn_id, msg));
            }
        }
        if front_popped {
            self.pump_next_guest_clipboard_req();
        }

        let mut i = 0;
        while i < self.pending_viewer_reqs.len() {
            if now_ns >= self.pending_viewer_reqs[i].deadline_ns {
                self.pending_viewer_reqs.remove(i);
                self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                    selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    data_type: VD_AGENT_CLIPBOARD_NONE,
                    data: Vec::new(),
                });
            } else {
                i += 1;
            }
        }
        writes
    }

    fn on_primary_changed(&mut self, old_primary: Option<(u64, u64)>) -> Vec<VirtioWrite> {
        let new_primary = self.primary_member();
        if old_primary == new_primary {
            return Vec::new();
        }
        let mut writes = Vec::new();

        // Cancel any viewer->guest clipboard fetches belonging to non-primary viewers.
        let mut idx = 0;
        while idx < self.pending_guest_reqs.len() {
            let req = self.pending_guest_reqs[idx];
            if Some((req.conn_id, req.client_viewer_id)) != new_primary {
                if !req.abandoned && self.streamers.contains_key(&req.conn_id) {
                    let msg = protocol::encode_clipboard_data(
                        req.client_viewer_id,
                        req.viewer_req_id,
                        None,
                        &[],
                    )
                    .cast_no_fd();
                    writes.extend(self.enqueue_control_to(req.conn_id, msg));
                }
                if req.sent_to_guest {
                    // Keep placeholder until guest answers or times out so FIFO stays aligned.
                    self.pending_guest_reqs[idx].abandoned = true;
                    idx += 1;
                } else {
                    self.pending_guest_reqs.remove(idx);
                }
            } else {
                idx += 1;
            }
        }
        self.pump_next_guest_clipboard_req();

        // Cancel any guest->viewer fetches waiting on the old primary.
        while self.pending_viewer_reqs.pop_front().is_some() {
            self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                data_type: VD_AGENT_CLIPBOARD_NONE,
                data: Vec::new(),
            });
        }

        match self.clipboard_owner {
            ClipboardOwner::Viewer {
                conn_id,
                client_viewer_id,
                ..
            } if Some((conn_id, client_viewer_id)) != new_primary => {
                self.clipboard_owner = ClipboardOwner::None;
                if self.vdagent_codec.peer_announced() {
                    self.queue_vdagent_msg(&VdagentMessage::ClipboardRelease {
                        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    });
                }
            }
            ClipboardOwner::Guest { formats } if formats != 0 => {
                if let Some((old_c, old_v)) = old_primary
                    && self.streamers.contains_key(&old_c)
                {
                    let msg = protocol::encode_clipboard_grab(old_v, 0).cast_no_fd();
                    writes.extend(self.enqueue_control_to(old_c, msg));
                }
                if let Some((new_c, new_v)) = new_primary {
                    let msg = protocol::encode_clipboard_grab(new_v, formats).cast_no_fd();
                    writes.extend(self.enqueue_control_to(new_c, msg));
                }
            }
            _ => {}
        }

        writes
    }

    fn handle_viewer_clipboard_grab(
        &mut self,
        conn_id: u64,
        client_viewer_id: u64,
        formats_mask: u8,
    ) {
        if !self.is_primary_member(conn_id, client_viewer_id) {
            return;
        }
        let mask = formats_mask & ClipboardFormat::ALL_MASK;

        // Supersede any stale guest->viewer requests from an earlier grab.
        while self.pending_viewer_reqs.pop_front().is_some() {
            self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                data_type: VD_AGENT_CLIPBOARD_NONE,
                data: Vec::new(),
            });
        }

        if mask == 0 {
            if matches!(
                self.clipboard_owner,
                ClipboardOwner::Viewer {
                    conn_id: c,
                    client_viewer_id: v,
                    ..
                } if (c, v) == (conn_id, client_viewer_id)
            ) {
                self.clipboard_owner = ClipboardOwner::None;
                if self.vdagent_codec.peer_announced() {
                    self.queue_vdagent_msg(&VdagentMessage::ClipboardRelease {
                        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    });
                }
            }
            return;
        }

        self.clipboard_owner = ClipboardOwner::Viewer {
            conn_id,
            client_viewer_id,
            formats: mask,
        };
        if self.vdagent_codec.peer_announced()
            && self
                .vdagent_codec
                .negotiated_cap(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND)
        {
            let types: Vec<u32> = ClipboardFormat::formats_from_mask(mask)
                .into_iter()
                .map(ClipboardFormat::vdagent_type)
                .collect();
            self.queue_vdagent_msg(&VdagentMessage::ClipboardGrab {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                types,
            });
        }
    }

    fn handle_viewer_clipboard_request(
        &mut self,
        conn_id: u64,
        client_viewer_id: u64,
        request_id: u32,
        format: ClipboardFormat,
        now_ns: u64,
    ) -> Vec<VirtioWrite> {
        let valid = self.is_primary_member(conn_id, client_viewer_id)
            && self.vdagent_connected
            && self
                .vdagent_codec
                .negotiated_cap(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND)
            && self.pending_guest_reqs.len() < MAX_PENDING_CLIPBOARD_REQS
            && matches!(
                self.clipboard_owner,
                ClipboardOwner::Guest { formats } if (formats & format.bit()) != 0
            );
        if !valid {
            let msg = protocol::encode_clipboard_data(client_viewer_id, request_id, None, &[])
                .cast_no_fd();
            return self.enqueue_control_to(conn_id, msg);
        }
        self.pending_guest_reqs.push_back(PendingGuestReq {
            conn_id,
            client_viewer_id,
            viewer_req_id: request_id,
            format,
            deadline_ns: now_ns.saturating_add(CLIPBOARD_TIMEOUT_NS),
            sent_to_guest: false,
            abandoned: false,
        });
        self.pump_next_guest_clipboard_req();
        Vec::new()
    }

    fn handle_viewer_clipboard_data(
        &mut self,
        conn_id: u64,
        client_viewer_id: u64,
        request_id: u32,
        format: Option<ClipboardFormat>,
        data: Vec<u8>,
    ) {
        let Some(pos) = self.pending_viewer_reqs.iter().position(|r| {
            r.bridge_req_id == request_id
                && r.conn_id == conn_id
                && r.client_viewer_id == client_viewer_id
        }) else {
            return;
        };
        let req = self.pending_viewer_reqs.remove(pos).unwrap();
        match format {
            Some(fmt) if fmt == req.format && data.len() <= MAX_CLIPBOARD_PAYLOAD => {
                let payload = if fmt == ClipboardFormat::Utf8Text {
                    normalize_utf8_lf(&data)
                } else {
                    data
                };
                self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                    selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    data_type: fmt.vdagent_type(),
                    data: payload,
                });
            }
            _ => {
                self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                    selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    data_type: VD_AGENT_CLIPBOARD_NONE,
                    data: Vec::new(),
                });
            }
        }
    }

    pub(crate) fn feed_vdagent_bytes(&mut self, chunk: &[u8], now_ns: u64) -> Vec<VirtioWrite> {
        self.last_now_ns = now_ns;
        let messages = match self.vdagent_codec.feed(chunk) {
            Ok(msgs) => msgs,
            Err(err) => {
                eprintln!("vvv-bridge: malformed guest vdagent stream ({err}), resetting");
                return self.disconnect_vdagent();
            }
        };
        let mut writes = Vec::new();
        for msg in messages {
            match msg {
                VdagentMessage::AnnounceCapabilities { request, .. } => {
                    // Guest agent (re)started: fail stale pending guest fetches.
                    while let Some(req) = self.pending_guest_reqs.pop_front() {
                        if !req.abandoned && self.streamers.contains_key(&req.conn_id) {
                            let m = protocol::encode_clipboard_data(
                                req.client_viewer_id,
                                req.viewer_req_id,
                                None,
                                &[],
                            )
                            .cast_no_fd();
                            writes.extend(self.enqueue_control_to(req.conn_id, m));
                        }
                    }
                    self.pending_viewer_reqs.clear();
                    if request {
                        let reply = self.vdagent_codec.encode_announce(VDP_CLIENT_PORT, false);
                        self.queue_vdagent_bytes(&reply);
                    }
                    if self
                        .vdagent_codec
                        .negotiated_cap(vdagent::VD_AGENT_CAP_MAX_CLIPBOARD)
                    {
                        self.queue_vdagent_msg(&VdagentMessage::MaxClipboard {
                            max: MAX_CLIPBOARD_PAYLOAD as i32,
                        });
                    }
                    // Replay active primary viewer grab if a viewer currently holds the clipboard.
                    if let ClipboardOwner::Viewer { formats, .. } = self.clipboard_owner
                        && formats != 0
                        && self
                            .vdagent_codec
                            .negotiated_cap(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND)
                    {
                        let types: Vec<u32> = ClipboardFormat::formats_from_mask(formats)
                            .into_iter()
                            .map(ClipboardFormat::vdagent_type)
                            .collect();
                        self.queue_vdagent_msg(&VdagentMessage::ClipboardGrab {
                            selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                            types,
                        });
                    } else if matches!(self.clipboard_owner, ClipboardOwner::Guest { .. }) {
                        // Previous guest agent owned clipboard before restarting; clear stale offer.
                        self.clipboard_owner = ClipboardOwner::None;
                        if let Some((c, v)) = self.primary_member() {
                            let m = protocol::encode_clipboard_grab(v, 0).cast_no_fd();
                            writes.extend(self.enqueue_control_to(c, m));
                        }
                    }
                }
                VdagentMessage::ClipboardGrab { selection, types } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        continue;
                    }
                    let mask = ClipboardFormat::mask_from_vdagent_types(&types);
                    if mask == 0 {
                        if matches!(self.clipboard_owner, ClipboardOwner::Guest { .. }) {
                            self.clipboard_owner = ClipboardOwner::None;
                            if let Some((c, v)) = self.primary_member() {
                                let m = protocol::encode_clipboard_grab(v, 0).cast_no_fd();
                                writes.extend(self.enqueue_control_to(c, m));
                            }
                        }
                        continue;
                    }
                    self.clipboard_owner = ClipboardOwner::Guest { formats: mask };
                    if let Some((c, v)) = self.primary_member() {
                        let m = protocol::encode_clipboard_grab(v, mask).cast_no_fd();
                        writes.extend(self.enqueue_control_to(c, m));
                    }
                }
                VdagentMessage::ClipboardRelease { selection } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        continue;
                    }
                    if matches!(self.clipboard_owner, ClipboardOwner::Guest { .. }) {
                        self.clipboard_owner = ClipboardOwner::None;
                        if let Some((c, v)) = self.primary_member() {
                            let m = protocol::encode_clipboard_grab(v, 0).cast_no_fd();
                            writes.extend(self.enqueue_control_to(c, m));
                        }
                    }
                }
                VdagentMessage::ClipboardRequest {
                    selection,
                    data_type,
                } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                            selection,
                            data_type: VD_AGENT_CLIPBOARD_NONE,
                            data: Vec::new(),
                        });
                        continue;
                    }
                    let Some(format) = ClipboardFormat::from_vdagent_type(data_type) else {
                        self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                            selection,
                            data_type: VD_AGENT_CLIPBOARD_NONE,
                            data: Vec::new(),
                        });
                        continue;
                    };
                    let target = match self.clipboard_owner {
                        ClipboardOwner::Viewer {
                            conn_id,
                            client_viewer_id,
                            formats,
                        } if self.is_primary_member(conn_id, client_viewer_id)
                            && (formats & format.bit()) != 0
                            && self.pending_viewer_reqs.len() < MAX_PENDING_CLIPBOARD_REQS =>
                        {
                            Some((conn_id, client_viewer_id))
                        }
                        _ => None,
                    };
                    let Some((conn_id, client_viewer_id)) = target else {
                        self.queue_vdagent_msg(&VdagentMessage::ClipboardData {
                            selection,
                            data_type: VD_AGENT_CLIPBOARD_NONE,
                            data: Vec::new(),
                        });
                        continue;
                    };
                    self.next_clipboard_req_id = self.next_clipboard_req_id.wrapping_add(1).max(1);
                    let req_id = self.next_clipboard_req_id;
                    self.pending_viewer_reqs.push_back(PendingViewerReq {
                        bridge_req_id: req_id,
                        conn_id,
                        client_viewer_id,
                        format,
                        deadline_ns: now_ns.saturating_add(CLIPBOARD_TIMEOUT_NS),
                    });
                    let m = protocol::encode_clipboard_request(client_viewer_id, req_id, format)
                        .cast_no_fd();
                    writes.extend(self.enqueue_control_to(conn_id, m));
                }
                VdagentMessage::ClipboardData {
                    selection,
                    data_type,
                    data,
                } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        continue;
                    }
                    let Some(req) = self.pending_guest_reqs.front().copied() else {
                        continue;
                    };
                    if !req.sent_to_guest {
                        continue;
                    }
                    self.pending_guest_reqs.pop_front();
                    self.pump_next_guest_clipboard_req();
                    if req.abandoned || !self.streamers.contains_key(&req.conn_id) {
                        continue;
                    }
                    let fmt = ClipboardFormat::from_vdagent_type(data_type)
                        .filter(|&f| f == req.format && data.len() <= MAX_CLIPBOARD_PAYLOAD);
                    let payload = match fmt {
                        Some(ClipboardFormat::Utf8Text) => normalize_utf8_lf(&data),
                        Some(_) => data,
                        None => Vec::new(),
                    };
                    let m = protocol::encode_clipboard_data(
                        req.client_viewer_id,
                        req.viewer_req_id,
                        fmt,
                        &payload,
                    )
                    .cast_no_fd();
                    writes.extend(self.enqueue_control_to(req.conn_id, m));
                }
                VdagentMessage::ClientDisconnected => {
                    while let Some(req) = self.pending_guest_reqs.pop_front() {
                        if !req.abandoned && self.streamers.contains_key(&req.conn_id) {
                            let m = protocol::encode_clipboard_data(
                                req.client_viewer_id,
                                req.viewer_req_id,
                                None,
                                &[],
                            )
                            .cast_no_fd();
                            writes.extend(self.enqueue_control_to(req.conn_id, m));
                        }
                    }
                    self.pending_viewer_reqs.clear();
                    if matches!(self.clipboard_owner, ClipboardOwner::Guest { .. }) {
                        self.clipboard_owner = ClipboardOwner::None;
                        if let Some((c, v)) = self.primary_member() {
                            let m = protocol::encode_clipboard_grab(v, 0).cast_no_fd();
                            writes.extend(self.enqueue_control_to(c, m));
                        }
                    }
                }
                VdagentMessage::MaxClipboard { .. } | VdagentMessage::Unknown { .. } => {}
            }
        }
        writes
    }

    fn update_pointer_pos(&mut self, conn_id: u64, x: i32, y: i32) {
        if !self.is_primary_conn(conn_id) {
            return;
        }
        self.primary_pointer = Some((x, y));
        if self.seat_members.len() > 1 {
            for (&other_id, other_conn) in &mut self.streamers {
                if other_conn.viewer() && other_id != conn_id {
                    other_conn.pending_pointer = Some((x, y));
                }
            }
        }
    }

    pub(crate) fn feed_streamer_bytes(
        &mut self,
        conn_id: u64,
        chunk: &[u8],
        now_ns: u64,
    ) -> StreamerFeedResult {
        self.last_now_ns = now_ns;
        let mut out = StreamerFeedResult::default();
        let Some(conn) = self.streamers.get_mut(&conn_id) else {
            return out;
        };
        conn.read_buf.extend_from_slice(chunk);
        loop {
            let Some(conn_ref) = self.streamers.get(&conn_id) else {
                out.disconnected = true;
                break;
            };
            match decode_streamer_command(&conn_ref.read_buf) {
                DecodeFrame::Incomplete => break,
                DecodeFrame::Invalid(reason) => {
                    eprintln!(
                        "vvv-bridge: invalid streamer {conn_id} frame ({reason}), disconnecting"
                    );
                    out.resizes.clear();
                    out.writes.extend(self.disconnect_streamer(conn_id, now_ns));
                    out.disconnected = true;
                    break;
                }
                DecodeFrame::Complete { value, consumed } => {
                    self.streamers
                        .get_mut(&conn_id)
                        .unwrap()
                        .read_buf
                        .drain(..consumed);
                    // The subscription fixes the socket's role for its lifetime.
                    let role = self.streamers[&conn_id].role;
                    let allowed = match value {
                        StreamerCommand::Subscribe(_) => role.is_none(),
                        StreamerCommand::NextFrame(_) => role == Some(Subscription::Preview),
                        _ => role == Some(Subscription::Viewer),
                    };
                    if !allowed {
                        out.resizes.clear();
                        out.writes.extend(self.disconnect_streamer(conn_id, now_ns));
                        out.disconnected = true;
                        break;
                    }
                    match value {
                        StreamerCommand::Subscribe(role) => self.subscribe(conn_id, role),
                        StreamerCommand::NextFrame(request) => {
                            let conn = self.streamers.get_mut(&conn_id).unwrap();
                            conn.requested = request != PreviewRequest::Pause;
                            match request {
                                PreviewRequest::Replay => {
                                    conn.dirty.extend(self.live_scanouts.keys().copied())
                                }
                                PreviewRequest::Pause => {
                                    // Ordered behind any partial write, ahead of a subsequent replay.
                                    out.writes.extend(self.enqueue_control_to(
                                        conn_id,
                                        protocol::next_frame(request).cast_no_fd(),
                                    ));
                                }
                                PreviewRequest::Next => {}
                            }
                        }
                        StreamerCommand::ScanoutFormat(format) => {
                            self.streamers.get_mut(&conn_id).unwrap().format = format;
                        }
                        StreamerCommand::Input { device, events } => {
                            if let Some(w) = self.apply_input(conn_id, device, &events) {
                                out.writes.push(w);
                            }
                        }
                        StreamerCommand::Resize {
                            width,
                            height,
                            dpi,
                            refresh_hz,
                        } => {
                            if self.is_primary_conn(conn_id) {
                                out.resizes.push((width, height, dpi, refresh_hz));
                            }
                        }
                        StreamerCommand::SeatJoin {
                            client_viewer_id,
                            protocol,
                        } => {
                            out.writes
                                .extend(self.seat_join(conn_id, client_viewer_id, protocol));
                        }
                        StreamerCommand::SeatHdr {
                            client_viewer_id,
                            hdr,
                        } => {
                            if self.seat_members.iter().any(|m| {
                                m.conn_id == conn_id
                                    && m.client_viewer_id == client_viewer_id
                                    && m.protocol == SeatProtocol::Apple
                            }) {
                                self.streamers
                                    .get_mut(&conn_id)
                                    .unwrap()
                                    .viewer_hdr
                                    .insert(client_viewer_id, hdr);
                            }
                        }
                        StreamerCommand::SeatLeave { client_viewer_id } => {
                            out.writes
                                .extend(self.seat_leave(conn_id, client_viewer_id, now_ns));
                        }
                        StreamerCommand::SeatLayout {
                            client_viewer_id,
                            layout,
                        } => {
                            out.writes
                                .extend(self.seat_layout(conn_id, client_viewer_id, layout));
                        }
                        StreamerCommand::SeatTakeControl { client_viewer_id } => {
                            out.writes.extend(self.seat_take_control(
                                conn_id,
                                client_viewer_id,
                                now_ns,
                            ));
                        }
                        StreamerCommand::PointerPos { x, y } => {
                            self.update_pointer_pos(conn_id, x, y);
                        }
                        StreamerCommand::ClipboardGrab {
                            client_viewer_id,
                            formats_mask,
                        } => {
                            self.handle_viewer_clipboard_grab(
                                conn_id,
                                client_viewer_id,
                                formats_mask,
                            );
                        }
                        StreamerCommand::ClipboardRequest {
                            client_viewer_id,
                            request_id,
                            format,
                        } => {
                            out.writes.extend(self.handle_viewer_clipboard_request(
                                conn_id,
                                client_viewer_id,
                                request_id,
                                format,
                                now_ns,
                            ));
                        }
                        StreamerCommand::ClipboardData {
                            client_viewer_id,
                            request_id,
                            format,
                            data,
                        } => {
                            self.handle_viewer_clipboard_data(
                                conn_id,
                                client_viewer_id,
                                request_id,
                                format,
                                data,
                            );
                        }
                    }
                }
            }
        }
        out
    }
}

fn build_release_packet(held: &mut BTreeSet<u16>) -> Option<Vec<u8>> {
    if held.is_empty() {
        return None;
    }
    let events: Vec<_> = held
        .iter()
        .copied()
        .map(|code| VirtioInputEvent::key(code, false))
        .collect();
    held.clear();
    Some(encode_report(&events))
}
