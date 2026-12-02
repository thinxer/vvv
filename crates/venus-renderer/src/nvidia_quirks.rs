//! Isolated NVIDIA + Venus workarounds matching `virglrenderer/src/venus/`.
//!
//! Covers:
//! 1. `vendorID` remap `0x10de -> 0x1af4` so guest Mesa `vn_wsi_init` preserves DRM node matching.
//! 2. `VK_NV_linear_color_attachment` probing and linear/modifier-0 format promotion.
//! 3. Linear / `DRM_FORMAT_MOD_LINEAR` color-attachment usage stripping (`INPUT_ATTACHMENT | ATTACHMENT_FEEDBACK_LOOP_EXT`).
//! 4. 128-byte aligned row-pitch splice via `VkImageDrmFormatModifierExplicitCreateInfoEXT` for modifier-0 2D images.
//! 5. `driverVersion` floor to `590.48.01` (`0x938c0040`) for DMA-BUF WSI when `nv_linear_color_attachment` quirks are active.

use core::ffi::c_void;
use std::ptr;

use crate::generated::vk_sys::*;
use crate::pnext::find_struct;

pub const PCI_VENDOR_ID_NVIDIA: u32 = 0x10de;
pub const PCI_VENDOR_ID_VIRTIO: u32 = 0x1af4;

pub const NV_LINEAR_UNSUPPORTED_USAGE_MASK: VkImageUsageFlags =
    (VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT | VK_IMAGE_USAGE_ATTACHMENT_FEEDBACK_LOOP_BIT_EXT) as u32;

#[inline]
pub fn remap_vendor_id(props: &mut VkPhysicalDeviceProperties) {
    if props.vendorID == PCI_VENDOR_ID_NVIDIA {
        props.vendorID = PCI_VENDOR_ID_VIRTIO;
    }
}

/// Minimum NVIDIA Vulkan `driverVersion` accepted by Mesa 26.2 `vn_wsi_init()`
/// for hardware DMA-BUF Wayland WSI (`sw_device = false`) instead of forcing
/// `wl_shm` software WSI (Mesa checks `renderer_driver_version <= 0x938c003f`,
/// i.e. 590.48.0.63).
pub const NV_MIN_DMABUF_WSI_DRIVER_VERSION: u32 = (590 << 22) | (48 << 14) | (1 << 6); // 0x938c0040

/// Raise pre-590.48 NVIDIA `driverVersion` to `590.48.01` when `NV_linear_color_attachment`
/// quirks are active so guest Mesa enables zero-copy DMA-BUF WSI.
#[inline]
pub fn floor_driver_version_for_dmabuf_wsi(
    props: &mut VkPhysicalDeviceProperties,
    is_nvidia: bool,
    nv_linear_color_attachment: bool,
) {
    if is_nvidia
        && nv_linear_color_attachment
        && props.driverVersion < NV_MIN_DMABUF_WSI_DRIVER_VERSION
    {
        props.driverVersion = NV_MIN_DMABUF_WSI_DRIVER_VERSION;
    }
}

pub fn probe_nv_linear_color_attachment(
    vk: &PhysicalDeviceProcTable,
    handle: VkPhysicalDevice,
) -> bool {
    let Some(get_features2) = vk.GetPhysicalDeviceFeatures2 else {
        return false;
    };
    if vk.GetPhysicalDeviceFormatProperties2.is_none() {
        return false;
    }
    let mut lin_feat = VkPhysicalDeviceLinearColorAttachmentFeaturesNV {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_LINEAR_COLOR_ATTACHMENT_FEATURES_NV,
        pNext: ptr::null_mut(),
        linearColorAttachment: VK_FALSE,
    };
    let mut feat2 = VkPhysicalDeviceFeatures2 {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
        pNext: (&mut lin_feat as *mut VkPhysicalDeviceLinearColorAttachmentFeaturesNV).cast::<c_void>(),
        features: VkPhysicalDeviceFeatures::default(),
    };
    unsafe { get_features2(handle, &mut feat2) };
    lin_feat.linearColorAttachment == VK_TRUE
}

