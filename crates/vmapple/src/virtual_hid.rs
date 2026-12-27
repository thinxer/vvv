//! One AppleVirtualPlatformHIDBridge PCI function for all guest input.
mod event;
mod keys;
mod touch;

use anyhow::{Context, Result};
use base::{EventToken, RawDescriptor, WaitContext, WorkerThread};
use devices::virtio::{DeviceType, Interrupt, Queue, VirtioDevice};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};
use vm_memory::GuestMemory;
use vvv_bridge_proto::{
    VirtioInputEvent,
    mac_gesture::{self, MacGesture},
};

#[derive(EventToken)]
enum Token {
    Cmd,
    Rx,
    Gestures,
    Keyboard,
    Mouse,
    Pointer,
    Touch,
    Kill,
}

pub struct Device {
    dir: PathBuf,
    touchscreen: bool,
    worker: Option<WorkerThread<()>>,
}

impl Device {
    pub fn new(dir: PathBuf, touchscreen: bool) -> Self {
        Self {
            dir,
            touchscreen,
            worker: None,
        }
    }
}

// A stream may split a sample across reads. Keep an independent partial
// sample per socket and read at most one record per ready source per turn.
struct Source<const N: usize> {
    stream: UnixStream,
    buf: [u8; N],
    offset: usize,
}

impl<const N: usize> Source<N> {
    fn connect(dir: &Path, name: &str) -> Result<Self> {
        let stream =
            UnixStream::connect(dir.join(name)).with_context(|| format!("connect {name}"))?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            buf: [0; N],
            offset: 0,
        })
    }

    fn read(&mut self) -> Result<Option<[u8; N]>> {
        match self.stream.read(&mut self.buf[self.offset..]) {
            Ok(0) => anyhow::bail!("bridge disconnected"),
            Ok(n) => self.offset += n,
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        }
        if self.offset != N {
            return Ok(None);
        }
        self.offset = 0;
        Ok(Some(self.buf))
    }
}

type Evdev = Source<{ VirtioInputEvent::WIRE_SIZE }>;

struct Inputs {
    gestures: Source<{ MacGesture::SIZE }>,
    keyboard: Evdev,
    mouse: Evdev,
    pointer: Evdev,
    touch: Option<Evdev>,
}

impl Inputs {
    fn connect(dir: &Path, touchscreen: bool) -> Result<Self> {
        Ok(Self {
            pointer: Source::connect(dir, "mouse.sock")?,
            touch: touchscreen
                .then(|| Source::connect(dir, "touch.sock"))
                .transpose()?,
            keyboard: Source::connect(dir, "keyboard.sock")?,
            mouse: Source::connect(dir, "mouse-rel.sock")?,
            gestures: Source::connect(dir, mac_gesture::SOCKET_NAME)?,
        })
    }

    fn sockets(&self) -> impl Iterator<Item = (&UnixStream, Token)> {
        [
            (&self.gestures.stream, Token::Gestures),
            (&self.keyboard.stream, Token::Keyboard),
            (&self.mouse.stream, Token::Mouse),
            (&self.pointer.stream, Token::Pointer),
        ]
        .into_iter()
        .chain(self.touch.as_ref().map(|v| (&v.stream, Token::Touch)))
    }
}

// On macOS 27.3 the guest initially posts four 2048-byte buffers. Leave
// any remaining attaches (including the touchscreen) queued until it
// returns a buffer, and never split an HID message between descriptors.
fn flush(rx: &mut Queue, pending: &mut VecDeque<Vec<u8>>) -> Result<()> {
    while let Some(msg) = pending.front()
        && let Some(mut d) = rx.pop()
    {
        if d.writer.available_bytes() >= msg.len() {
            d.writer.write_all(msg)?;
            pending.pop_front();
        }
        rx.add_used(d);
        rx.trigger_interrupt();
    }
    Ok(())
}

