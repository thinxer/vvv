//! Venus MESA transport stream and ring control dispatchers.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::context::{ContextDispatcher, VenusContext};
use crate::cs::{CsDecoder, CsEncoder};
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::pnext;
use crate::ring::{RingLayout, RingMonitor, VenusRing};

pub fn dispatch_set_reply_command_stream_mesa(
    ctx: &VenusContext,
    enc: &CsEncoder,
    args: &Cmd_vkSetReplyCommandStreamMESA,
) {
    let stream = unsafe { &*args.pStream };
    let Some(res) = ctx.get_resource(stream.resourceId) else {
        ctx.set_fatal();
        return;
    };
    let Some(mem) = res.mapped() else {
        ctx.set_fatal();
        return;
    };
    unsafe {
        enc.set_stream_owned(
            stream.resourceId,
            mem.clone(),
            mem.as_mut_ptr(),
            mem.len(),
            stream.offset,
            stream.size,
        );
    }
}

pub fn dispatch_seek_reply_command_stream_mesa(
    enc: &CsEncoder,
    args: &Cmd_vkSeekReplyCommandStreamMESA,
) {
    enc.seek_stream(args.position);
}

pub fn dispatch_execute_command_streams_mesa(
    disp: &mut ContextDispatcher,
    dec: &mut CsDecoder,
    enc: &CsEncoder,
    args: &Cmd_vkExecuteCommandStreamsMESA,
) {
    if args.streamCount == 0 || dec.has_saved_state() {
        disp.ctx.set_fatal();
        return;
    }

    dec.save_state();
    for i in 0..args.streamCount as usize {
        let stream = unsafe { &*args.pStreams.add(i) };
        if !args.pReplyPositions.is_null() {
            enc.seek_stream(unsafe { *args.pReplyPositions.add(i) });
        }
        if stream.size == 0 {
            continue;
        }
        let Some(res) = disp.ctx.get_resource(stream.resourceId) else {
            disp.ctx.set_fatal();
            break;
        };
        let Some(mem) = res.mapped() else {
            disp.ctx.set_fatal();
            break;
        };
        if stream.size > mem.len() || stream.offset > mem.len() - stream.size {
            disp.ctx.set_fatal();
            break;
        }

        if let Some(ref ring) = disp.ring {
            ring.decoder_res_id.store(stream.resourceId, Ordering::Release);
        }
        unsafe { dec.set_stream(mem.as_mut_ptr().add(stream.offset), stream.size) };

        let thresh = crate::stall_threshold_ms();
        while dec.has_command() {
            if thresh > 0 {
                let cmd_type = dec.peek_cmd_type().unwrap_or(-1);
                if let Some(ref ring) = disp.ring {
                    ring.active_cmd.store(cmd_type, Ordering::Relaxed);
                }
                let t0 = std::time::Instant::now();
                unsafe { vn_dispatch_command(disp, dec, enc) };
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
                if elapsed_ms >= thresh as f64 {
                    let ring_id = disp.ring.as_ref().map_or(0, |r| r.id);
                    eprintln!(
                        "vvv-stall: [{:.3}s] ring-inner ctx={}({}) ring={} cmd={} elapsed={:.1}ms",
                        crate::monotonic_secs(),
                        disp.ctx.ctx_id,
                        disp.ctx.name,
                        ring_id,
                        vn_dispatch_command_name(cmd_type),
                        elapsed_ms,
                    );
                }
            } else {
                unsafe { vn_dispatch_command(disp, dec, enc) };
            }
            if disp.ctx.get_fatal() {
                break;
            }
        }
        if let Some(ref ring) = disp.ring {
            if thresh > 0 {
                ring.active_cmd.store(
                    VK_COMMAND_TYPE_vkExecuteCommandStreamsMESA_EXT,
                    Ordering::Relaxed,
                );
            }
            ring.decoder_res_id.store(0, Ordering::Release);
        }
        if disp.ctx.get_fatal() {
            break;
        }
    }
    dec.restore_state();
}

