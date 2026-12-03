//! Isolated NVIDIA + Venus workarounds.
//!
//! Covers:
//! 1. `vendorID` remap `0x10de -> 0x1af4` so guest Mesa `vn_wsi_init` preserves DRM node matching.
//! 2. `driverVersion` floor to `590.48.01` (`0x938c0040`) so guest Mesa enables zero-copy DMA-BUF WSI.
//! 3. Canonical `VK_IMAGE_TILING_OPTIMAL` + dedicated `OPAQUE_FD` redirection for guest `LINEAR` /
//!    `DRM_FORMAT_MOD_LINEAR` (`0`) 2D `COLOR_ATTACHMENT` scanout images, avoiding NVIDIA's
//!    `VK_NV_linear_color_attachment` extension and its Blackwell `Xid 69` linear-color +
//!    tiled-depth/stencil hardware fault while enabling direct GPU texture scanout to CUDA/NVENC.
//! 4. Plane-0 explicit-offset shifting for non-disjoint `DRM_FORMAT_MOD_LINEAR` images (NV12 UV plane).

use core::ffi::c_void;

use crate::generated::vk_sys::*;
use crate::pnext::find_struct;

pub const PCI_VENDOR_ID_NVIDIA: u32 = 0x10de;
pub const PCI_VENDOR_ID_VIRTIO: u32 = 0x1af4;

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

/// Raise pre-590.48 NVIDIA `driverVersion` to `590.48.01` so guest Mesa enables
/// zero-copy DMA-BUF WSI on NVIDIA hosts.
#[inline]
pub fn floor_driver_version_for_dmabuf_wsi(
    props: &mut VkPhysicalDeviceProperties,
    is_nvidia: bool,
) {
    if is_nvidia && props.driverVersion < NV_MIN_DMABUF_WSI_DRIVER_VERSION {
        props.driverVersion = NV_MIN_DMABUF_WSI_DRIVER_VERSION;
    }
}

/// Single-plane uncompressed RGB(A) color formats eligible for canonical
/// `VK_IMAGE_TILING_OPTIMAL` redirection when requested as `LINEAR` / `mod 0`
/// `COLOR_ATTACHMENT` on NVIDIA hosts.
///
/// Explicitly excludes `R8_UNORM`, `R8G8_UNORM`, multi-plane YCbCr formats (used
/// by NV12 video decode DMA-BUFs), depth/stencil, and compressed formats.
#[inline]
pub fn linear_redirect_format_bpp(format: VkFormat) -> Option<u32> {
    match format {
        VK_FORMAT_B8G8R8A8_UNORM
        | VK_FORMAT_B8G8R8A8_SRGB
        | VK_FORMAT_R8G8B8A8_UNORM
        | VK_FORMAT_R8G8B8A8_SRGB
        | VK_FORMAT_A8B8G8R8_UNORM_PACK32
        | VK_FORMAT_A8B8G8R8_SRGB_PACK32
        | VK_FORMAT_A2B10G10R10_UNORM_PACK32
        | VK_FORMAT_A2R10G10B10_UNORM_PACK32
        | VK_FORMAT_B10G11R11_UFLOAT_PACK32 => Some(4),
        VK_FORMAT_R5G6B5_UNORM_PACK16
        | VK_FORMAT_B5G6R5_UNORM_PACK16
        | VK_FORMAT_A1R5G5B5_UNORM_PACK16
        | VK_FORMAT_R4G4B4A4_UNORM_PACK16
        | VK_FORMAT_B4G4R4A4_UNORM_PACK16 => Some(2),
        VK_FORMAT_R16G16B16A16_UNORM | VK_FORMAT_R16G16B16A16_SFLOAT => Some(8),
        _ => None,
    }
}

/// Single- or two-channel formats used by Mesa Zink to import individual planes of
/// linear YUV video DMA-BUFs (NV12 = `R8` + `R8G8`, P010 = `R16` + `R16G16`).
///
/// Zink's `get_image_usage_for_feats()` requires `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT`
/// on `DRM_FORMAT_MOD_LINEAR` even for `PIPE_BIND_SAMPLER_VIEW` imports and speculatively
/// adds `VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT` to `vkCreateImage`. Because these images
/// must remain genuinely linear (explicit pitch/offset into an NV12/P010 buffer) and are
/// only sampled by the compositor, we advertise `COLOR_ATTACHMENT_BIT` on linear / mod 0
/// and strip speculative attachment usage bits when calling the NVIDIA host driver.
#[inline]
pub fn is_linear_yuv_plane_format(format: VkFormat) -> bool {
    matches!(
        format,
        VK_FORMAT_R8_UNORM
            | VK_FORMAT_R8G8_UNORM
            | VK_FORMAT_R16_UNORM
            | VK_FORMAT_R16G16_UNORM
    )
}

