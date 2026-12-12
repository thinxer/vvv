//! Device memory allocation, import/export, shm host-pointer backing, and blob export.

use core::ffi::c_void;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use venus_backend::BlobFdType;

use crate::device::VenusDevice;
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::object::{ObjectPayload, ObjectTable};
use crate::pnext;
use crate::resources::{
    align_up_u64, check_fd_seek_size, clone_fd, default_mem_type_is_mappable, dup_cloexec, fd_type_bit,
    page_size, ContextResource, ShmBacking, VIRGL_RENDERER_BLOB_FLAG_USE_CROSS_DEVICE,
    VIRGL_RENDERER_BLOB_FLAG_USE_MAPPABLE, VIRGL_RENDERER_MAP_CACHE_NONE,
};
use crate::vram_budget::VramReservation;

pub struct VenusDeviceMemory {
    pub id: u64,
    pub handle: VkDeviceMemory,
    pub dev: Arc<VenusDevice>,
    pub alloc_size: u64,
    pub might_export_to_share: bool,
    pub is_nv_optimal_redirect: bool,
    pub property_flags: u32,
    pub valid_fd_types: u32,
    pub shm: Mutex<Option<ShmBacking>>,
    pub exported: AtomicBool,
    pub _vram_reservation: Option<VramReservation>,
}

unsafe impl Send for VenusDeviceMemory {}
unsafe impl Sync for VenusDeviceMemory {}

impl VenusDeviceMemory {
    pub fn release_backing(&self) {
        let _ = self.shm.lock().unwrap().take();
    }
}

