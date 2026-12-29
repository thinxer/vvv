//! Extend one command buffer with already published packets from the same
//! task and child FIFO. The guest sees no read cursor or stamp advance until
//! recording succeeds. In particular, it cannot observe the first packet's
//! completion and then change shared memory before the next encoder runs.
use super::{
    Command, Fifo, Task,
    imports::Accesses,
    ram::{Ram, word},
    submit::{GroupResources, bindings},
};
use crate::{abi::Segment, gpu::Completion};
use anyhow::Result;

const LIMIT: usize = crate::gpu::GROUP_LIMIT;
// A separate submission only pays for a large leading copy (32 MiB of RGBA16F).
const RESTORE_PIXELS: u64 = 4 * 1024 * 1024;

pub(super) struct Lookahead<'a> {
    pub fifo: &'a Fifo,
    pub stamps: u64,
    pub skip: u32,
    pub capacity: usize,
    pub task_id: u32,
    pub following: &'a mut Vec<Command>,
}

impl Lookahead<'_> {
    fn next(&self, ram: &Ram) -> Option<Command> {
        if self.following.len() + 1 >= LIMIT.min(self.capacity) {
            return None;
        }
        // Recheck the producer cursor but never wait for another packet.
        let written = ram.word(self.fifo.node?).ok()?;
        let cmd = self.fifo.peek_at(ram, written, self.skip).ok()??;
        // Read only stamps already published. A wait for any packet
        // in this proposed group still splits the group.
        (cmd.opcode == 67
            && word(&cmd.payload, 0).ok()? == self.task_id
            && cmd.ready(ram, self.stamps).ok()?)
        .then_some(cmd)
    }

    pub fn enqueue(
        mut self,
        task: &mut Task,
        ram: &Ram,
        resources: &[[u8; 8]],
        mut segments: Vec<Segment>,
        tag: u64,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<Completion> {
        let mut created = Vec::new();
        let mut used = Accesses::default();
        let mut writes = Vec::new();
        // Check for a candidate before walking the first packet's page
        // lists. A lone packet needs no cross-packet alias check.
        let mut next = self.next(ram);
        let ready = next.is_some()
            && resources.len() <= 1024
            && !resources.iter().any(|r| r[4] & 4 != 0)
            && resources
                .iter()
                .all(|r| word(r, 0).is_ok_and(|id| used.add(&task.imports, id).is_some()))
            && bindings(&segments[0], |id| used.add(&task.imports, id).ok_or(())).is_ok();
        if ready {
            let mut group = GroupResources::new();
            while let Some(cmd) = next {
                let Some(pass) =
                    task.resident_segment(ram, &cmd.payload, &mut group, &mut used, &mut writes)
                else {
                    break;
                };
                self.skip += cmd.len;
                self.following.push(cmd);
                segments.push(pass);
                next = self.next(ram);
            }
            created = group.created;
        }
        // Materialize *all* private placements before encoding, so the
        // runtime knows about every heap alias when recording the first use.
        let recording = match task.gpu.record_group(&segments, RESTORE_PIXELS) {
            Ok(recording) => recording,
            Err(_) if !self.following.is_empty() => {
                // Preserve packet-level faults. Any read-only restore has
                // drained and no guest command has been submitted.
                self.following.clear();
                writes.clear();
                for id in created.drain(..) {
                    task.delete(id);
                }
                task.gpu.record(&segments[..1])?
            }
            Err(error) => return Err(error),
        };
        let job = task.gpu.enqueue(recording, tag, wake).inspect_err(|_| {
            for id in created {
                task.delete(id);
            }
        })?;
        // No write here can require a transfer. As with a single packet,
        // private staging must remember it owes a future synchronize.
        for id in writes {
            task.gpu.mark_written(id);
        }
        Ok(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        gpu::{Gpu, TEST_DEVICE},
        live::{
            MAX_PENDING,
            ram::{PAGE, page},
            surface::Mapper,
        },
        memory::{self, BufferRange, View},
    };
    use anyhow::Result;
    use std::os::unix::fs::FileExt;

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().copied().flat_map(u32::to_le_bytes).collect()
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn ready_prefix_and_bad_tail() -> Result<()> {
        let _device = TEST_DEVICE.lock().unwrap();
        let ram = Ram::new(memory::ram(6 * PAGE as usize)?, page(1), 6 * PAGE, 0)?;
        ram.write(page(1), &words(&[2, 1, 256, 0, 192]))?;
        ram.put(page(2), 3)?;
        let mut task = Task::new(Gpu::new()?, &ram, 1, PAGE)?;
        let out = memory::ram(PAGE as usize)?;
        task.gpu.import(
            View::map(&out, &[0])?,
            &[BufferRange {
                id: 7,
                offset: 0,
                size: PAGE,
            }],
        )?;
        task.imports.insert(7, &[0]);
        // Two imports, two host addresses, one physical page.
        task.gpu.import(
            View::map(&out, &[0])?,
            &[BufferRange {
                id: 10,
                offset: 0,
                size: PAGE,
            }],
        )?;
        task.imports.insert(10, &[0]);
        let surfaces = Mapper::new(memory::ram(PAGE as usize)?.into());
        // Single-segment indirect submissions on a child ring. The first
        // fills bytes 0..4, the second fills 4..8 using the same object.
        let mut fifo = Fifo::root(&ram, 4, 128, PAGE as u32)?;
        fifo.node = Some(page(5));
        let first = words(&[3, 1, 1, 7, 2, 0, 0, 40, 0]);
        let base = page(4) + 128;
        ram.write(base, &words(&[67, 48, 256]))?;
        ram.write(base + 12, &first)?;
        let first = Command {
            opcode: 67,
            stamp: 256,
            waits: Vec::new(),
            payload: first,
            len: 48,
        };
        ram.write(page(3), &words(&[40, 2, 306, 32, 7, 0, 0, 4, 0, 17]))?;
        for (op, task_id, flags, size, binding, capacity, expected) in [
            (67, 3, 2, 4, 7, LIMIT, true),
            (67, 3, 2, 4, 7, 1, false),
            (67, 3, 2, 4, 10, LIMIT, false),
            (67, 3, 1, 4, 7, LIMIT, false),
            (67, 3, 4, 4, 7, LIMIT, false),
            (67, 4, 2, 4, 7, LIMIT, false),
            (69, 3, 2, 4, 7, LIMIT, false),
            (67 | (1 << 16), 3, 2, 4, 7, LIMIT, false),
            (67 | (1 << 16), 3, 2, 4, 7, LIMIT, true),
            (67, 3, 2, PAGE as u32, 7, LIMIT, false),
        ] {
            let mut tail = words(&[op, 48, 512, task_id, 1, 1, 7, flags, 40, 0, 40, 0]);
            if op >> 16 != 0 {
                ram.put(page(6), u32::from(expected))?;
                tail.splice(12..12, words(&[0, 1]));
                tail[4..8].copy_from_slice(&56u32.to_le_bytes());
            }
            ram.write(base + 48, &tail)?;
            ram.put(page(5), 48 + tail.len() as u32)?;
            ram.write(
                page(3) + 40,
                &words(&[40, 2, 306, 32, binding, 4, 0, size, 0, 34]),
            )?;
            out.write_all_at(&[0; 8], 0)?;
            let mut following = Vec::new();
            let more = Lookahead {
                fifo: &fifo,
                stamps: page(6),
                skip: 48,
                capacity,
                task_id: 3,
                following: &mut following,
            };
            let job = task
                .indirect(&ram, &surfaces, &first, Some(more), || {})?
                .unwrap();
            task.gpu.retire(job)?;
            let recent = task.gpu.recent_commands();
            assert_eq!(recent.last().unwrap().tag, (3_u64 << 32) | 256);
            assert_eq!(
                following.iter().map(|c| c.stamp).collect::<Vec<_>>(),
                if expected { vec![512] } else { vec![] }
            );
            assert_eq!(fifo.read, 0);
            let mut actual = [0; 8];
            out.read_exact_at(&mut actual, 0)?;
            assert_eq!(actual[..4], [17; 4]);
            assert_eq!(actual[4..], [if expected { 34 } else { 0 }; 4]);
        }

        // A refresh of an unused, directly imported buffer needs no
        // transfer. A refresh after an earlier use or alias stays separate.
        let refresh = words(&[3, 1, 1, 7, 1, 0, 0, 40, 0]);
        for (prior, allowed) in [(None, true), (Some(7), false), (Some(10), false)] {
            let mut used = Accesses::default();
            if let Some(id) = prior {
                used.add(&task.imports, id).unwrap();
            }
            assert_eq!(
                task.resident_segment(
                    &ram,
                    &refresh,
                    &mut GroupResources::new(),
                    &mut used,
                    &mut Vec::new()
                )
                .is_some(),
                allowed
            );
        }
        // A checked follower can declare the same write again. Keep
        // both writes for mark_written and still reject refresh, sync and
        // an alias even when the first binding is already known.
        for (id, flags) in [(7, 1), (7, 4), (10, 2)] {
            let mut group = GroupResources::new();
            let mut used = Accesses::default();
            let mut writes = Vec::new();
            for _ in 0..2 {
                task.resident_segment(&ram, &first.payload, &mut group, &mut used, &mut writes)
                    .unwrap();
            }
            assert_eq!(writes, [7, 7]);
            let conflict = words(&[3, 1, 1, id, flags, 0, 0, 40, 0]);
            assert!(
                task.resident_segment(&ram, &conflict, &mut group, &mut used, &mut writes)
                    .is_none()
            );
        }
        task.delete_object(1012, 10);
        let mut used = Accesses::default();
        let imports = &task.imports;
        assert!(used.add(imports, 7).is_some() && used.add(imports, 10).is_some());

        // Object 8 is a new private texture placed in heap 9. First
        // exercise placement, then use it as a buffer so recording fails.
        // Neither the object nor the stamp may survive that failed attempt.
        task.gpu.private_heap(9, 4 << 20)?;
        let mut texture = [0u8; 68];
        texture[..16].copy_from_slice(&words(&[56, 68, 8, 9]));
        let desc = &mut texture[16..55];
        desc[0] = 2;
        desc[1] = 80;
        desc[3] = 5;
        desc[7] = 64;
        desc[11] = 64;
        desc[15] = 1;
        desc[19..26].copy_from_slice(&[1, 0, 1, 0, 1, 0, 0x20]);
        desc[35..].copy_from_slice(&[2, 3, 4, 5]);
        ram.write(page(3) + 256 + 8 * 12, &words(&[(68 << 8) | 8, 640, 0]))?;
        ram.write(page(3) + 640, &texture)?;
        ram.write(page(3) + 40, &words(&[40, 2, 306, 32, 8, 4, 0, 4, 0, 34]))?;
        let tail = words(&[3, 1, 1, 7, 2, 40, 0, 40, 0]);
        let mut group = GroupResources::new();
        assert!(
            task.resident_segment(
                &ram,
                &tail,
                &mut group,
                &mut Accesses::default(),
                &mut Vec::new()
            )
            .is_some()
        );
        assert_eq!(group.created, [8]);
        task.delete(8);
        let mut following = Vec::new();
        let more = Lookahead {
            fifo: &fifo,
            stamps: page(6),
            skip: 48,
            capacity: LIMIT,
            task_id: 3,
            following: &mut following,
        };
        out.write_all_at(&[0; 8], 0)?;
        let job = task
            .indirect(&ram, &surfaces, &first, Some(more), || {})?
            .unwrap();
        task.gpu.retire(job)?;
        assert!(following.is_empty());
        assert!(!task.gpu.contains(8));
        let mut actual = [0; 8];
        out.read_exact_at(&mut actual, 0)?;
        assert_eq!(actual, [17, 17, 17, 17, 0, 0, 0, 0]);

        // Leave one complete, otherwise eligible packet past a full group.
        // Every encoder targets a different word, with a distinct stamp.
        let count = LIMIT as u32 + 1;
        for i in 1..count {
            let tail = words(&[67, 48, (i + 1) * 256, 3, 1, 1, 7, 2, 40 * i, 0, 40, 0]);
            ram.write(base + u64::from(48 * i), &tail)?;
            let fill = words(&[40, 2, 306, 32, 7, 4 * i, 0, 4, 0, i]);
            ram.write(page(3) + u64::from(40 * i), &fill)?;
        }
        ram.put(page(5), 48 * count)?;
        let mut following = Vec::new();
        let more = Lookahead {
            fifo: &fifo,
            stamps: page(6),
            skip: 48,
            capacity: MAX_PENDING,
            task_id: 3,
            following: &mut following,
        };
        let job = task
            .indirect(&ram, &surfaces, &first, Some(more), || {})?
            .unwrap();
        task.gpu.retire(job)?;
        assert_eq!(following.len(), LIMIT - 1);
        let mut bytes = [0; (LIMIT + 1) * 4];
        out.read_exact_at(&mut bytes, 0)?;
        for (i, cmd) in (1..LIMIT).zip(following) {
            assert_eq!(cmd.stamp, (i as u32 + 1) * 256);
            assert_eq!(bytes[i * 4..][..4], [i as u8; 4]);
        }
        assert_eq!(bytes[LIMIT * 4..], [0; 4]);
        Ok(())
    }
}
