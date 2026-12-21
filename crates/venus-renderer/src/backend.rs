//! `venus_backend::VenusBackend` implementation for the pure-Rust Venus renderer.

use libc::iovec;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::ptr;
use std::sync::Arc;
use venus_backend::{BlobFdType, CreateBlobArgs, RetiredFence, VenusBackend};

use crate::context::VenusContext;
use crate::device_pool::HostDevicePool;
use crate::generated::info::{
    vn_info_extension_mask_init, vkr_extension_get_spec_version, VN_VK_XML_VERSION,
    VN_WIRE_FORMAT_VERSION,
};
use crate::queue::FenceChannel;
use crate::resources::{
    clone_fd, raw_iovec_total_size, GlobalResource, VIRGL_RENDERER_BLOB_MEM_GUEST,
    VIRGL_RENDERER_BLOB_MEM_HOST3D, VIRGL_RENDERER_BLOB_MEM_HOST3D_GUEST,
    VIRGL_RENDERER_MAP_CACHE_CACHED, VIRGL_RENDERER_MAP_CACHE_MASK, VIRGL_RENDERER_MAP_CACHE_NONE,
    VIRTGPU_DRM_CAPSET_VENUS,
};
use crate::vram_budget::VramBudget;
use crate::vulkan::VulkanLibrary;

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct CapsetVenus {
    wire_format_version: u32,
    vk_xml_version: u32,
    vk_ext_command_serialization_spec_version: u32,
    vk_mesa_venus_protocol_spec_version: u32,
    supports_blob_id_0: u32,
    vk_extension_mask1: [u32; 32],
    allow_vk_wait_syncs: u32,
    supports_multiple_timelines: u32,
    use_guest_vram: u32,
}

const _: () = assert!(std::mem::size_of::<CapsetVenus>() == 160);

const VIRGL_RENDERER_CONTEXT_FLAG_CAPSET_ID_MASK: u32 = 0xff;

pub(crate) fn venus_capset_info(capset_id: u32) -> (u32, u32) {
    if capset_id == VIRTGPU_DRM_CAPSET_VENUS {
        (0, std::mem::size_of::<CapsetVenus>() as u32)
    } else {
        (0, 0)
    }
}

pub(crate) fn venus_fill_caps(capset_id: u32, _version: u32, out: &mut [u8]) {
    out.fill(0);
    if capset_id != VIRTGPU_DRM_CAPSET_VENUS || out.len() < std::mem::size_of::<CapsetVenus>() {
        return;
    }
    let mut cap = CapsetVenus {
        wire_format_version: VN_WIRE_FORMAT_VERSION,
        vk_xml_version: VN_VK_XML_VERSION,
        vk_ext_command_serialization_spec_version: vkr_extension_get_spec_version(
            "VK_EXT_command_serialization",
        ),
        vk_mesa_venus_protocol_spec_version: vkr_extension_get_spec_version(
            "VK_MESA_venus_protocol",
        ),
        supports_blob_id_0: 1,
        vk_extension_mask1: [0; 32],
        allow_vk_wait_syncs: 1,
        supports_multiple_timelines: 1,
        use_guest_vram: 0,
    };
    vn_info_extension_mask_init(&mut cap.vk_extension_mask1);
    debug_assert!((cap.vk_extension_mask1[0] & 1) == 0);
    cap.vk_extension_mask1[0] |= 1;

    unsafe {
        ptr::copy_nonoverlapping(
            (&cap as *const CapsetVenus).cast::<u8>(),
            out.as_mut_ptr(),
            std::mem::size_of::<CapsetVenus>(),
        );
    }
}

pub struct RustVenusBackend {
    vulkan: Arc<VulkanLibrary>,
    pool: Arc<HostDevicePool>,
    fences: Arc<FenceChannel>,
    vram_budget: Option<Arc<VramBudget>>,
    contexts: HashMap<u32, Arc<VenusContext>>,
    resources: HashMap<u32, GlobalResource>,
}

impl RustVenusBackend {
    pub fn new() -> Result<Self, i32> {
        Self::with_vram_limit(None)
    }

    pub fn with_vram_limit(vram_limit_bytes: Option<u64>) -> Result<Self, i32> {
        Self::with_vram_budget(VramBudget::from_limit(vram_limit_bytes)?)
    }