pub fn dispatch_allocate_memory(
    objects: &ObjectTable,
    resources: &RwLock<HashMap<u32, Arc<ContextResource>>>,
    args: &mut Cmd_vkAllocateMemory,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let pd = &dev.physical_device;
    let guest_id = unsafe { *args.pMemory };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }

    let alloc_info = unsafe { &mut *(args.pAllocateInfo as *mut VkMemoryAllocateInfo) };
    let mem_type_index = alloc_info.memoryTypeIndex;
    if mem_type_index >= pd.memory_properties.memoryTypeCount {
        args.ret = VK_ERROR_UNKNOWN;
        return Ok(());
    }

    let property_flags = pd.memory_properties.memoryTypes[mem_type_index as usize].propertyFlags;
    if pd.mem_type_spoof && mem_type_index > 0 {
        alloc_info.memoryTypeIndex = mem_type_index - 1;
    }

    let mut import_fd_owned: Option<OwnedFd> = None;
    let import_fd_info;
    let mut host_ptr_info;
    let mut export_info;
    let mut shm_backing: Option<ShmBacking> = None;
    let mut valid_fd_types = 0u32;

    // Replace VkImportMemoryResourceInfoMESA in-place inside alloc_info->pNext.
    let prev_of_res = unsafe {
        pnext::find_prev_struct(
            (alloc_info as *mut VkMemoryAllocateInfo).cast(),
            VK_STRUCTURE_TYPE_IMPORT_MEMORY_RESOURCE_INFO_MESA,
        )
    };
    let is_import = !prev_of_res.is_null();
    if is_import {
        let res_info = unsafe {
            &*(pnext::pnext_get_next(prev_of_res) as *const VkImportMemoryResourceInfoMESA)
        };
        let res = resources.read().unwrap().get(&res_info.resourceId).cloned();
        let Some(res) = res else {
            return Err(());
        };
        let Some((raw_fd, fd_type)) = res.fd_and_type() else {
            args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
            return Ok(());
        };
        match fd_type {
            BlobFdType::Shm => {
                if !pd.ext_external_memory_host {
                    args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                    return Ok(());
                }
                let align = pd.host_ptr_props.minImportedHostPointerAlignment;
                let Some(shm) = ShmBacking::create(Some(raw_fd), res.size(), align) else {
                    args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                    return Ok(());
                };
                if alloc_info.allocationSize > shm.size as u64 {
                    args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                    return Ok(());
                }
                host_ptr_info = VkImportMemoryHostPointerInfoEXT {
                    sType: VK_STRUCTURE_TYPE_IMPORT_MEMORY_HOST_POINTER_INFO_EXT,
                    pNext: res_info.pNext as *const c_void,
                    handleType: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
                    pHostPointer: shm.ptr.cast::<c_void>(),
                };
                unsafe {
                    pnext::pnext_set_next(
                        prev_of_res,
                        (&host_ptr_info as *const VkImportMemoryHostPointerInfoEXT).cast(),
                    );
                }
                alloc_info.allocationSize = shm.size as u64;
                shm_backing = Some(shm);
            }
            BlobFdType::Dmabuf | BlobFdType::Opaque => {
                let handle_type = if fd_type == BlobFdType::Dmabuf {
                    VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT
                } else {
                    VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT
                };
                if fd_type == BlobFdType::Opaque && res.size() > alloc_info.allocationSize {
                    alloc_info.allocationSize = res.size();
                }
                if fd_type == BlobFdType::Dmabuf && pd.is_nvidia {
                    let dmabuf_size = check_fd_seek_size(raw_fd).unwrap_or_else(|| res.size());
                    if dmabuf_size > alloc_info.allocationSize {
                        alloc_info.allocationSize = dmabuf_size;
                    }
                    // If this import binds to an image whose explicit plane-0 offset was shifted
                    // to vkBindImageMemory::memoryOffset, drop VkMemoryDedicatedAllocateInfo so
                    // binding at non-zero memoryOffset remains valid.
                    let prev_ded = unsafe {
                        pnext::find_prev_struct(
                            (alloc_info as *mut VkMemoryAllocateInfo).cast(),
                            VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
                        )
                    };
                    if !prev_ded.is_null() {
                        let ded = unsafe {
                            &*(pnext::pnext_get_next(prev_ded)
                                as *const VkMemoryDedicatedAllocateInfo)
                        };
                        if ded.image != 0 && objects.get_image_shifted_plane0_offset(ded.image) > 0 {
                            unsafe { pnext::pnext_set_next(prev_ded, ded.pNext) };
                        }
                    }
                }
                let Ok(duped) = dup_cloexec(raw_fd) else {
                    args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                    return Ok(());
                };
                import_fd_info = VkImportMemoryFdInfoKHR {
                    sType: VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
                    pNext: res_info.pNext as *const c_void,
                    handleType: handle_type,
                    fd: duped.as_raw_fd(),
                };
                import_fd_owned = Some(duped);
                unsafe {
                    pnext::pnext_set_next(
                        prev_of_res,
                        (&import_fd_info as *const VkImportMemoryFdInfoKHR).cast(),
                    );
                }
            }
        }
    }

    // Check whether this dedicated allocation targets an NVIDIA redirected OPTIMAL image
    // (must run before `vn_replace_vkAllocateMemory_args_handle` replaces guest handles).
    let is_nv_optimal_redirect = {
        let ded = unsafe {
            pnext::find_struct(
                alloc_info.pNext,
                VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
            ) as *const VkMemoryDedicatedAllocateInfo
        };
        !ded.is_null() && unsafe {
            let img_id = (*ded).image;
            img_id != 0 && objects.get_image_nv_optimal_redirect(img_id).is_some()
        }
    };

    // Replace VkExportMemoryAllocateInfo if chained.
    let mut might_export_to_share = false;
    let prev_of_export = unsafe {
        pnext::find_prev_struct(
            (alloc_info as *mut VkMemoryAllocateInfo).cast(),
            VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
        )
    };
    if !prev_of_export.is_null() {
        let orig_exp = unsafe {
            &*(pnext::pnext_get_next(prev_of_export) as *const VkExportMemoryAllocateInfo)
        };
        might_export_to_share = !is_import && orig_exp.handleTypes != 0;
        unsafe { pnext::pnext_set_next(prev_of_export, orig_exp.pNext) };

        if !is_import && orig_exp.handleTypes != 0 {
            if is_nv_optimal_redirect && pd.is_opaque_fd_export_supported {
                export_info = VkExportMemoryAllocateInfo {
                    sType: VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
                    pNext: alloc_info.pNext,
                    handleTypes: VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT as u32,
                };
                alloc_info.pNext = (&export_info as *const VkExportMemoryAllocateInfo).cast();
                valid_fd_types = fd_type_bit(BlobFdType::Opaque);
            } else if (orig_exp.handleTypes & VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT as u32)
                != 0
                && pd.is_dma_buf_fd_export_supported
            {
                export_info = VkExportMemoryAllocateInfo {
                    sType: VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
                    pNext: alloc_info.pNext,
                    handleTypes: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT as u32,
                };
                alloc_info.pNext = (&export_info as *const VkExportMemoryAllocateInfo).cast();
                valid_fd_types = fd_type_bit(BlobFdType::Dmabuf);
            } else {
                args.ret = VK_ERROR_OUT_OF_DEVICE_MEMORY;
                return Ok(());
            }
        }
    }

    // Force external backing for HOST_VISIBLE allocations that the guest may map.
    let might_export_to_map =
        !is_import && !might_export_to_share && (property_flags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT as u32) != 0;
    if might_export_to_map {
        let support_export = pd.is_dma_buf_fd_export_supported || pd.is_opaque_fd_export_supported;
        // CPU Vulkan drivers may export only opaque Vulkan handles, which the
        // vhost-user GPU frontend cannot map as files.
        let cpu_needs_shm = pd.properties.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU
            && !pd.is_dma_buf_fd_export_supported;
        if pd.ext_external_memory_host && (!support_export || cpu_needs_shm) {
            let align = pd.host_ptr_props.minImportedHostPointerAlignment;
            let Some(shm) = ShmBacking::create(None, alloc_info.allocationSize, align) else {
                args.ret = VK_ERROR_OUT_OF_HOST_MEMORY;
                return Ok(());
            };
            if cpu_needs_shm {
                let Some(get_props) = dev.proc_table.GetMemoryHostPointerPropertiesEXT else {
                    args.ret = VK_ERROR_OUT_OF_DEVICE_MEMORY;
                    return Ok(());
                };
                let mut props = VkMemoryHostPointerPropertiesEXT {
                    sType: VK_STRUCTURE_TYPE_MEMORY_HOST_POINTER_PROPERTIES_EXT,
                    ..Default::default()
                };
                // SAFETY: The allocation is live and aligned for host-pointer import.
                let result = unsafe {
                    get_props(
                        dev.handle,
                        VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
                        shm.ptr.cast::<c_void>(),
                        &mut props,
                    )
                };
                if result != VK_SUCCESS
                    || props.memoryTypeBits & (1 << alloc_info.memoryTypeIndex) == 0
                {
                    args.ret = VK_ERROR_OUT_OF_DEVICE_MEMORY;
                    return Ok(());
                }
            }
            host_ptr_info = VkImportMemoryHostPointerInfoEXT {
                sType: VK_STRUCTURE_TYPE_IMPORT_MEMORY_HOST_POINTER_INFO_EXT,
                pNext: alloc_info.pNext,
                handleType: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
                pHostPointer: shm.ptr.cast::<c_void>(),
            };
            alloc_info.pNext = (&host_ptr_info as *const VkImportMemoryHostPointerInfoEXT).cast();
            alloc_info.allocationSize = shm.size as u64;
            valid_fd_types = fd_type_bit(BlobFdType::Shm);
            shm_backing = Some(shm);
        } else if support_export {
            let (handle_type, fd_type) = if pd.is_dma_buf_fd_export_supported {
                (VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, BlobFdType::Dmabuf)
            } else {
                alloc_info.allocationSize = align_up_u64(alloc_info.allocationSize, page_size() as u64);
                (VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT, BlobFdType::Opaque)
            };
            export_info = VkExportMemoryAllocateInfo {
                sType: VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
                pNext: alloc_info.pNext,
                handleTypes: handle_type as u32,
            };
            alloc_info.pNext = (&export_info as *const VkExportMemoryAllocateInfo).cast();
            valid_fd_types = fd_type_bit(fd_type);
        }
    }

    // Charge non-import allocations against the session VRAM cap before calling the host driver.
    // Imports (DMA-BUF / opaque FD / SHM) alias already-allocated memory and do not consume new VRAM.
    let vram_reservation = if !is_import {
        if let Some(budget) = pd.vram_budget.as_ref().filter(|b| b.limit_bytes() > 0) {
            let Some(resv) = budget.try_reserve(alloc_info.allocationSize) else {
                args.ret = VK_ERROR_OUT_OF_DEVICE_MEMORY;
                return Ok(());
            };
            Some(resv)
        } else {
            None
        }
    } else {
        None
    };

    let Some(alloc_fn) = dev.proc_table.AllocateMemory else {
        return Err(());
    };
    unsafe { vn_replace_vkAllocateMemory_args_handle(args, objects) };
    let mut host_handle: VkDeviceMemory = 0;
    args.ret = unsafe { alloc_fn(args.device, args.pAllocateInfo, ptr::null(), &mut host_handle) };
    if args.ret != VK_SUCCESS {
        return Ok(());
    }

    // Vulkan takes ownership of imported fd upon VK_SUCCESS.
    if let Some(owned) = import_fd_owned.take() {
        let _ = owned.into_raw_fd();
    }

    let alloc_size = alloc_info.allocationSize;
    let mem = Arc::new(VenusDeviceMemory {
        id: guest_id,
        handle: host_handle,
        dev: dev.clone(),
        alloc_size,
        might_export_to_share,
        is_nv_optimal_redirect,
        property_flags,
        valid_fd_types,
        shm: Mutex::new(shm_backing),
        exported: AtomicBool::new(false),
        _vram_reservation: vram_reservation,
    });
    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_DEVICE_MEMORY,
        host_handle,
        ObjectPayload::DeviceMemory(mem),
    ) {
        if let Some(free_fn) = dev.proc_table.FreeMemory {
            unsafe { free_fn(dev.handle, host_handle, ptr::null()) };
        }
        return Err(());
    }
    dev.track_object(guest_id);
    Ok(())
}

