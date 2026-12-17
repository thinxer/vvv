//! AppleVideoToolboxParavirtualization transport. Reims in vvv-pvg owns all
//! codec state and resolves the guest's surface IDs against the GPU's mapper.
use anyhow::{Context, Result};
use base::{Event, EventToken, RawDescriptor, WaitContext, WorkerThread};
use devices::virtio::{DeviceType, Interrupt, Queue, VirtioDevice};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use vm_memory::GuestMemory;
use vvv_pvg_proto::video::{self, VideoChannels};

pub struct AppleVideo {
    control: UnixStream,
    active: Option<Active>,
}

impl AppleVideo {
    pub fn new(control: UnixStream) -> Self {
        Self {
            control,
            active: None,
        }
    }
}

struct Active {
    channels: Arc<VideoChannels>,
    stopped: Arc<AtomicBool>,
    _workers: [WorkerThread<()>; 2],
}

impl Drop for Active {
    fn drop(&mut self) {
        // Wake blocking socket I/O before WorkerThread signals the kill events and joins.
        self.stopped.store(true, Ordering::Release);
        self.channels.shutdown();
    }
}

#[derive(EventToken)]
enum Token {
    Kick,
    Kill,
}

fn process(
    mut queue: Queue,
    requests: bool,
    channels: &VideoChannels,
    stopped: &AtomicBool,
    kill: Event,
) -> Result<()> {
    let wait = WaitContext::build_with(&[(queue.event(), Token::Kick), (&kill, Token::Kill)])?;
    let mut data = Vec::new();
    let mut pending = false;
    let mut disconnected = false;
    while !stopped.load(Ordering::Acquire) {
        let Some(mut chain) = queue.pop() else {
            for event in wait.wait()? {
                match event.token {
                    Token::Kick => queue.event().wait()?,
                    Token::Kill => return Ok(()),
                }
            }
            continue;
        };
        if requests {
            let len = chain.reader.available_bytes();
            if chain.writer.available_bytes() >= size_of::<i32>() {
                let status = if disconnected {
                    video::INVALID_SESSION
                } else if len > video::MAX_REQUEST {
                    video::ALLOCATION_FAILED
                } else {
                    data.resize(len, 0);
                    chain.reader.read_exact(&mut data)?;
                    match channels.request(&data) {
                        Ok(status) => status,
                        Err(_) if stopped.load(Ordering::Acquire) => return Ok(()),
                        Err(err) => {
                            // The guest still owns a synchronous waiter. Complete
                            // this and future requests until the next device reset.
                            eprintln!("apple-video-tx: {err}");
                            disconnected = true;
                            channels.shutdown();
                            video::INVALID_SESSION
                        }
                    }
                };
                chain.writer.write_all(&status.to_le_bytes())?;
            }
        } else {
            if !pending
                && let Err(err) = video::receive(&channels.replies, &mut data, video::MAX_REPLY)
            {
                if !stopped.load(Ordering::Acquire) {
                    queue.add_used(chain);
                    queue.trigger_interrupt();
                }
                return Err(err.into());
            }
            // Never truncate a callback. Return a short guest buffer unused.
            pending = chain.writer.available_bytes() < data.len();
            if !pending {
                chain.writer.write_all(&data)?;
            }
        }
        queue.add_used(chain);
        queue.trigger_interrupt();
    }
    Ok(())
}

impl VirtioDevice for AppleVideo {
    fn debug_label(&self) -> String {
        "apple-video".into()
    }

    fn keep_rds(&self) -> Vec<RawDescriptor> {
        vec![self.control.as_raw_fd()]
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::VideoDecoder
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[256, 256]
    }

    fn features(&self) -> u64 {
        1 << 32 // VIRTIO_F_VERSION_1, direct split rings
    }