    pub fn with_vram_budget(budget: Option<Arc<VramBudget>>) -> Result<Self, i32> {
        let vulkan = Arc::new(VulkanLibrary::load()?);
        let mut backend = Self::with_vulkan(vulkan)?;
        backend.vram_budget = budget;
        Ok(backend)
    }

    pub fn with_vulkan(vulkan: Arc<VulkanLibrary>) -> Result<Self, i32> {
        let fences = FenceChannel::new().map_err(|err| -err.raw_os_error().unwrap_or(libc::EINVAL))?;
        Ok(Self {
            vulkan,
            pool: Arc::new(HostDevicePool::new()),
            fences,
            vram_budget: None,
            contexts: HashMap::new(),
            resources: HashMap::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_vulkan_in_memory(vulkan: Arc<VulkanLibrary>) -> Self {
        Self {
            vulkan,
            pool: Arc::new(HostDevicePool::new()),
            fences: FenceChannel::in_memory(),
            vram_budget: None,
            contexts: HashMap::new(),
            resources: HashMap::new(),
        }
    }
}

impl Drop for RustVenusBackend {
    fn drop(&mut self) {
        self.reset();
    }
}

impl VenusBackend for RustVenusBackend {
    fn fence_fd(&self) -> Option<&OwnedFd> {
        self.fences.event_fd()
    }

    fn take_retired_fences(&mut self) -> Vec<RetiredFence> {
        self.fences.drain()
    }

    fn get_capset_info(&self, capset_id: u32) -> (u32, u32) {
        venus_capset_info(capset_id)
    }

    fn fill_caps(&self, capset_id: u32, version: u32, out: &mut [u8]) {
        venus_fill_caps(capset_id, version, out)
    }

    fn ctx_create(&mut self, ctx_id: u32, ctx_flags: u32, name: &[u8]) -> Result<(), i32> {
        if ctx_id == 0
            || (ctx_flags & !VIRGL_RENDERER_CONTEXT_FLAG_CAPSET_ID_MASK) != 0
            || (ctx_flags & VIRGL_RENDERER_CONTEXT_FLAG_CAPSET_ID_MASK) != VIRTGPU_DRM_CAPSET_VENUS
            || self.contexts.contains_key(&ctx_id)
        {
            return Err(-libc::EINVAL);
        }
        let ctx = VenusContext::with_pool_and_budget(
            ctx_id,
            name,
            self.vulkan.clone(),
            self.pool.clone(),
            self.fences.clone(),
            self.vram_budget.clone(),
        );
        self.contexts.insert(ctx_id, ctx);
        Ok(())
    }

    fn ctx_destroy(&mut self, ctx_id: u32) {
        if let Some(ctx) = self.contexts.remove(&ctx_id) {
            ctx.destroy();
        }
    }

    fn ctx_attach_resource(&mut self, ctx_id: u32, res_id: u32) {
        let Some(ctx) = self.contexts.get(&ctx_id) else {
            return;
        };
        let Some(res) = self.resources.get(&res_id) else {
            return;
        };
        if ctx.get_resource(res_id).is_some() {
            return;
        }
        let (Some(fd_type), Some(fd)) = (res.fd_type, res.fd.as_ref()) else {
            return;
        };
        if let Ok(duped) = clone_fd(fd) {
            let _ = ctx.import_resource_if_absent(
                res_id,
                fd_type,
                duped,
                res.alloc_size.unwrap_or(res.size).max(res.size),
            );
        }
    }

    fn ctx_detach_resource(&mut self, ctx_id: u32, res_id: u32) {
        if let Some(ctx) = self.contexts.get(&ctx_id) {
            ctx.destroy_resource(res_id);
        }
    }

    fn submit_cmd(&mut self, ctx_id: u32, cmd_words: &[u32], _in_fences: &[u64]) -> Result<(), i32> {
        let Some(ctx) = self.contexts.get(&ctx_id).cloned() else {
            return Err(-libc::EINVAL);
        };
        ctx.submit_cmd(cmd_words)
    }

    fn create_blob(&mut self, args: &CreateBlobArgs) -> Result<(), i32> {
        if args.res_handle == 0
            || self.resources.contains_key(&args.res_handle)
            || args.size == 0
        {
            return Err(-libc::EINVAL);
        }
        let (has_host, has_guest) = match args.blob_mem {
            VIRGL_RENDERER_BLOB_MEM_GUEST => (false, true),
            VIRGL_RENDERER_BLOB_MEM_HOST3D => (true, false),
            VIRGL_RENDERER_BLOB_MEM_HOST3D_GUEST => (true, true),
            _ => return Err(-libc::EINVAL),
        };
        if has_guest {
            if unsafe { raw_iovec_total_size(args.iovecs, args.num_iovs) } < args.size as usize {
                return Err(-libc::EINVAL);
            }
        } else if args.num_iovs != 0 {
            return Err(-libc::EINVAL);
        }

        let has_backing = args.num_iovs > 0 && !args.iovecs.is_null();

        if !has_host {
            self.resources.insert(
                args.res_handle,
                GlobalResource {
                    _transport: None,
                    size: args.size,
                    alloc_size: None,
                    fd_type: None,
                    fd: None,
                    map_info: VIRGL_RENDERER_MAP_CACHE_CACHED,
                    has_backing,
                    sync_dev: None,
                },
            );
            return Ok(());
        }

        let Some(ctx) = self.contexts.get(&args.ctx_id) else {
            return Err(-libc::EINVAL);
        };
        let (fd_type, fd, map_info, alloc_size, sync_dev) =
            ctx.create_resource(args.res_handle, args.blob_id, args.size, args.blob_flags)?;
        self.resources.insert(
            args.res_handle,
            GlobalResource {
                _transport: self.vram_budget.as_ref().and_then(|b| b.track_blob(args)),
                size: args.size,
                alloc_size,
                fd_type: Some(fd_type),
                fd: Some(fd),
                map_info,
                has_backing,
                sync_dev,
            },
        );
        Ok(())
    }

    fn resource_unref(&mut self, res_id: u32) {
        self.resources.remove(&res_id);
    }

    fn attach_backing(&mut self, res_id: u32, iovecs: *const iovec, num_iovs: u32) -> Result<(), i32> {
        let Some(res) = self.resources.get_mut(&res_id) else {
            return Err(-libc::EINVAL);
        };
        if res.has_backing {
            return Err(-libc::EINVAL);
        }
        if num_iovs > 0 && !iovecs.is_null() {
            res.has_backing = true;
        }
        Ok(())
    }

    fn detach_backing(&mut self, res_id: u32) {
        if let Some(res) = self.resources.get_mut(&res_id) {
            res.has_backing = false;
        }
    }

    fn export_blob(&mut self, res_id: u32) -> Result<(BlobFdType, OwnedFd), i32> {
        let Some(res) = self.resources.get(&res_id) else {
            return Err(-libc::EINVAL);
        };
        let (Some(fd_type), Some(fd)) = (res.fd_type, res.fd.as_ref()) else {
            return Err(-libc::EINVAL);
        };
        Ok((fd_type, clone_fd(fd)?))
    }

    fn blob_alloc_size(&self, res_id: u32) -> Option<u64> {
        let res = self.resources.get(&res_id)?;
        res.alloc_size.or(Some(res.size))
    }

    fn sync_blob(&mut self, res_id: u32) -> Result<(), i32> {
        let res = self.resources.get(&res_id).ok_or(-libc::EINVAL)?;
        match &res.sync_dev {
            Some(dev) => dev.upgrade().ok_or(-libc::ENODEV)?.sync_scanout(),
            None => Ok(()),
        }
    }

    fn get_map_info(&self, res_id: u32) -> Result<u32, i32> {
        let Some(res) = self.resources.get(&res_id) else {
            return Err(-libc::EINVAL);
        };
        if (res.map_info & VIRGL_RENDERER_MAP_CACHE_MASK) == VIRGL_RENDERER_MAP_CACHE_NONE {
            return Err(-libc::EINVAL);
        }
        Ok(res.map_info)
    }

    fn create_context_fence(
        &mut self,
        ctx_id: u32,
        flags: u32,
        ring_idx: u32,
        fence_id: u64,
    ) -> Result<(), i32> {
        let Some(ctx) = self.contexts.get(&ctx_id) else {
            return Err(-libc::EINVAL);
        };
        ctx.submit_fence(flags, ring_idx, fence_id)
    }

    fn reset(&mut self) {
        let ctxs: Vec<Arc<VenusContext>> = self.contexts.drain().map(|(_, c)| c).collect();
        for c in ctxs {
            c.destroy();
        }
        self.resources.clear();
        let _ = self.fences.drain();
    }
}