pub unsafe fn promote_linear_color_attachment(
    vk: &PhysicalDeviceProcTable,
    handle: VkPhysicalDevice,
    enabled: bool,
    format: VkFormat,
    fp: &mut VkFormatProperties,
    pnext: *mut c_void,
) {
    if !enabled {
        return;
    }
    if (fp.optimalTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32) == 0
        || (fp.linearTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32) != 0
    {
        return;
    }
    let Some(get_fp2) = vk.GetPhysicalDeviceFormatProperties2 else {
        return;
    };
    let mut probe_fp3 = VkFormatProperties3 {
        sType: VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_3,
        pNext: ptr::null_mut(),
        linearTilingFeatures: 0,
        optimalTilingFeatures: 0,
        bufferFeatures: 0,
    };
    let mut probe_fp2 = VkFormatProperties2 {
        sType: VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2,
        pNext: (&mut probe_fp3 as *mut VkFormatProperties3).cast::<c_void>(),
        formatProperties: VkFormatProperties::default(),
    };
    unsafe { get_fp2(handle, format, &mut probe_fp2) };
    if (probe_fp3.linearTilingFeatures & VK_FORMAT_FEATURE_2_LINEAR_COLOR_ATTACHMENT_BIT_NV) == 0 {
        return;
    }

    let extra: VkFormatFeatureFlags = (VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32)
        | (fp.optimalTilingFeatures & (VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BLEND_BIT as u32));
    fp.linearTilingFeatures |= extra;

    let mut cur = pnext as *mut VkBaseOutStructure;
    while !cur.is_null() {
        let stype = unsafe { (*cur).sType };
        match stype {
            VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_3 => {
                let fp3 = unsafe { &mut *(cur as *mut VkFormatProperties3) };
                fp3.linearTilingFeatures |= extra as VkFormatFeatureFlags2;
            }
            VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT => {
                let l = unsafe { &mut *(cur as *mut VkDrmFormatModifierPropertiesListEXT) };
                if !l.pDrmFormatModifierProperties.is_null() {
                    for i in 0..l.drmFormatModifierCount as usize {
                        let m = unsafe { &mut *l.pDrmFormatModifierProperties.add(i) };
                        if m.drmFormatModifier == 0 {
                            m.drmFormatModifierTilingFeatures |= extra;
                        }
                    }
                }
            }
            VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_2_EXT => {
                let l = unsafe { &mut *(cur as *mut VkDrmFormatModifierPropertiesList2EXT) };
                if !l.pDrmFormatModifierProperties.is_null() {
                    for i in 0..l.drmFormatModifierCount as usize {
                        let m = unsafe { &mut *l.pDrmFormatModifierProperties.add(i) };
                        if m.drmFormatModifier == 0 {
                            m.drmFormatModifierTilingFeatures |= extra as VkFormatFeatureFlags2;
                        }
                    }
                }
            }
            _ => {}
        }
        cur = unsafe { (*cur).pNext };
    }
}

pub unsafe fn image_format_info_is_linear_mod(info: &VkPhysicalDeviceImageFormatInfo2) -> bool {
    if info.tiling == VK_IMAGE_TILING_LINEAR {
        return true;
    }
    if info.tiling == VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT {
        let mod_info = unsafe {
            find_struct(
                info.pNext,
                VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
            ) as *const VkPhysicalDeviceImageDrmFormatModifierInfoEXT
        };
        if !mod_info.is_null() && unsafe { (*mod_info).drmFormatModifier } == 0 {
            return true;
        }
    }
    false
}

