//! Bridge the mapped Reims target to linear CUDA-importable GB10 DMA-BUFs.
//! The display worker owns all Vulkan handles on this side of the bridge.
use crate::lease;
use anyhow::{Context, Result, ensure};
use ash::{Entry, vk};
use std::{
    os::{
        fd::{AsFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    rc::Rc,
};
use vvv_bridge_proto::{Dmabuf, protocol as wire};

const HANDLE: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

struct Instance {
    vk: ash::Instance,
    _entry: Entry,
}
impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the last device is destroyed before this object.
        unsafe {
            self.vk.destroy_instance(None);
        }
    }
}

struct Exporter {
    _instance: Instance,
    device: ash::Device,
    files: ash::khr::external_memory_fd::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
}
impl Exporter {
    fn new() -> Result<Rc<Self>> {
        // SAFETY: the loader and instance outlive all function pointers.
        // Queue and extension arrays are borrowed only during device creation.
        unsafe {
            let entry = Entry::load()?;
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
            let vk = entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )?;
            let instance = Instance { vk, _entry: entry };
            let vk = &instance.vk;
            let physical = vk
                .enumerate_physical_devices()?
                .into_iter()
                .find(|&p| vk.get_physical_device_properties(p).vendor_id == 0x10de)
                .context("NVIDIA Vulkan device required for DMA-BUF scanout")?;
            let family = vk
                .get_physical_device_queue_family_properties(physical)
                .iter()
                .position(|p| p.queue_count > 0 && p.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .context("no graphics queue")?;
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family as u32)
                .queue_priorities(&[1.])];
            let extensions = [
                ash::khr::external_memory_fd::NAME.as_ptr(),
                ash::ext::external_memory_dma_buf::NAME.as_ptr(),
            ];
            let device = vk.create_device(
                physical,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&queues)
                    .enabled_extension_names(&extensions),
                None,
            )?;
            let files = ash::khr::external_memory_fd::Device::new(vk, &device);
            let memory = vk.get_physical_device_memory_properties(physical);
            Ok(Rc::new(Self {
                _instance: instance,
                device,
                files,
                memory,
            }))
        }
    }
}
impl Drop for Exporter {
    fn drop(&mut self) {
        // SAFETY: no commands are submitted and all buffers are gone.
        unsafe {
            self.device.destroy_device(None);
        }
    }
}

struct Slot {
    lease: Option<std::io::PipeReader>,
    exporter: Rc<Exporter>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: usize,
    id: u64,
}
impl Drop for Slot {
    fn drop(&mut self) {
        // SAFETY: a partially initialized slot can own just its buffer.
        unsafe {
            let device = &self.exporter.device;
            if !self.ptr.is_null() {
                device.unmap_memory(self.memory);
            }
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

impl Slot {
    fn new(owner: &Rc<Exporter>, size: usize, id: u64) -> Result<(Self, OwnedFd)> {
        let device = &owner.device;
        // SAFETY: the external handle type is the same for the buffer, memory
        // and fd. Respect the buffer's size, type mask and dedicated binding.
        unsafe {
            let mut ext = vk::ExternalMemoryBufferCreateInfo::default().handle_types(HANDLE);
            let info = vk::BufferCreateInfo::default()
                .size(size as u64)
                .usage(vk::BufferUsageFlags::TRANSFER_DST)
                .push_next(&mut ext);
            let buffer = device.create_buffer(&info, None)?;
            let mut slot = Self {
                lease: None,
                exporter: owner.clone(),
                buffer,
                memory: vk::DeviceMemory::null(),
                ptr: std::ptr::null_mut(),
                size,
                id,
            };
            let req = device.get_buffer_memory_requirements(buffer);
            let flags =
                vk::MemoryPropertyFlags::HOST_COHERENT | vk::MemoryPropertyFlags::HOST_VISIBLE;
            let index = (0..owner.memory.memory_type_count)
                .find(|&i| {
                    req.memory_type_bits & (1 << i) != 0
                        && owner.memory.memory_types[i as usize]
                            .property_flags
                            .contains(flags)
                })
                .context("no coherent export memory")?;
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(HANDLE);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(index)
                .push_next(&mut export)
                .push_next(&mut dedicated);
            slot.memory = device.allocate_memory(&alloc, None)?;
            device.bind_buffer_memory(buffer, slot.memory, 0)?;
            slot.ptr = device
                .map_memory(slot.memory, 0, req.size, vk::MemoryMapFlags::empty())?
                .cast();
            let fd = owner.files.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(slot.memory)
                    .handle_type(HANDLE),
            )?;
            Ok((slot, OwnedFd::from_raw_fd(fd)))
        }
    }
}

pub struct Output {
    owner: Option<Rc<Exporter>>,
    slots: Vec<Slot>,
    mode: (u32, u32),
    hz: u16,
    next_id: u64,
}
impl Output {
    pub fn new(shm: bool) -> Result<Self> {
        Ok(Self {
            owner: if shm { None } else { Some(Exporter::new()?) },
            slots: Vec::new(),
            mode: (0, 0),
            hz: 0,
            next_id: 0,
        })
    }

    pub fn present(
        &mut self,
        stream: &UnixStream,
        w: u32,
        h: u32,
        hz: u16,
        ns: u64,
        pixels: &[u8],
    ) -> Result<bool> {
        let send = |msg| wire::send_msg_blocking(stream.as_fd(), msg);
        if self.mode != (w, h) {
            for slot in self.slots.drain(..) {
                send(wire::encode_destroy_dmabuf(slot.id))?;
            }
        }
        if self.mode != (w, h) || self.hz != hz {
            send(wire::encode_display_config(w, h, 192, hz.into()))?;
            self.hz = hz;
        }
        if self.mode != (w, h) {
            if let Some(owner) = &self.owner {
                let info = Dmabuf {
                    width: w,
                    height: h,
                    fourcc: u32::from_le_bytes(*b"XR24"),
                    stride: (pixels.len() / h as usize) as u32,
                    offset: 0,
                    modifier: 0,
                    opaque_size: None,
                };
                for _ in 0..lease::SLOTS {
                    self.next_id += 1;
                    let (slot, fd) = Slot::new(owner, pixels.len(), self.next_id)?;
                    send(wire::encode_import_dmabuf_with_fd(slot.id, &info, fd))?;
                    self.slots.push(slot);
                }
            }
            eprintln!("bridge mode {w}x{h}, {} DMA-BUFs", self.slots.len());
            self.mode = (w, h);
        }
        if self.slots.is_empty() {
            send(wire::encode_shm_frame(0, w, h, ns, pixels))?;
        } else {
            let leases = std::array::from_fn(|i| self.slots[i].lease.as_ref());
            let Some(index) = lease::available(leases)? else {
                return Ok(false);
            };
            let slot = &mut self.slots[index];
            let (reader, writer) = std::io::pipe()?;
            slot.lease = Some(reader);
            ensure!(slot.size == pixels.len(), "bad scanout length");
            // SAFETY: this mapping is coherent, disjoint from the completed
            // target and sized for one full aligned BGRA frame.
            unsafe {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), slot.ptr, pixels.len());
            }
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            let mut present = wire::encode_present(0, slot.id, ns);
            present.fd = Some(writer.into());
            send(present)?;
        }
        Ok(true)
    }
}