const LINEAR_YUV_SPECULATIVE_ATTACHMENT_USAGE: VkImageUsageFlags =
    (VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
        | VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT
        | VK_IMAGE_USAGE_ATTACHMENT_FEEDBACK_LOOP_BIT_EXT) as u32;

/// Strip Zink's speculative `COLOR_ATTACHMENT` usage bits on linear / `DRM_FORMAT_MOD_LINEAR`
/// YUV plane imports (`R8`, `R8G8`, `R16`, `R16G16`) so NVIDIA accepts the real linear image
/// without `VK_NV_linear_color_attachment`.
#[inline]
pub fn strip_speculative_linear_yuv_color_usage(
    enabled: bool,
    format: VkFormat,
    usage: VkImageUsageFlags,
) -> Option<VkImageUsageFlags> {
    if !enabled
        || !is_linear_yuv_plane_format(format)
        || (usage & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32) == 0
    {
        return None;
    }
    let stripped = usage & !LINEAR_YUV_SPECULATIVE_ATTACHMENT_USAGE;
    (stripped != 0).then_some(stripped)
}

/// Metadata retained for a guest `LINEAR` / `mod 0` `COLOR_ATTACHMENT` 2D image
/// that was redirected to a canonical host `VK_IMAGE_TILING_OPTIMAL` image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvOptimalRedirectMeta {
    pub width: u32,
    pub height: u32,
    pub bpp: u32,
    pub row_pitch: u64,
    pub size: u64,
}

impl NvOptimalRedirectMeta {
    pub fn new(width: u32, height: u32, bpp: u32, explicit_row_pitch: Option<u64>) -> Self {
        let min_row = (width.max(1) as u64).saturating_mul(bpp as u64);
        let row_pitch = match explicit_row_pitch {
            Some(p) if p >= min_row => p,
            _ => (min_row.saturating_add(255)) & !255,
        };
        let size = row_pitch.saturating_mul(height.max(1) as u64);
        Self {
            width,
            height,
            bpp,
            row_pitch,
            size,
        }
    }

    pub fn synthesized_layout(&self) -> VkSubresourceLayout {
        VkSubresourceLayout {
            offset: 0,
            size: self.size,
            rowPitch: self.row_pitch,
            arrayPitch: 0,
            depthPitch: 0,
        }
    }
}