pub fn dispatch_free_memory(objects: &ObjectTable, args: &mut Cmd_vkFreeMemory) -> Result<(), ()> {
    let mem_id = args.memory;
    if mem_id == 0 {
        return Ok(());
    }
    let Some(mem) = objects.get_device_memory(mem_id) else {
        return Err(());
    };
    let Some(free_fn) = mem.dev.proc_table.FreeMemory else {
        return Err(());
    };
    unsafe {
        vn_replace_vkFreeMemory_args_handle(args, objects);
        free_fn(args.device, args.memory, ptr::null());
    }
    // Release SHM mapping only after vkFreeMemory completes on host.
    mem.release_backing();
    mem.dev.untrack_object(mem_id);
    let _ = objects.remove_typed(VK_OBJECT_TYPE_DEVICE_MEMORY, mem_id);
    Ok(())
}

pub fn dispatch_get_memory_resource_properties_mesa(
    objects: &ObjectTable,
    resources: &RwLock<HashMap<u32, Arc<ContextResource>>>,
    args: &mut Cmd_vkGetMemoryResourcePropertiesMESA,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let res = resources.read().unwrap().get(&args.resourceId).cloned();
    let Some(res) = res else {
        return Err(());
    };
    let Some((raw_fd, fd_type)) = res.fd_and_type() else {
        args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
        return Ok(());
    };

    unsafe { vn_replace_vkGetMemoryResourcePropertiesMESA_args_handle(args, objects) };
    let props = unsafe { &mut *args.pMemoryResourceProperties };
    match fd_type {
        BlobFdType::Dmabuf => {
            let Some(f) = dev.proc_table.GetMemoryFdPropertiesKHR else {
                args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                return Ok(());
            };
            let mut fd_props = VkMemoryFdPropertiesKHR {
                sType: VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR,
                ..Default::default()
            };
            args.ret = unsafe {
                f(
                    args.device,
                    VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
                    raw_fd,
                    &mut fd_props,
                )
            };
            if args.ret != VK_SUCCESS {
                return Ok(());
            }
            props.memoryTypeBits = fd_props.memoryTypeBits;
            dev.physical_device.mem_type_spoof_bits(&mut props.memoryTypeBits);
        }
        BlobFdType::Shm => {
            let pd = &dev.physical_device;
            if !pd.ext_external_memory_host {
                args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                return Ok(());
            }
            let Some(f) = dev.proc_table.GetMemoryHostPointerPropertiesEXT else {
                args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                return Ok(());
            };
            let align = pd.host_ptr_props.minImportedHostPointerAlignment;
            let Some(shm) = ShmBacking::create(Some(raw_fd), res.size(), align) else {
                args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                return Ok(());
            };
            let mut hp_props = VkMemoryHostPointerPropertiesEXT {
                sType: VK_STRUCTURE_TYPE_MEMORY_HOST_POINTER_PROPERTIES_EXT,
                ..Default::default()
            };
            args.ret = unsafe {
                f(
                    args.device,
                    VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
                    shm.ptr.cast::<c_void>(),
                    &mut hp_props,
                )
            };
            if args.ret != VK_SUCCESS {
                return Ok(());
            }
            props.memoryTypeBits = hp_props.memoryTypeBits;
            dev.physical_device.mem_type_spoof_bits(&mut props.memoryTypeBits);
        }
        BlobFdType::Opaque => {
            let pd = &dev.physical_device;
            let mut bits = 0u32;
            if pd.mem_type_spoof {
                // Guest memory type 0 is synthetic DEVICE_LOCAL-only.
                bits = 1u32;
            } else {
                for i in 0..pd.memory_properties.memoryTypeCount as usize {
                    if (pd.memory_properties.memoryTypes[i].propertyFlags
                        & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT as u32)
                        != 0
                    {
                        bits |= 1u32 << i;
                    }
                }
            }
            if bits == 0 {
                args.ret = VK_ERROR_INVALID_EXTERNAL_HANDLE;
                return Ok(());
            }
            props.memoryTypeBits = bits;
            args.ret = VK_SUCCESS;
        }
    }

    let alloc_size_props = unsafe {
        pnext::find_struct(
            props.pNext,
            VK_STRUCTURE_TYPE_MEMORY_RESOURCE_ALLOCATION_SIZE_PROPERTIES_MESA,
        ) as *mut VkMemoryResourceAllocationSizePropertiesMESA
    };
    if !alloc_size_props.is_null() {
        unsafe { (*alloc_size_props).allocationSize = res.size() };
    }
    Ok(())
}