fn run(
    mut rx: Queue,
    mut cmd: Queue,
    dir: PathBuf,
    touchscreen: bool,
    kill: &base::Event,
) -> Result<()> {
    let wait = WaitContext::build_with(&[
        (rx.event(), Token::Rx),
        (cmd.event(), Token::Cmd),
        (kill, Token::Kill),
    ])?;
    let mut sources: Option<Inputs> = None;
    let mut reading = false;
    let mut mouse = event::Mouse::default();
    let mut pointer = event::AbsolutePointer::default();
    let mut touch = touch::Touchscreen::default();
    let mut pending = event::services(touchscreen);
    loop {
        flush(&mut rx, &mut pending)?;
        // Limit buffering to the attach messages or a single poll batch.
        // Leave further samples on their sockets until the guest catches up.
        if let Some(inputs) = &sources
            && pending.is_empty() != reading
        {
            for (socket, token) in inputs.sockets() {
                if reading {
                    wait.delete(socket)?;
                } else {
                    wait.add(socket, token)?;
                }
            }
            reading = pending.is_empty();
        }
        for event in wait.wait()? {
            match (event.token, &mut sources) {
                (Token::Kill, _) => return Ok(()),
                (Token::Rx, _) => {
                    rx.event().wait()?;
                }
                (Token::Cmd, inputs) => {
                    cmd.event().wait()?;
                    while let Some(d) = cmd.pop() {
                        // The guest sets properties on open. Acknowledge the
                        // first command before exposing input to the bridge.
                        cmd.add_used(d);
                        cmd.trigger_interrupt();
                        if inputs.is_none() {
                            *inputs = Some(Inputs::connect(&dir, touchscreen)?);
                            eprintln!("virtual HID: guest service ready");
                        }
                    }
                }
                (Token::Gestures, Some(inputs)) => {
                    if let Some(bytes) = inputs.gestures.read()?
                        && let Some(g) = MacGesture::decode(&bytes)
                    {
                        pending.push_back(event::gesture(g));
                    }
                }
                (Token::Keyboard, Some(inputs)) => {
                    if let Some(bytes) = inputs.keyboard.read()? {
                        let ev = VirtioInputEvent::from_le_bytes(bytes);
                        pending.extend(event::keyboard(ev));
                    }
                }
                (Token::Mouse, Some(inputs)) => {
                    if let Some(bytes) = inputs.mouse.read()? {
                        mouse.push(VirtioInputEvent::from_le_bytes(bytes), &mut pending);
                    }
                }
                (Token::Pointer, Some(inputs)) => {
                    if let Some(bytes) = inputs.pointer.read()? {
                        pointer.push(VirtioInputEvent::from_le_bytes(bytes), &mut pending);
                    }
                }
                (Token::Touch, Some(inputs)) => {
                    if let Some(src) = &mut inputs.touch
                        && let Some(bytes) = src.read()?
                    {
                        touch.push(VirtioInputEvent::from_le_bytes(bytes), &mut pending);
                    }
                }
                (_, None) => anyhow::bail!("input before HID service open"),
            }
        }
    }
}