/// Advertise `COLOR_ATTACHMENT` (and `COLOR_ATTACHMENT_BLEND` when optimal supports it)
/// on linear / `DRM_FORMAT_MOD_LINEAR` (`0`) tiling for redirectable scanout formats and
/// linear YUV plane formats (`R8`, `R8G8`, `R16`, `R16G16`) on NVIDIA hosts without
/// enabling `VK_NV_linear_color_attachment`.
pub unsafe fn promote_linear_color_attachment(
    enabled: bool,
    format: VkFormat,
    fp: &mut VkFormatProperties,
    pnext: *mut c_void,
) {
    if !enabled
        || (linear_redirect_format_bpp(format).is_none() && !is_linear_yuv_plane_format(format))
    {
        return;
    }
    if (fp.optimalTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32) == 0
        || (fp.linearTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32) != 0
    {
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

/// Decide whether a `VkImageCreateInfo` on an NVIDIA host should be redirected from
/// `LINEAR` / `DRM_FORMAT_MOD_LINEAR` (`0`) to canonical `VK_IMAGE_TILING_OPTIMAL`.
pub unsafe fn should_redirect_linear_color_image(
    enabled: bool,
    ci: &VkImageCreateInfo,
) -> Option<NvOptimalRedirectMeta> {
    if !enabled
        || ci.imageType != VK_IMAGE_TYPE_2D
        || ci.mipLevels != 1
        || ci.arrayLayers != 1
        || ci.samples != VK_SAMPLE_COUNT_1_BIT
        || (ci.flags & VK_IMAGE_CREATE_DISJOINT_BIT as u32) != 0
        || (ci.usage & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32) == 0
    {
        return None;
    }
    let bpp = linear_redirect_format_bpp(ci.format)?;
    if !unsafe { image_create_info_is_linear_mod_only(ci) } {
        return None;
    }
    let mut explicit_row_pitch = None;
    if ci.tiling == VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT {
        let mod_exp = unsafe {
            find_struct(
                ci.pNext,
                VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
            ) as *const VkImageDrmFormatModifierExplicitCreateInfoEXT
        };
        if !mod_exp.is_null() {
            let me = unsafe { &*mod_exp };
            if me.drmFormatModifierPlaneCount != 1 || me.pPlaneLayouts.is_null() {
                return None;
            }
            let plane0 = unsafe { &*me.pPlaneLayouts };
            if plane0.offset != 0 {
                return None;
            }
            if plane0.rowPitch > 0 {
                explicit_row_pitch = Some(plane0.rowPitch);
            }
        }
    }
    Some(NvOptimalRedirectMeta::new(
        ci.extent.width,
        ci.extent.height,
        bpp,
        explicit_row_pitch,
    ))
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
    use std::ptr;

    #[test]
    fn dmabuf_wsi_driver_version_threshold() {
        assert_eq!(NV_MIN_DMABUF_WSI_DRIVER_VERSION, 0x938c_0040);
        assert!(NV_MIN_DMABUF_WSI_DRIVER_VERSION > 0x938c_003f);

        let v580 = (580 << 22) | (178 << 14) | (4 << 6);
        let mut props = VkPhysicalDeviceProperties {
            driverVersion: v580,
            ..Default::default()
        };
        floor_driver_version_for_dmabuf_wsi(&mut props, true);
        assert_eq!(props.driverVersion, 0x938c_0040);

        let v595 = 595 << 22;
        props.driverVersion = v595;
        floor_driver_version_for_dmabuf_wsi(&mut props, true);
        assert_eq!(props.driverVersion, v595);

        props.driverVersion = v580;
        floor_driver_version_for_dmabuf_wsi(&mut props, false);
        assert_eq!(props.driverVersion, v580);
    }

    #[test]
    fn linear_color_redirect_filters_formats_modifiers_and_synthesizes_layout() {
        let mods = [0u64];
        let mod_list = VkImageDrmFormatModifierListCreateInfoEXT {
            sType: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
            pNext: ptr::null(),
            drmFormatModifierCount: 1,
            pDrmFormatModifiers: mods.as_ptr(),
        };
        let mut ci = VkImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            pNext: (&mod_list as *const VkImageDrmFormatModifierListCreateInfoEXT).cast(),
            imageType: VK_IMAGE_TYPE_2D,
            format: VK_FORMAT_B8G8R8A8_UNORM,
            extent: VkExtent3D {
                width: 1920,
                height: 1080,
                depth: 1,
            },
            mipLevels: 1,
            arrayLayers: 1,
            samples: VK_SAMPLE_COUNT_1_BIT,
            tiling: VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
            usage: (VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT) as u32,
            ..Default::default()
        };
        let meta = unsafe { should_redirect_linear_color_image(true, &ci) }.unwrap();
        assert_eq!(meta.row_pitch, 7680);
        assert_eq!(meta.size, 7680 * 1080);
        assert_eq!(meta.synthesized_layout().offset, 0);
        assert_eq!(meta.synthesized_layout().rowPitch, 7680);

        // Disabled -> never redirects.
        assert!(unsafe { should_redirect_linear_color_image(false, &ci) }.is_none());

        // Multi-modifier list including tiled NVIDIA modifier -> do not redirect.
        let multi_mods = [0x0300_0000_0060_6014u64, 0u64];
        let multi_list = VkImageDrmFormatModifierListCreateInfoEXT {
            drmFormatModifierCount: 2,
            pDrmFormatModifiers: multi_mods.as_ptr(),
            ..mod_list
        };
        ci.pNext = (&multi_list as *const VkImageDrmFormatModifierListCreateInfoEXT).cast();
        assert!(unsafe { should_redirect_linear_color_image(true, &ci) }.is_none());
        ci.pNext = (&mod_list as *const VkImageDrmFormatModifierListCreateInfoEXT).cast();

        // NV12 single-plane Y/UV formats (R8/R8G8) are never promoted or redirected.
        ci.format = VK_FORMAT_R8_UNORM;
        assert!(unsafe { should_redirect_linear_color_image(true, &ci) }.is_none());
        ci.format = VK_FORMAT_R8G8_UNORM;
        assert!(unsafe { should_redirect_linear_color_image(true, &ci) }.is_none());
        ci.format = VK_FORMAT_B8G8R8A8_UNORM;

        // Without COLOR_ATTACHMENT_BIT -> stays real linear DMA-BUF.
        ci.usage = VK_IMAGE_USAGE_SAMPLED_BIT as u32;
        assert!(unsafe { should_redirect_linear_color_image(true, &ci) }.is_none());
    }

    #[test]
    fn promote_linear_color_attachment_updates_mod0_and_yuv_planes() {
        let mut mod_props = [
            VkDrmFormatModifierPropertiesEXT {
                drmFormatModifier: 0,
                drmFormatModifierPlaneCount: 1,
                drmFormatModifierTilingFeatures: VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT as u32,
            },
            VkDrmFormatModifierPropertiesEXT {
                drmFormatModifier: 0x0300_0000_0060_6014,
                drmFormatModifierPlaneCount: 1,
                drmFormatModifierTilingFeatures: VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32,
            },
        ];
        let mut mod_list = VkDrmFormatModifierPropertiesListEXT {
            sType: VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
            pNext: ptr::null_mut(),
            drmFormatModifierCount: 2,
            pDrmFormatModifierProperties: mod_props.as_mut_ptr(),
        };
        let mut fp = VkFormatProperties {
            linearTilingFeatures: VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT as u32,
            optimalTilingFeatures: (VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT
                | VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BLEND_BIT) as u32,
            bufferFeatures: 0,
        };
        unsafe {
            promote_linear_color_attachment(
                true,
                VK_FORMAT_B8G8R8A8_UNORM,
                &mut fp,
                (&mut mod_list as *mut VkDrmFormatModifierPropertiesListEXT).cast(),
            );
        }
        assert_ne!(
            fp.linearTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32,
            0
        );
        assert_ne!(
            fp.linearTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BLEND_BIT as u32,
            0
        );
        assert_ne!(
            mod_props[0].drmFormatModifierTilingFeatures
                & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32,
            0
        );

        // NV12/P010 YUV plane formats are promoted on mod 0 so Zink accepts DMA-BUF import,
        // while depth formats stay untouched.
        let mut fp_r8 = VkFormatProperties {
            linearTilingFeatures: VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT as u32,
            optimalTilingFeatures: VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32,
            bufferFeatures: 0,
        };
        unsafe {
            promote_linear_color_attachment(true, VK_FORMAT_R8_UNORM, &mut fp_r8, ptr::null_mut());
        }
        assert_ne!(
            fp_r8.linearTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32,
            0
        );

        let mut fp_depth = VkFormatProperties {
            linearTilingFeatures: VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT as u32,
            optimalTilingFeatures: VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32,
            bufferFeatures: 0,
        };
        unsafe {
            promote_linear_color_attachment(
                true,
                VK_FORMAT_D24_UNORM_S8_UINT,
                &mut fp_depth,
                ptr::null_mut(),
            );
        }
        assert_eq!(
            fp_depth.linearTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT as u32,
            0
        );

        assert_eq!(
            strip_speculative_linear_yuv_color_usage(
                true,
                VK_FORMAT_R8_UNORM,
                (VK_IMAGE_USAGE_SAMPLED_BIT
                    | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
                    | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
                    | VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT) as u32,
            ),
            Some((VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT) as u32)
        );
        // Pure color-attachment usage with no remaining bits is not stripped to 0.
        assert_eq!(
            strip_speculative_linear_yuv_color_usage(
                true,
                VK_FORMAT_R8G8_UNORM,
                VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32,
            ),
            None
        );
        // Non-YUV formats are unaffected.
        assert_eq!(
            strip_speculative_linear_yuv_color_usage(
                true,
                VK_FORMAT_B8G8R8A8_UNORM,
                (VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT) as u32,
            ),
            None
        );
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
