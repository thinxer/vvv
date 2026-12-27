//! One AppleVirtualPlatformHIDBridge PCI function with four HID services.
mod event;
mod keys;

use anyhow::{Context, Result};
use base::{EventToken, RawDescriptor, WaitContext, WorkerThread};
use devices::virtio::{DeviceType, Interrupt, Queue, VirtioDevice};
use std::{
    collections::BTreeMap,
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
    Kill,
}

pub struct Device {
    dir: PathBuf,
    worker: Option<WorkerThread<()>>,
}

impl Device {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, worker: None }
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
}

impl Inputs {
    fn connect(dir: &Path) -> Result<Self> {
        Ok(Self {
            pointer: Source::connect(dir, "mouse.sock")?,
            keyboard: Source::connect(dir, "keyboard.sock")?,
            mouse: Source::connect(dir, "mouse-rel.sock")?,
            gestures: Source::connect(dir, mac_gesture::SOCKET_NAME)?,
        })
    }

    fn sockets(&self) -> [(&UnixStream, Token); 4] {
        [
            (&self.gestures.stream, Token::Gestures),
            (&self.keyboard.stream, Token::Keyboard),
            (&self.mouse.stream, Token::Mouse),
            (&self.pointer.stream, Token::Pointer),
        ]
    }
}

fn run(mut rx: Queue, mut cmd: Queue, dir: PathBuf, kill: &base::Event) -> Result<()> {
    let wait = WaitContext::build_with(&[
        (rx.event(), Token::Rx),
        (cmd.event(), Token::Cmd),
        (kill, Token::Kill),
    ])?;
    let mut sources: Option<Inputs> = None;
    let mut reading = false;
    let mut mouse = event::Mouse::default();
    let mut pointer = event::AbsolutePointer::default();
    let mut pending = event::services();
    loop {
        while let Some(msg) = pending.front()
            && let Some(mut d) = rx.pop()
        {
            // Return a short guest buffer unused. HID records cannot be split.
            if d.writer.available_bytes() >= msg.len() {
                d.writer.write_all(msg)?;
                pending.pop_front();
            }
            rx.add_used(d);
            rx.trigger_interrupt();
        }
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
                            *inputs = Some(Inputs::connect(&dir)?);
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
        // As for AppleTablet, give each descriptor table a full 4 KiB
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
        self.worker = Some(WorkerThread::start(self.debug_label(), move |kill| {
            if let Err(e) = run(rx, cmd, dir, &kill) {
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
    fn hid_descriptor_tables_fill_a_page() {
        let dev = Device::new(PathBuf::new());
        assert_eq!(dev.queue_max_sizes(), &[256, 256]);
    }

    #[test]
    fn split_stream_records_keep_independent_offsets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bind = |name: &str| std::os::unix::net::UnixListener::bind(dir.path().join(name));
        let k = bind("keyboard.sock")?;
        let m = bind("mouse-rel.sock")?;
        let t = bind(mac_gesture::SOCKET_NAME)?;
        let p = bind("mouse.sock")?;
        let mut inputs = Inputs::connect(dir.path())?;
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
        Ok(())
    }
}