pub fn dispatch_create_ring_mesa(disp: &ContextDispatcher, args: &Cmd_vkCreateRingMESA) {
    if disp.ring.is_some() {
        disp.ctx.set_fatal();
        return;
    }
    let info = unsafe { &*args.pCreateInfo };
    let Some(res) = disp.ctx.get_resource(info.resourceId) else {
        disp.ctx.set_fatal();
        return;
    };
    let Some(mem) = res.mapped().cloned() else {
        disp.ctx.set_fatal();
        return;
    };
    let Some(layout) = RingLayout::validate(mem.len(), info) else {
        disp.ctx.set_fatal();
        return;
    };

    let mut monitor = false;
    let mon_info = unsafe {
        pnext::find_struct(info.pNext, VK_STRUCTURE_TYPE_RING_MONITOR_INFO_MESA)
            as *const VkRingMonitorInfoMESA
    };
    if !mon_info.is_null() {
        let period = unsafe { (*mon_info).maxReportingPeriodMicroseconds };
        if period == 0 {
            disp.ctx.set_fatal();
            return;
        }
        let mut rm = disp.ctx.ring_monitor.lock().unwrap();
        if let Some(ref existing) = *rm {
            existing.update_period(period);
        } else {
            let Some(m) = RingMonitor::start(disp.ctx.ctx_id, period, Arc::downgrade(&disp.ctx))
            else {
                disp.ctx.set_fatal();
                return;
            };
            *rm = Some(m);
        }
        monitor = true;
    }

    let prio_info = unsafe {
        pnext::find_struct(info.pNext, VK_STRUCTURE_TYPE_RING_PRIORITY_INFO_MESA)
            as *const VkRingPriorityInfoMESA
    };
    let prio = if prio_info.is_null() {
        None
    } else {
        Some(unsafe { (*prio_info).priority })
    };

    let Some(ring) = VenusRing::create(
        args.ring,
        info.resourceId,
        mem,
        &layout,
        disp.ctx.fatal.clone(),
        info.idleTimeout,
        monitor,
        prio,
    ) else {
        disp.ctx.set_fatal();
        return;
    };

    disp.ctx.rings.lock().unwrap().push(ring.clone());
    if !ring.start(disp.ctx.ctx_id, Arc::downgrade(&disp.ctx), disp.ctx.fatal.clone()) {
        disp.ctx.set_fatal();
    }
}

pub fn dispatch_destroy_ring_mesa(disp: &ContextDispatcher, args: &Cmd_vkDestroyRingMESA) {
    if disp.ring.is_some() {
        disp.ctx.set_fatal();
        return;
    }
    let Some(ring) = disp.ctx.lookup_ring(args.ring) else {
        disp.ctx.set_fatal();
        return;
    };
    let thresh = crate::stall_threshold_ms();
    let t0 = (thresh > 0).then(std::time::Instant::now);
    if !ring.stop() {
        disp.ctx.set_fatal();
        return;
    }
    if let Some(t0) = t0 {
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
        if elapsed_ms >= thresh as f64 {
            eprintln!(
                "vvv-stall: [{:.3}s] destroy_ring ctx={}({}) ring={} elapsed={:.1}ms",
                crate::monotonic_secs(),
                disp.ctx.ctx_id,
                disp.ctx.name,
                args.ring,
                elapsed_ms,
            );
        }
    }
    disp.ctx.remove_ring(args.ring);
}

pub fn dispatch_notify_ring_mesa(disp: &ContextDispatcher, args: &Cmd_vkNotifyRingMESA) {
    if disp.ring.is_some() {
        disp.ctx.set_fatal();
        return;
    }
    let Some(ring) = disp.ctx.lookup_ring(args.ring) else {
        disp.ctx.set_fatal();
        return;
    };
    ring.notify();
}

pub fn dispatch_write_ring_extra_mesa(disp: &ContextDispatcher, args: &Cmd_vkWriteRingExtraMESA) {
    if disp.ring.is_some() {
        disp.ctx.set_fatal();
        return;
    }
    let Some(ring) = disp.ctx.lookup_ring(args.ring) else {
        disp.ctx.set_fatal();
        return;
    };
    if !ring.write_extra(args.offset, args.value) {
        disp.ctx.set_fatal();
    }
}

pub fn dispatch_submit_virtqueue_seqno_mesa(
    disp: &ContextDispatcher,
    args: &Cmd_vkSubmitVirtqueueSeqnoMESA,
) {
    if disp.ring.is_some() {
        disp.ctx.set_fatal();
        return;
    }
    let Some(ring) = disp.ctx.lookup_ring(args.ring) else {
        disp.ctx.set_fatal();
        return;
    };
    ring.submit_virtqueue_seqno(args.seqno);
}

pub fn dispatch_wait_virtqueue_seqno_mesa(
    disp: &ContextDispatcher,
    args: &Cmd_vkWaitVirtqueueSeqnoMESA,
) {
    let Some(ref ring) = disp.ring else {
        disp.ctx.set_fatal();
        return;
    };
    if !ring.wait_virtqueue_seqno(args.seqno) {
        disp.ctx.set_fatal();
    }
}

pub fn dispatch_wait_ring_seqno_mesa(disp: &ContextDispatcher, args: &Cmd_vkWaitRingSeqnoMESA) {
    if disp.ring.is_some() {
        disp.ctx.set_fatal();
        return;
    }
    let Some(ring) = disp.ctx.lookup_ring(args.ring) else {
        disp.ctx.set_fatal();
        return;
    };
    ring.notify();
    if !disp.ctx.wait_ring_seqno(&ring, args.seqno as u32) {
        disp.ctx.set_fatal();
    }
}