pub fn export_device_memory_blob(
    mem: &VenusDeviceMemory,
    blob_size: u64,
    blob_flags: u32,
) -> Result<(BlobFdType, OwnedFd, u32), i32> {
    if mem.exported.load(Ordering::Acquire) {
        return Err(-libc::EINVAL);
    }

    let map_info = if mem.is_nv_optimal_redirect {
        // Redirected OPTIMAL scanout images cannot be CPU-mapped via RESOURCE_MAP_BLOB.
        VIRGL_RENDERER_MAP_CACHE_NONE
    } else if (blob_flags & VIRGL_RENDERER_BLOB_FLAG_USE_MAPPABLE) != 0 {
        default_mem_type_is_mappable(mem.property_flags)?
    } else {
        VIRGL_RENDERER_MAP_CACHE_NONE
    };

    if (mem.valid_fd_types & fd_type_bit(BlobFdType::Shm)) != 0 {
        let shm_g = mem.shm.lock().unwrap();
        let Some(shm) = shm_g.as_ref() else {
            return Err(-libc::EINVAL);
        };
        if blob_size > shm.size as u64 {
            return Err(-libc::EINVAL);
        }
        let fd = clone_fd(&shm.fd)?;
        mem.exported.store(true, Ordering::Release);
        return Ok((BlobFdType::Shm, fd, map_info));
    }

    let can_dmabuf = (mem.valid_fd_types & fd_type_bit(BlobFdType::Dmabuf)) != 0;
    let can_opaque = (mem.valid_fd_types & fd_type_bit(BlobFdType::Opaque)) != 0;
    let (fd_type, handle_type) = if (blob_flags & VIRGL_RENDERER_BLOB_FLAG_USE_CROSS_DEVICE) != 0 {
        if can_dmabuf {
            (BlobFdType::Dmabuf, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT)
        } else if can_opaque && mem.is_nv_optimal_redirect {
            (BlobFdType::Opaque, VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT)
        } else {
            return Err(-libc::EINVAL);
        }
    } else if can_dmabuf {
        (BlobFdType::Dmabuf, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT)
    } else if can_opaque {
        (BlobFdType::Opaque, VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT)
    } else {
        return Err(-libc::EINVAL);
    };

    let Some(get_fd) = mem.dev.proc_table.GetMemoryFdKHR else {
        return Err(-libc::ENOTSUP);
    };
    let info = VkMemoryGetFdInfoKHR {
        sType: VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
        pNext: ptr::null(),
        memory: mem.handle,
        handleType: handle_type,
    };
    let mut raw_fd: libc::c_int = -1;
    let ret = unsafe { get_fd(mem.dev.handle, &info, &mut raw_fd) };
    if ret != VK_SUCCESS || raw_fd < 0 {
        return Err(-libc::EINVAL);
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    if fd_type == BlobFdType::Dmabuf {
        let Some(sz) = check_fd_seek_size(fd.as_raw_fd()) else {
            return Err(-libc::EINVAL);
        };
        if sz < blob_size {
            return Err(-libc::EINVAL);
        }
    }

    mem.exported.store(true, Ordering::Release);
    Ok((fd_type, fd, map_info))
}