impl VirtioDevice for Device {
    fn debug_label(&self) -> String {
        "virtual-hid".into()
    }
    fn keep_rds(&self) -> Vec<RawDescriptor> {
        Vec::new()
    }
    fn device_type(&self) -> DeviceType {
        DeviceType::Input
    }
    fn queue_max_sizes(&self) -> &[u16] {
        // Give each descriptor table a full 4 KiB
        // page so Darwin can place the available and used rings separately.
        &[256, 256]
    }
    fn features(&self) -> u64 {
        1 << 32
    }
    fn activate(
        &mut self,
        _: GuestMemory,
        _: Interrupt,
        mut qs: BTreeMap<usize, Queue>,
    ) -> Result<()> {
        let rx = qs.remove(&0).context("event queue")?;
        let cmd = qs.remove(&1).context("command queue")?;
        let dir = self.dir.clone();
        let touchscreen = self.touchscreen;
        self.worker = Some(WorkerThread::start(self.debug_label(), move |kill| {
            if let Err(e) = run(rx, cmd, dir, touchscreen, &kill) {
                eprintln!("virtual HID: {e:#}");
            }
        }));
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        if let Some(w) = self.worker.take() {
            w.stop();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touchscreen_attaches_when_the_guest_recycles_its_first_buffer() -> Result<()> {
        use base::Event;
        use devices::{IrqLevelEvent, virtio::QueueConfig};
        use virtio_sys::virtio_ring::{VRING_DESC_F_WRITE, vring_desc};
        use vm_memory::GuestAddress;

        let device = Device::new(PathBuf::new(), true);
        let sizes = device.queue_max_sizes();
        let base = crate::kvm::RAM;
        let avail = base + 0x1000;
        let used = base + 0x2000;
        let data = base + 0x3000;
        let mem = GuestMemory::new(&[(GuestAddress(base), 0x5000)])?;
        for i in 0..4u64 {
            let desc = base + i * size_of::<vring_desc>() as u64;
            mem.write_obj_at_addr(data + i * 2048, GuestAddress(desc))?;
            mem.write_obj_at_addr(2048u32, GuestAddress(desc + 8))?;
            mem.write_obj_at_addr(VRING_DESC_F_WRITE as u16, GuestAddress(desc + 12))?;
            mem.write_obj_at_addr(i as u16, GuestAddress(avail + 4 + i * 2))?;
        }
        mem.write_obj_at_addr(4u16, GuestAddress(avail + 2))?;
        let mut cfg = QueueConfig::new(sizes[0], 0);
        cfg.set_desc_table(GuestAddress(base));
        cfg.set_avail_ring(GuestAddress(avail));
        cfg.set_used_ring(GuestAddress(used));
        cfg.set_ready(true);
        let interrupt = Interrupt::new(IrqLevelEvent::new()?, None, 0xffff);
        let mut rx = cfg.activate(&mem, Event::new()?, interrupt)?;
        let mut pending = event::services(true);
        flush(&mut rx, &mut pending)?;
        assert_eq!(pending.len(), 1);
        assert_eq!(mem.read_obj_from_addr::<u16>(GuestAddress(used + 2))?, 4);
        assert_eq!(
            mem.read_obj_from_addr::<[u8; 2]>(GuestAddress(data))?,
            [0, 1]
        );
        mem.write_obj_at_addr(0u16, GuestAddress(avail + 4 + 4 * 2))?;
        mem.write_obj_at_addr(5u16, GuestAddress(avail + 2))?;
        flush(&mut rx, &mut pending)?;
        assert!(pending.is_empty());
        assert_eq!(mem.read_obj_from_addr::<u16>(GuestAddress(used + 2))?, 5);
        assert_eq!(
            mem.read_obj_from_addr::<[u8; 2]>(GuestAddress(data))?,
            [4, 1]
        );
        Ok(())
    }

    #[test]
    fn hid_descriptor_tables_fill_a_page() {
        for touchscreen in [false, true] {
            let dev = Device::new(PathBuf::new(), touchscreen);
            assert_eq!(dev.queue_max_sizes(), &[256, 256]);
        }
    }

    #[test]
    fn split_stream_records_keep_independent_offsets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bind = |name: &str| std::os::unix::net::UnixListener::bind(dir.path().join(name));
        let k = bind("keyboard.sock")?;
        let m = bind("mouse-rel.sock")?;
        let t = bind(mac_gesture::SOCKET_NAME)?;
        let p = bind("mouse.sock")?;
        let mut inputs = Inputs::connect(dir.path(), false)?;
        assert!(inputs.touch.is_none());
        assert_eq!(inputs.sockets().count(), 4);
        let (mut keys, _) = k.accept()?;
        let (mut mouse, _) = m.accept()?;
        let (mut pad, _) = t.accept()?;
        let (mut pointer, _) = p.accept()?;
        keys.write_all(&[1; 3])?;
        pad.write_all(&[3; 9])?;
        pointer.write_all(&[4; 8])?;
        mouse.write_all(&[2; 16])?;
        assert_eq!(inputs.keyboard.read()?, None);
        assert_eq!(inputs.gestures.read()?, None);
        assert_eq!(inputs.pointer.read()?, Some([4; 8]));
        assert_eq!(inputs.mouse.read()?, Some([2; 8]));
        assert_eq!(inputs.mouse.read()?, Some([2; 8]));
        assert_eq!(inputs.keyboard.read()?, None);
        pad.write_all(&[3; 7])?;
        keys.write_all(&[1; 5])?;
        assert_eq!(inputs.gestures.read()?, Some([3; 16]));
        assert_eq!(inputs.keyboard.read()?, Some([1; 8]));
        drop(keys);
        assert!(inputs.keyboard.read().is_err());

        let touch = bind("touch.sock")?;
        let mut inputs = Inputs::connect(dir.path(), true)?;
        assert_eq!(inputs.sockets().count(), 5);
        let (mut contacts, _) = touch.accept()?;
        contacts.write_all(&[5; 8])?;
        assert_eq!(inputs.touch.as_mut().unwrap().read()?, Some([5; 8]));
        Ok(())
    }
}