    fn activate(
        &mut self,
        _mem: GuestMemory,
        _interrupt: Interrupt,
        mut queues: BTreeMap<usize, Queue>,
    ) -> Result<()> {
        let requests = queues.remove(&0).context("missing video request queue")?;
        let replies = queues.remove(&1).context("missing video reply queue")?;
        let channels = Arc::new(VideoChannels::activate(&self.control)?);
        let stopped = Arc::new(AtomicBool::new(false));
        let workers = [(requests, true), (replies, false)].map(|(queue, tx)| {
            let channels = channels.clone();
            let stopped = stopped.clone();
            let name = if tx {
                "apple-video-tx"
            } else {
                "apple-video-rx"
            };
            WorkerThread::start(name, move |kill| {
                if let Err(err) = process(queue, tx, &channels, &stopped, kill)
                    && !stopped.load(Ordering::Acquire)
                {
                    eprintln!("{name}: {err:#}");
                    channels.shutdown();
                }
            })
        });
        self.active = Some(Active {
            channels,
            stopped,
            _workers: workers,
        });
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.active = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devices::{IrqLevelEvent, virtio::QueueConfig};
    use std::time::{Duration, Instant};
    use vm_memory::GuestAddress as Gpa;

    #[test]
    fn split_rings_return_status_and_independent_callbacks() -> Result<()> {
        exercise_queues(false)
    }

    #[test]
    fn disconnect_completes_inflight_and_queued_requests() -> Result<()> {
        exercise_queues(true)
    }

    fn exercise_queues(disconnect: bool) -> Result<()> {
        let (client, server) = UnixStream::pair()?;
        let mut device = AppleVideo::new(client);
        let mem = GuestMemory::new(&[(Gpa(0), 0x10000)])?;
        let irq = Interrupt::new(IrqLevelEvent::new()?, None, 0xffff);
        let ring = |base| -> Result<Queue> {
            let mut config = QueueConfig::new(8, device.features());
            config.set_desc_table(Gpa(base));
            config.set_avail_ring(Gpa(base + 0x100));
            config.set_used_ring(Gpa(base + 0x200));
            config.set_ready(true);
            config.activate(&mem, Event::new()?, irq.clone())
        };
        let descriptor = |addr, buf, len: u32, flags: u16, next: u16| -> Result<()> {
            mem.write_obj_at_addr::<u64>(buf, Gpa(addr))?;
            mem.write_obj_at_addr(len, Gpa(addr + 8))?;
            mem.write_obj_at_addr(flags, Gpa(addr + 12))?;
            mem.write_obj_at_addr(next, Gpa(addr + 14))?;
            Ok(())
        };
        // Split request, then writable status. Post a tiny reply buffer followed
        // by two usable ones, so reset also has to wake a blocked receive.
        descriptor(0, 0x2000, 2, 1, 1)?;
        descriptor(16, 0x3000, 2, 1, 2)?;
        descriptor(32, 0x4000, 4, 2, 0)?;
        mem.write_all_at_addr(b"ab", Gpa(0x2000))?;
        mem.write_all_at_addr(b"cd", Gpa(0x3000))?;
        if disconnect {
            descriptor(48, 0x2000, 2, 1, 4)?;
            descriptor(64, 0x4100, 4, 2, 0)?;
            mem.write_obj_at_addr([2u16, 0, 3], Gpa(0x102))?;
        } else {
            mem.write_obj_at_addr(1u16, Gpa(0x102))?;
        }
        descriptor(0x1000, 0x5000, 1, 2, 0)?;
        descriptor(0x1010, 0x6000, 256, 2, 0)?;
        descriptor(0x1020, 0x7000, 256, 2, 0)?;
        mem.write_obj_at_addr([3u16, 0, 1, 2], Gpa(0x1102))?;
        let queues = BTreeMap::from([(0, ring(0)?), (1, ring(0x1000)?)]);
        device.activate(mem.clone(), irq, queues)?;
        let host = VideoChannels::accept(&server)?.unwrap();
        let timeout = Duration::from_secs(3);
        host.requests.set_read_timeout(Some(timeout))?;
        let mut data = Vec::new();
        video::receive(&host.requests, &mut data, video::MAX_REQUEST)?;
        assert_eq!(data, b"abcd");
        let wait_used = |addr, n| -> Result<()> {
            let deadline = Instant::now() + timeout;
            while mem.read_obj_from_addr_volatile::<u16>(Gpa(addr))? != n {
                anyhow::ensure!(Instant::now() < deadline, "queue timeout");
                std::thread::yield_now();
            }
            Ok(())
        };
        if disconnect {
            host.shutdown();
            wait_used(0x202, 2)?;
            for addr in [0x4000, 0x4100] {
                assert_eq!(
                    mem.read_obj_from_addr::<i32>(Gpa(addr))?,
                    video::INVALID_SESSION
                );
            }
            return device.reset();
        }
        video::send(&host.replies, b"reply")?;
        wait_used(0x1202, 2)?;
        assert_eq!(mem.read_obj_from_addr::<u32>(Gpa(0x1208))?, 0);
        assert_eq!(mem.read_obj_from_addr::<u32>(Gpa(0x1210))?, 5);
        assert_eq!(mem.read_obj_from_addr::<[u8; 5]>(Gpa(0x6000))?, *b"reply");
        (&host.requests).write_all(&(-12903i32).to_le_bytes())?;
        wait_used(0x202, 1)?;
        assert_eq!(mem.read_obj_from_addr::<i32>(Gpa(0x4000))?, -12903);
        assert_eq!(mem.read_obj_from_addr::<u32>(Gpa(0x208))?, 4);
        device.reset()?;
        assert!(video::send(&host.replies, b"late").is_err());
        Ok(())
    }
}