pub unsafe fn image_create_info_is_linear_mod_only(ci: &VkImageCreateInfo) -> bool {
    if ci.tiling == VK_IMAGE_TILING_LINEAR {
        return true;
    }
    if ci.tiling == VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT {
        let mod_list = unsafe {
            find_struct(
                ci.pNext,
                VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
            ) as *const VkImageDrmFormatModifierListCreateInfoEXT
        };
        if !mod_list.is_null() {
            let ml = unsafe { &*mod_list };
            if ml.drmFormatModifierCount == 1
                && !ml.pDrmFormatModifiers.is_null()
                && unsafe { *ml.pDrmFormatModifiers } == 0
            {
                return true;
            }
        }
        let mod_exp = unsafe {
            find_struct(
                ci.pNext,
                VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
            ) as *const VkImageDrmFormatModifierExplicitCreateInfoEXT
        };
        if !mod_exp.is_null() && unsafe { (*mod_exp).drmFormatModifier } == 0 {
            return true;
        }
    }
    false
}

pub fn probe_linear_row_pitch(
    vk: &DeviceProcTable,
    device: VkDevice,
    ci: &VkImageCreateInfo,
) -> Option<VkDeviceSize> {
    let create_image = vk.CreateImage?;
    let get_layout = vk.GetImageSubresourceLayout?;
    let destroy_image = vk.DestroyImage?;

    let mut probe_ci = *ci;
    probe_ci.pNext = ptr::null();
    probe_ci.flags = 0;
    probe_ci.tiling = VK_IMAGE_TILING_LINEAR;
    probe_ci.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32;

    let mut probe_img: VkImage = 0;
    if unsafe { create_image(device, &probe_ci, ptr::null(), &mut probe_img) } != VK_SUCCESS {
        return None;
    }

    let sub = VkImageSubresource {
        aspectMask: VK_IMAGE_ASPECT_COLOR_BIT as u32,
        mipLevel: 0,
        arrayLayer: 0,
    };
    let mut lay = VkSubresourceLayout::default();
    unsafe {
        get_layout(device, probe_img, &sub, &mut lay);
        destroy_image(device, probe_img, ptr::null());
    }

    if lay.rowPitch == 0 {
        None
    } else {
        Some((lay.rowPitch + 127) & !127)
    }
}

/// Find the mutable plane-0 `VkSubresourceLayout` pointer when creating a non-disjoint
/// single-plane `DRM_FORMAT_MOD_LINEAR` (`0`) image with a non-zero explicit offset via
/// `VkImageDrmFormatModifierExplicitCreateInfoEXT`.
///
/// On NVIDIA 580.x drivers, `vkCreateImage` with `pPlaneLayouts[0].offset > 0` causes
/// `vkGetImageMemoryRequirements(2)` and `vkGetImageSubresourceLayout` to omit the offset,
/// AND the texture sampler (`vkCmdBlitImage` / shader sampling) completely ignores
/// `pPlaneLayouts[0].offset` and samples from offset 0 (causing severe green/magenta chroma
/// corruption when Mesa Zink imports the UV plane of an NV12 DMA-BUF). Shifting the plane-0
/// offset to `0` at `vkCreateImage` time and adding it to `vkBindImageMemory(2)::memoryOffset`
/// fixes both sampling and memory requirements.
pub unsafe fn find_explicit_linear_plane0_layout_mut(
    ci: &VkImageCreateInfo,
) -> Option<*mut VkSubresourceLayout> {
    if ci.tiling != VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT
        || (ci.flags & VK_IMAGE_CREATE_DISJOINT_BIT as u32) != 0
    {
        return None;
    }
    let mod_exp = unsafe {
        find_struct(
            ci.pNext,
            VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
        ) as *const VkImageDrmFormatModifierExplicitCreateInfoEXT
    };
    if mod_exp.is_null() {
        return None;
    }
    let me = unsafe { &*mod_exp };
    if me.drmFormatModifier == 0
        && me.drmFormatModifierPlaneCount == 1
        && !me.pPlaneLayouts.is_null()
        && unsafe { (*me.pPlaneLayouts).offset } > 0
    {
        Some(me.pPlaneLayouts as *mut VkSubresourceLayout)
    } else {
        None
    }
}

#[inline]
pub fn adjust_mem_reqs_for_omitted_offset(reqs: &mut VkMemoryRequirements, missing_offset: u64) {
    if missing_offset == 0 {
        return;
    }
    let sum = reqs.size.saturating_add(missing_offset);
    let align = reqs.alignment;
    reqs.size = if align > 1 && align.is_power_of_two() {
        (sum.saturating_add(align - 1)) & !(align - 1)
    } else {
        sum
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_wsi_driver_version_threshold() {
        assert_eq!(NV_MIN_DMABUF_WSI_DRIVER_VERSION, 0x938c_0040);
        assert!(NV_MIN_DMABUF_WSI_DRIVER_VERSION > 0x938c_003f);

        let v580 = (580 << 22) | (178 << 14) | (4 << 6);
        let mut props = VkPhysicalDeviceProperties {
            driverVersion: v580,
            ..Default::default()
        };
        floor_driver_version_for_dmabuf_wsi(&mut props, true, true);
        assert_eq!(props.driverVersion, 0x938c_0040);

        let v595 = 595 << 22;
        props.driverVersion = v595;
        floor_driver_version_for_dmabuf_wsi(&mut props, true, true);
        assert_eq!(props.driverVersion, v595);

        props.driverVersion = v580;
        floor_driver_version_for_dmabuf_wsi(&mut props, false, true);
        assert_eq!(props.driverVersion, v580);
        floor_driver_version_for_dmabuf_wsi(&mut props, true, false);
        assert_eq!(props.driverVersion, v580);
    }

    #[test]
    fn explicit_single_plane_offset_detection_and_adjustment() {
        let plane = VkSubresourceLayout {
            offset: 983_040,
            rowPitch: 1280,
            ..Default::default()
        };
        let mod_exp = VkImageDrmFormatModifierExplicitCreateInfoEXT {
            sType: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
            pNext: ptr::null(),
            drmFormatModifier: 0,
            drmFormatModifierPlaneCount: 1,
            pPlaneLayouts: &plane,
        };
        let mut ci = VkImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            pNext: (&mod_exp as *const VkImageDrmFormatModifierExplicitCreateInfoEXT).cast(),
            tiling: VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
            ..Default::default()
        };
        assert_eq!(
            unsafe { find_explicit_linear_plane0_layout_mut(&ci).map(|p| (*p).offset) },
            Some(983_040)
        );

        // Disjoint images bind each plane separately; do not shift.
        ci.flags = VK_IMAGE_CREATE_DISJOINT_BIT as u32;
        assert!(unsafe { find_explicit_linear_plane0_layout_mut(&ci) }.is_none());
        ci.flags = 0;

        // Multi-plane explicit layouts are not shifted.
        let mod_exp_2 = VkImageDrmFormatModifierExplicitCreateInfoEXT {
            drmFormatModifierPlaneCount: 2,
            ..mod_exp
        };
        ci.pNext = (&mod_exp_2 as *const VkImageDrmFormatModifierExplicitCreateInfoEXT).cast();
        assert!(unsafe { find_explicit_linear_plane0_layout_mut(&ci) }.is_none());

        // Non-linear modifier is not shifted.
        let mod_exp_tiled = VkImageDrmFormatModifierExplicitCreateInfoEXT {
            drmFormatModifier: 0x0300_0000_0060_6014,
            ..mod_exp
        };
        ci.pNext = (&mod_exp_tiled as *const VkImageDrmFormatModifierExplicitCreateInfoEXT).cast();
        assert!(unsafe { find_explicit_linear_plane0_layout_mut(&ci) }.is_none());
        ci.pNext = (&mod_exp as *const VkImageDrmFormatModifierExplicitCreateInfoEXT).cast();

        // Non-modifier tiling ignored.
        ci.tiling = VK_IMAGE_TILING_LINEAR;
        assert!(unsafe { find_explicit_linear_plane0_layout_mut(&ci) }.is_none());

        let mut reqs = VkMemoryRequirements {
            size: 460_800,
            alignment: 32,
            memoryTypeBits: 0xf,
        };
        adjust_mem_reqs_for_omitted_offset(&mut reqs, 983_040);
        assert_eq!(reqs.size, 1_443_840);
    }
}
