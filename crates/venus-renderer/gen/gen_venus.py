#!/usr/bin/env python3
"""Pure-Rust Venus protocol code generator (stdlib + vkxml.py only)."""

from __future__ import annotations

import argparse
import copy
import difflib
from pathlib import Path
import re
import sys
import xml.etree.ElementTree as ET

sys.dont_write_bytecode = True

VN_WIRE_FORMAT_VERSION = 1

VK_XML_EXTENSION_LIST = [
    # Venus extensions
    'VK_EXT_command_serialization',
    'VK_MESA_venus_protocol',
    # promoted to VK_VERSION_1_1
    'VK_KHR_16bit_storage',
    'VK_KHR_bind_memory2',
    'VK_KHR_dedicated_allocation',
    'VK_KHR_descriptor_update_template',
    'VK_KHR_device_group',
    'VK_KHR_device_group_creation',
    'VK_KHR_external_fence',
    'VK_KHR_external_fence_capabilities',
    'VK_KHR_external_memory',
    'VK_KHR_external_memory_capabilities',
    'VK_KHR_external_semaphore',
    'VK_KHR_external_semaphore_capabilities',
    'VK_KHR_get_memory_requirements2',
    'VK_KHR_get_physical_device_properties2',
    'VK_KHR_maintenance1',
    'VK_KHR_maintenance2',
    'VK_KHR_maintenance3',
    'VK_KHR_multiview',
    'VK_KHR_relaxed_block_layout',
    'VK_KHR_sampler_ycbcr_conversion',
    'VK_KHR_shader_draw_parameters',
    'VK_KHR_storage_buffer_storage_class',
    'VK_KHR_variable_pointers',
    # promoted to VK_VERSION_1_2
    'VK_KHR_8bit_storage',
    'VK_KHR_buffer_device_address',
    'VK_KHR_create_renderpass2',
    'VK_KHR_depth_stencil_resolve',
    'VK_KHR_draw_indirect_count',
    'VK_KHR_driver_properties',
    'VK_KHR_image_format_list',
    'VK_KHR_imageless_framebuffer',
    'VK_KHR_sampler_mirror_clamp_to_edge',
    'VK_KHR_separate_depth_stencil_layouts',
    'VK_KHR_shader_atomic_int64',
    'VK_KHR_shader_float16_int8',
    'VK_KHR_shader_float_controls',
    'VK_KHR_shader_subgroup_extended_types',
    'VK_KHR_spirv_1_4',
    'VK_KHR_timeline_semaphore',
    'VK_KHR_uniform_buffer_standard_layout',
    'VK_KHR_vulkan_memory_model',
    'VK_EXT_descriptor_indexing',
    'VK_EXT_host_query_reset',
    'VK_EXT_sampler_filter_minmax',
    'VK_EXT_scalar_block_layout',
    'VK_EXT_separate_stencil_usage',
    'VK_EXT_shader_viewport_index_layer',
    # promoted to VK_VERSION_1_3
    'VK_KHR_copy_commands2',
    'VK_KHR_dynamic_rendering',
    'VK_KHR_format_feature_flags2',
    'VK_KHR_maintenance4',
    'VK_KHR_shader_integer_dot_product',
    'VK_KHR_shader_non_semantic_info',
    'VK_KHR_shader_terminate_invocation',
    'VK_KHR_synchronization2',
    'VK_KHR_zero_initialize_workgroup_memory',
    'VK_EXT_4444_formats',
    'VK_EXT_extended_dynamic_state',
    'VK_EXT_extended_dynamic_state2',
    'VK_EXT_image_robustness',
    'VK_EXT_inline_uniform_block',
    'VK_EXT_pipeline_creation_cache_control',
    'VK_EXT_pipeline_creation_feedback',
    'VK_EXT_private_data',
    'VK_EXT_shader_demote_to_helper_invocation',
    'VK_EXT_subgroup_size_control',
    'VK_EXT_texel_buffer_alignment',
    'VK_EXT_texture_compression_astc_hdr',
    'VK_EXT_tooling_info',
    'VK_EXT_ycbcr_2plane_444_formats',
    # promoted to VK_VERSION_1_4
    'VK_KHR_dynamic_rendering_local_read',
    'VK_KHR_global_priority',
    'VK_KHR_index_type_uint8',
    'VK_KHR_line_rasterization',
    'VK_KHR_load_store_op_none',
    'VK_KHR_maintenance5',
    'VK_KHR_maintenance6',
    'VK_KHR_map_memory2',
    'VK_KHR_push_descriptor',
    'VK_KHR_shader_expect_assume',
    'VK_KHR_shader_float_controls2',
    'VK_KHR_shader_subgroup_rotate',
    'VK_KHR_vertex_attribute_divisor',
    'VK_EXT_host_image_copy',
    'VK_EXT_pipeline_protected_access',
    'VK_EXT_pipeline_robustness',
    # KHR extensions
    'VK_KHR_acceleration_structure',
    'VK_KHR_calibrated_timestamps',
    'VK_KHR_compute_shader_derivatives',
    'VK_KHR_cooperative_matrix',
    'VK_KHR_copy_memory_indirect',
    'VK_KHR_deferred_host_operations',
    'VK_KHR_depth_clamp_zero_one',
    'VK_KHR_external_fence_fd',
    'VK_KHR_external_memory_fd',
    'VK_KHR_external_semaphore_fd',
    'VK_KHR_fragment_shader_barycentric',
    'VK_KHR_fragment_shading_rate',
    'VK_KHR_maintenance7',
    'VK_KHR_maintenance8',
    'VK_KHR_maintenance9',
    'VK_KHR_maintenance10',
    'VK_KHR_maintenance11',
    'VK_KHR_pipeline_library',
    'VK_KHR_ray_query',
    'VK_KHR_ray_tracing_maintenance1',
    'VK_KHR_ray_tracing_pipeline',
    'VK_KHR_ray_tracing_position_fetch',
    'VK_KHR_robustness2',
    'VK_KHR_shader_bfloat16',
    'VK_KHR_shader_clock',
    'VK_KHR_shader_constant_data',
    'VK_KHR_shader_fma',
    'VK_KHR_shader_maximal_reconvergence',
    'VK_KHR_shader_quad_control',
    'VK_KHR_shader_relaxed_extended_instruction',
    'VK_KHR_shader_subgroup_uniform_control_flow',
    'VK_KHR_shader_untyped_pointers',
    'VK_KHR_unified_image_layouts',
    'VK_KHR_video_decode_av1',
    'VK_KHR_video_decode_h264',
    'VK_KHR_video_decode_h265',
    'VK_KHR_video_decode_queue',
    'VK_KHR_video_encode_h264',
    'VK_KHR_video_encode_h265',
    'VK_KHR_video_encode_queue',
    'VK_KHR_video_maintenance1',
    'VK_KHR_video_queue',
    'VK_KHR_workgroup_memory_explicit_layout',
    # EXT extensions
    'VK_EXT_attachment_feedback_loop_dynamic_state',
    'VK_EXT_attachment_feedback_loop_layout',
    'VK_EXT_blend_operation_advanced',
    'VK_EXT_border_color_swizzle',
    'VK_EXT_buffer_device_address',
    'VK_EXT_calibrated_timestamps',
    'VK_EXT_color_write_enable',
    'VK_EXT_conditional_rendering',
    'VK_EXT_conservative_rasterization',
    'VK_EXT_custom_border_color',
    'VK_EXT_depth_bias_control',
    'VK_EXT_depth_clamp_control',
    'VK_EXT_depth_clamp_zero_one',
    'VK_EXT_depth_clip_control',
    'VK_EXT_depth_clip_enable',
    'VK_EXT_depth_range_unrestricted',
    'VK_EXT_descriptor_heap',
    'VK_EXT_dynamic_rendering_unused_attachments',
    'VK_EXT_extended_dynamic_state3',
    'VK_EXT_external_memory_acquire_unmodified',
    'VK_EXT_external_memory_dma_buf',
    'VK_EXT_filter_cubic',
    'VK_EXT_fragment_shader_interlock',
    'VK_EXT_global_priority',
    'VK_EXT_global_priority_query',
    'VK_EXT_graphics_pipeline_library',
    'VK_EXT_image_2d_view_of_3d',
    'VK_EXT_image_drm_format_modifier',
    'VK_EXT_image_sliced_view_of_3d',
    'VK_EXT_image_view_min_lod',
    'VK_EXT_index_type_uint8',
    'VK_EXT_legacy_dithering',
    'VK_EXT_legacy_vertex_attributes',
    'VK_EXT_line_rasterization',
    'VK_EXT_load_store_op_none',
    'VK_EXT_memory_budget',
    'VK_EXT_mesh_shader',
    'VK_EXT_multi_draw',
    'VK_EXT_multisampled_render_to_single_sampled',
    'VK_EXT_mutable_descriptor_type',
    'VK_EXT_nested_command_buffer',
    'VK_EXT_non_seamless_cube_map',
    'VK_EXT_pci_bus_info',
    'VK_EXT_pipeline_library_group_handles',
    'VK_EXT_post_depth_coverage',
    'VK_EXT_primitive_restart_index',
    'VK_EXT_primitive_topology_list_restart',
    'VK_EXT_primitives_generated_query',
    'VK_EXT_provoking_vertex',
    'VK_EXT_queue_family_foreign',
    'VK_EXT_rasterization_order_attachment_access',
    'VK_EXT_rgba10x6_formats',
    'VK_EXT_robustness2',
    'VK_EXT_sample_locations',
    'VK_EXT_shader_atomic_float',
    'VK_EXT_shader_atomic_float2',
    'VK_EXT_shader_float8',
    'VK_EXT_shader_image_atomic_int64',
    'VK_EXT_shader_replicated_composites',
    'VK_EXT_shader_split_barrier',
    'VK_EXT_shader_stencil_export',
    'VK_EXT_shader_subgroup_ballot',
    'VK_EXT_shader_subgroup_vote',
    'VK_EXT_shader_tile_image',
    'VK_EXT_shader_uniform_buffer_unsized_array',
    'VK_EXT_transform_feedback',
    'VK_EXT_vertex_attribute_divisor',
    'VK_EXT_vertex_attribute_robustness',
    'VK_EXT_vertex_input_dynamic_state',
    'VK_EXT_ycbcr_image_arrays',
    'VK_EXT_zero_initialize_device_memory',
    # vendor extensions
    'VK_ARM_rasterization_order_attachment_access',
    'VK_GOOGLE_decorate_string',
    'VK_GOOGLE_hlsl_functionality1',
    'VK_GOOGLE_user_type',
    'VK_IMG_filter_cubic',
    'VK_NV_compute_shader_derivatives',
    'VK_VALVE_mutable_descriptor_type',
]

# Video extensions require a private instance opt-in for the corresponding wire commands.
VVV_VIDEO_EXTENSIONS = {name for name in VK_XML_EXTENSION_LIST if name.startswith('VK_KHR_video_')}

STD_VIDEO_HEADERS = [
    'vulkan_video_codec_h264std.h',
    'vulkan_video_codec_h264std_decode.h',
    'vulkan_video_codec_h264std_encode.h',
    'vulkan_video_codec_h265std.h',
    'vulkan_video_codec_h265std_decode.h',
    'vulkan_video_codec_h265std_encode.h',
    'vulkan_video_codec_av1std.h',
    'vulkan_video_codec_av1std_decode.h',
]

STD_VIDEO_PTR_LEN = {
    ('StdVideoEncodeH264ReferenceListsInfo', 'pRefList0ModOperations'): 'refList0ModOpCount',
    ('StdVideoEncodeH264ReferenceListsInfo', 'pRefList1ModOperations'): 'refList1ModOpCount',
    ('StdVideoEncodeH264ReferenceListsInfo', 'pRefPicMarkingOperations'): 'refPicMarkingOpCount',
    ('StdVideoH264SequenceParameterSet', 'pOffsetForRefFrame'): 'num_ref_frames_in_pic_order_cnt_cycle',
    ('StdVideoH265SequenceParameterSet', 'pShortTermRefPicSet'): 'num_short_term_ref_pic_sets',
    ('StdVideoAV1TileInfo', 'pMiColStarts'): 'TileCols',
    ('StdVideoAV1TileInfo', 'pMiRowStarts'): 'TileRows',
    ('StdVideoAV1TileInfo', 'pWidthInSbsMinus1'): 'TileCols',
    ('StdVideoAV1TileInfo', 'pHeightInSbsMinus1'): 'TileRows',
}

# Extensions disabled in vkr_common.c::vkr_extension_table because they are
# implemented on the guest driver side (or unsupported in renderer).
VKR_DISABLED_EXTENSIONS = {
    'VK_EXT_tooling_info',
    'VK_KHR_copy_memory_indirect',
    'VK_KHR_map_memory2',
    'VK_KHR_deferred_host_operations',
}

UNION_DEFAULT_TAGS = {
    'VkClearColorValue': 2,
    'VkClearValue': 0,
    'VkDeviceOrHostAddressKHR': 0,
    'VkDeviceOrHostAddressConstKHR': 0,
    'VkPipelineExecutableStatisticValueKHR': 2,
}

COMMAND_BLOCK_LIST = {
    'vkBuildAccelerationStructuresKHR',
    'vkCopyAccelerationStructureToMemoryKHR',
    'vkCopyMemoryToAccelerationStructureKHR',
    'vkWriteSamplerDescriptorsEXT',
    'vkWriteResourceDescriptorsEXT',
}

IGNORABLE_LIST = {
    ('VkImageCreateInfo', 'pQueueFamilyIndices'): 'sharingMode == VK_SHARING_MODE_CONCURRENT',
    ('VkBufferCreateInfo', 'pQueueFamilyIndices'): 'sharingMode == VK_SHARING_MODE_CONCURRENT',
    ('VkPhysicalDeviceImageDrmFormatModifierInfoEXT', 'pQueueFamilyIndices'):
        'sharingMode == VK_SHARING_MODE_CONCURRENT',
    ('VkFramebufferCreateInfo', 'pAttachments'): '(flags & VK_FRAMEBUFFER_CREATE_IMAGELESS_BIT) == 0',
}

# Host-internal Vulkan types and functions needed by the renderer runtime
# (even when skipped from the Venus wire protocol).
HOST_EXTRA_TYPES = [
    'VkAllocationCallbacks',
    'VkBaseInStructure',
    'VkBaseOutStructure',
    'VkImportMemoryFdInfoKHR',
    'VkMemoryGetFdInfoKHR',
    'VkMemoryFdPropertiesKHR',
    'VkImportMemoryHostPointerInfoEXT',
    'VkMemoryHostPointerPropertiesEXT',
    'VkPhysicalDeviceExternalMemoryHostPropertiesEXT',
    'VkFenceGetFdInfoKHR',
    'VkSemaphoreGetFdInfoKHR',
    'VkImportSemaphoreFdInfoKHR',
    'VkPhysicalDeviceLinearColorAttachmentFeaturesNV',
    'VkExternalMemoryHandleTypeFlagBits',
    'VkExternalFenceHandleTypeFlagBits',
    'VkExternalSemaphoreHandleTypeFlagBits',
    'VkSemaphoreImportFlagBits',
    'VkImageToMemoryCopy',
    'VkCopyImageToMemoryInfo',
    'VkMemoryToImageCopy',
    'VkCopyMemoryToImageInfo',
    'VkHostAddressRangeEXT',
    'VkFormatFeatureFlagBits2',
    'VkPhysicalDeviceVulkan11Properties',
    'VkPhysicalDeviceVulkan12Properties',
    'VkPhysicalDeviceVulkan13Properties',
    'VkPhysicalDeviceVulkan14Properties',
    'VkPhysicalDeviceIDProperties',
    'VkFormatProperties3',
    'VkDrmFormatModifierPropertiesListEXT',
    'VkDrmFormatModifierPropertiesList2EXT',
    'VkImageDrmFormatModifierListCreateInfoEXT',
    'VkImageDrmFormatModifierExplicitCreateInfoEXT',
    'VkPhysicalDeviceImageDrmFormatModifierInfoEXT',
    'VkImageViewUsageCreateInfo',
]

HOST_EXTRA_DEVICE_PROCS = [
    'vkGetMemoryFdKHR',
    'vkGetMemoryFdPropertiesKHR',
    'vkGetFenceFdKHR',
    'vkGetSemaphoreFdKHR',
    'vkImportSemaphoreFdKHR',
    'vkGetMemoryHostPointerPropertiesEXT',
    'vkWriteSamplerDescriptorsEXT',
    'vkWriteResourceDescriptorsEXT',
    'vkCopyImageToMemory',
    'vkCopyMemoryToImage',
]

# Passthrough sets derived strictly from virglrenderer/src/venus/vkr_*.c
TRIVIAL_PASSTHROUGH_NON_CMD = {
    # vkr_physical_device.c
    'vkGetPhysicalDeviceFeatures',
    'vkGetPhysicalDeviceSparseImageFormatProperties',
    'vkGetPhysicalDeviceFeatures2',
    'vkGetPhysicalDeviceQueueFamilyProperties',
    'vkGetPhysicalDeviceQueueFamilyProperties2',
    'vkGetPhysicalDeviceSparseImageFormatProperties2',
    'vkGetPhysicalDeviceExternalBufferProperties',
    'vkGetPhysicalDeviceExternalSemaphoreProperties',
    'vkGetPhysicalDeviceExternalFenceProperties',
    'vkGetPhysicalDeviceCalibrateableTimeDomainsKHR',
    'vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR',
    'vkGetPhysicalDeviceFragmentShadingRatesKHR',
    'vkGetPhysicalDeviceMultisamplePropertiesEXT',
    'vkGetPhysicalDeviceDescriptorSizeEXT',
    # vkr_device.c
    'vkGetDeviceGroupPeerMemoryFeatures',
    'vkGetCalibratedTimestampsKHR',
    # vkr_device_memory.c
    'vkGetDeviceMemoryCommitment',
    'vkGetDeviceMemoryOpaqueCaptureAddress',
    # vkr_buffer.c
    'vkBindBufferMemory',
    'vkBindBufferMemory2',
    'vkGetBufferOpaqueCaptureAddress',
    'vkGetBufferDeviceAddress',
    # vkr_image.c
    'vkGetImageSparseMemoryRequirements',
    'vkGetImageSparseMemoryRequirements2',
    'vkBindImageMemory',
    'vkBindImageMemory2',
    'vkGetImageSubresourceLayout',
    'vkGetImageSubresourceLayout2',
    'vkGetDeviceImageSubresourceLayout',
    'vkGetImageDrmFormatModifierPropertiesEXT',
    'vkGetDeviceImageSparseMemoryRequirements',
    # vkr_queue.c
    'vkResetFences',
    'vkGetFenceStatus',
    'vkWaitForFences',
    'vkGetSemaphoreCounterValue',
    'vkWaitSemaphores',
    'vkSignalSemaphore',
    'vkGetEventStatus',
    'vkSetEvent',
    'vkResetEvent',
    # vkr_pipeline.c
    'vkGetPipelineCacheData',
    'vkMergePipelineCaches',
    'vkGetRayTracingCaptureReplayShaderGroupHandlesKHR',
    'vkGetRayTracingShaderGroupHandlesKHR',
    'vkGetRayTracingShaderGroupStackSizeKHR',
    # vkr_descriptor_set.c
    'vkUpdateDescriptorSets',
    # vkr_render_pass.c
    'vkGetRenderAreaGranularity',
    'vkGetRenderingAreaGranularity',
    # vkr_query_pool.c
    'vkGetQueryPoolResults',
    'vkResetQueryPool',
    # vkr_command_buffer.c (non-vkCmd)
    'vkResetCommandPool',
    'vkTrimCommandPool',
    'vkResetCommandBuffer',
    'vkBeginCommandBuffer',
    'vkEndCommandBuffer',
    # vkr_descriptor_heap.c
    'vkGetImageOpaqueCaptureDataEXT',
    'vkRegisterCustomBorderColorEXT',
    'vkUnregisterCustomBorderColorEXT',
    # vkr_acceleration_structure.c
    'vkGetAccelerationStructureBuildSizesKHR',
    'vkGetAccelerationStructureDeviceAddressKHR',
    'vkGetDeviceAccelerationStructureCompatibilityKHR',
    # vkr_video (VVV Vulkan Video)
    'vkGetPhysicalDeviceVideoCapabilitiesKHR',
    'vkGetPhysicalDeviceVideoFormatPropertiesKHR',
    'vkGetPhysicalDeviceVideoEncodeQualityLevelPropertiesKHR',
    'vkGetEncodedVideoSessionParametersKHR',
    'vkBindVideoSessionMemoryKHR',
    'vkUpdateVideoSessionParametersKHR',
}

# Standard device object create/destroy helpers generated cleanly from vkr_device_object.json
# (excluding commands that require custom hooks: image, image_view, shader_module,
#  device_memory, command_pool, command_buffer, descriptor_pool, descriptor_set).
STANDARD_SIMPLE_OBJECTS = [
    ('buffer', 'VkBuffer', 'VK_OBJECT_TYPE_BUFFER', 'vkCreateBuffer', 'pCreateInfo', 'pBuffer', 'vkDestroyBuffer', 'buffer'),
    ('buffer_view', 'VkBufferView', 'VK_OBJECT_TYPE_BUFFER_VIEW', 'vkCreateBufferView', 'pCreateInfo', 'pView', 'vkDestroyBufferView', 'bufferView'),
    ('descriptor_set_layout', 'VkDescriptorSetLayout', 'VK_OBJECT_TYPE_DESCRIPTOR_SET_LAYOUT', 'vkCreateDescriptorSetLayout', 'pCreateInfo', 'pSetLayout', 'vkDestroyDescriptorSetLayout', 'descriptorSetLayout'),
    ('descriptor_update_template', 'VkDescriptorUpdateTemplate', 'VK_OBJECT_TYPE_DESCRIPTOR_UPDATE_TEMPLATE', 'vkCreateDescriptorUpdateTemplate', 'pCreateInfo', 'pDescriptorUpdateTemplate', 'vkDestroyDescriptorUpdateTemplate', 'descriptorUpdateTemplate'),
    ('sampler', 'VkSampler', 'VK_OBJECT_TYPE_SAMPLER', 'vkCreateSampler', 'pCreateInfo', 'pSampler', 'vkDestroySampler', 'sampler'),
    ('sampler_ycbcr_conversion', 'VkSamplerYcbcrConversion', 'VK_OBJECT_TYPE_SAMPLER_YCBCR_CONVERSION', 'vkCreateSamplerYcbcrConversion', 'pCreateInfo', 'pYcbcrConversion', 'vkDestroySamplerYcbcrConversion', 'ycbcrConversion'),
    ('pipeline_layout', 'VkPipelineLayout', 'VK_OBJECT_TYPE_PIPELINE_LAYOUT', 'vkCreatePipelineLayout', 'pCreateInfo', 'pPipelineLayout', 'vkDestroyPipelineLayout', 'pipelineLayout'),
    ('pipeline_cache', 'VkPipelineCache', 'VK_OBJECT_TYPE_PIPELINE_CACHE', 'vkCreatePipelineCache', 'pCreateInfo', 'pPipelineCache', 'vkDestroyPipelineCache', 'pipelineCache'),
    ('query_pool', 'VkQueryPool', 'VK_OBJECT_TYPE_QUERY_POOL', 'vkCreateQueryPool', 'pCreateInfo', 'pQueryPool', 'vkDestroyQueryPool', 'queryPool'),
    ('fence', 'VkFence', 'VK_OBJECT_TYPE_FENCE', 'vkCreateFence', 'pCreateInfo', 'pFence', 'vkDestroyFence', 'fence'),
    ('semaphore', 'VkSemaphore', 'VK_OBJECT_TYPE_SEMAPHORE', 'vkCreateSemaphore', 'pCreateInfo', 'pSemaphore', 'vkDestroySemaphore', 'semaphore'),
    ('event', 'VkEvent', 'VK_OBJECT_TYPE_EVENT', 'vkCreateEvent', 'pCreateInfo', 'pEvent', 'vkDestroyEvent', 'event'),
    ('render_pass', 'VkRenderPass', 'VK_OBJECT_TYPE_RENDER_PASS', 'vkCreateRenderPass', 'pCreateInfo', 'pRenderPass', 'vkDestroyRenderPass', 'renderPass'),
    ('render_pass2', 'VkRenderPass', 'VK_OBJECT_TYPE_RENDER_PASS', 'vkCreateRenderPass2', 'pCreateInfo', 'pRenderPass', None, None),
    ('framebuffer', 'VkFramebuffer', 'VK_OBJECT_TYPE_FRAMEBUFFER', 'vkCreateFramebuffer', 'pCreateInfo', 'pFramebuffer', 'vkDestroyFramebuffer', 'framebuffer'),
    ('acceleration_structure', 'VkAccelerationStructureKHR', 'VK_OBJECT_TYPE_ACCELERATION_STRUCTURE_KHR', 'vkCreateAccelerationStructureKHR', 'pCreateInfo', 'pAccelerationStructure', 'vkDestroyAccelerationStructureKHR', 'accelerationStructure'),
    ('video_session', 'VkVideoSessionKHR', 'VK_OBJECT_TYPE_VIDEO_SESSION_KHR', 'vkCreateVideoSessionKHR', 'pCreateInfo', 'pVideoSession', 'vkDestroyVideoSessionKHR', 'videoSession'),
    ('video_session_parameters', 'VkVideoSessionParametersKHR', 'VK_OBJECT_TYPE_VIDEO_SESSION_PARAMETERS_KHR', 'vkCreateVideoSessionParametersKHR', 'pCreateInfo', 'pVideoSessionParameters', 'vkDestroyVideoSessionParametersKHR', 'videoSessionParameters'),
]

RUST_KEYWORDS = {
    'as', 'async', 'await', 'break', 'const', 'continue', 'crate', 'dyn',
    'else', 'enum', 'extern', 'false', 'fn', 'for', 'gen', 'if', 'impl', 'in',
    'let', 'loop', 'match', 'mod', 'move', 'mut', 'pub', 'ref', 'return',
    'self', 'Self', 'static', 'struct', 'super', 'trait', 'true', 'try',
    'type', 'unsafe', 'use', 'where', 'while', 'abstract', 'become', 'box',
    'do', 'final', 'macro', 'override', 'priv', 'typeof', 'unsized', 'virtual',
    'yield',
}


def rs_ident(name: str) -> str:
    return f'r#{name}' if name in RUST_KEYWORDS else name


def field_access(prefix: str, name: str) -> str:
    if not prefix:
        return rs_ident(name)
    if prefix.endswith('.') or prefix.endswith('->'):
        return prefix + rs_ident(name)
    return f'{prefix}{rs_ident(name)}'


class PatchVkXml:
    """Install a thin wrapper capturing XML member order (`c_variables`) prior to reordering."""

    @staticmethod
    def install(vkxml_mod):
        orig_parse_type_struct = vkxml_mod.VkType._parse_type_struct

        @staticmethod
        def wrapped_parse_type_struct(ty, type_elem, type_table):
            orig_parse_type_struct(ty, type_elem, type_table)
            xml_names = [m.find('name').text for m in type_elem.iterfind('member')]
            by_name = {v.name: v for v in ty.variables}
            ty.c_variables = [by_name[n] for n in xml_names]

        vkxml_mod.VkType._parse_type_struct = wrapped_parse_type_struct


def parse_api_constants(vk_xml: Path, vkxml_mod) -> list[tuple[str, str]]:
    tree = ET.parse(vk_xml)
    root = tree.getroot()
    vkxml_mod.VkRegistry.filter_vulkansc(root)
    consts = []
    seen = set()
    for enums_elem in root.iterfind('enums'):
        if enums_elem.attrib.get('type') == 'constants':
            for enum_elem in enums_elem.iterfind('enum'):
                name = enum_elem.attrib['name']
                if name in seen:
                    continue
                seen.add(name)
                if 'alias' in enum_elem.attrib:
                    consts.append((name, enum_elem.attrib['alias']))
                else:
                    consts.append((name, enum_elem.attrib['value']))
    return consts


def parse_nv_linear_color_attachment_defs(vk_xml: Path, vkxml_mod) -> tuple[str, int, str]:
    tree = ET.parse(vk_xml)
    root = tree.getroot()
    vkxml_mod.VkRegistry.filter_vulkansc(root)
    ext_name = "VK_NV_linear_color_attachment"
    stype_val = 1000430000
    feat_bit_expr = "1u64 << 38"
    for ext in root.iterfind('./extensions/extension'):
        if ext.attrib.get('name') == 'VK_NV_linear_color_attachment':
            num = int(ext.attrib['number'])
            for enum_elem in ext.findall('./require/enum'):
                nm = enum_elem.attrib['name']
                if nm == 'VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_LINEAR_COLOR_ATTACHMENT_FEATURES_NV':
                    offset = int(enum_elem.attrib['offset'])
                    stype_val = 1000000000 + (num - 1) * 1000 + offset
                elif nm == 'VK_FORMAT_FEATURE_2_LINEAR_COLOR_ATTACHMENT_BIT_NV':
                    feat_bit_expr = f"1u64 << {int(enum_elem.attrib['bitpos'])}"
                elif nm == 'VK_NV_LINEAR_COLOR_ATTACHMENT_EXTENSION_NAME':
                    ext_name = enum_elem.attrib['value'].strip('"').replace('&quot;', '')
    return ext_name, stype_val, feat_bit_expr


def translate_c_constant(raw: str, const_types: dict[str, str]) -> tuple[str, str]:
    s = raw.strip()
    if s in const_types:
        return const_types[s], s
    if s == '1000.0F':
        return 'f32', '1000.0_f32'
    if s == '(~0U)':
        return 'u32', '!0u32'
    if s == '(~1U)':
        return 'u32', '!1u32'
    if s == '(~2U)':
        return 'u32', '!2u32'
    if s == '(~0U-1)':
        return 'u32', '!0u32 - 1'
    if s == '(~0U-2)':
        return 'u32', '!0u32 - 2'
    if s == '(~0ULL)':
        return 'u64', '!0u64'
    if s.endswith(('ULL', 'ull')):
        return 'u64', f'{s[:-3]}_u64'
    if s.endswith(('U', 'u')):
        return 'u32', f'{s[:-1]}_u32'
    if s.endswith(('F', 'f')):
        return 'f32', f'{s[:-1]}_f32'
    if s.startswith('0x') or s.isdigit():
        val = int(s, 0)
        if val > 0xFFFF_FFFF:
            return 'u64', f'{s}_u64'
        return 'u32', f'{s}_u32'
    raise ValueError(f'unhandled API constant expr: {raw!r}')


def compute_vk_xml_version(reg) -> int:
    define = reg.vk_xml_version
    # Example: VK_MAKE_API_VERSION(0, 1, 4, 357)
    m = re.match(r'VK_MAKE_API_VERSION\((.+)\)$', define)
    assert m, f'unexpected vk_xml_version: {define}'
    parts = [int(x.strip()) for x in m.group(1).split(',')]
    v, maj, min_, pat = parts
    return (v << 29) | (maj << 22) | (min_ << 12) | pat


def parse_std_video_headers(vk_video_dir: Path, reg, vkxml_mod) -> tuple[list[tuple[str, str]], list]:
    """Parse vendored Khronos vk_video C headers for H.264/H.265/AV1 into VkRegistry."""
    VkType = vkxml_mod.VkType
    VkVariable = vkxml_mod.VkVariable
    VkDecl = vkxml_mod.VkDecl
    VkEnums = vkxml_mod.VkEnums

    consts: list[tuple[str, str]] = []
    seen_consts: set[str] = set()
    std_types = []

    def strip_comments(src: str) -> str:
        src = re.sub(r'/\*.*?\*/', '', src, flags=re.S)
        src = re.sub(r'//[^\n]*', '', src)
        return src

    for prim in ('int8_t', 'int16_t', 'uint8_t', 'uint16_t', 'uint32_t', 'int32_t', 'uint64_t', 'int64_t'):
        pty = VkType._get_type(prim, reg.type_table)
        if not pty.name:
            pty.init(prim, VkType.DEFAULT)
            pty.base = pty

    for hdr in STD_VIDEO_HEADERS:
        raw = strip_comments((vk_video_dir / hdr).read_text(encoding='utf-8'))

        # Numeric #define STD_VIDEO_* constants (used as static array dimensions)
        for m in re.finditer(r'^\s*#define\s+(STD_VIDEO_[A-Z0-9_]+)\s+((?:0x[0-9A-Fa-f]+|\d+)[Uu]?)\s*$', raw, re.M):
            name, val = m.group(1), m.group(2)
            if name not in seen_consts:
                seen_consts.add(name)
                consts.append((name, val))

        # typedef enum StdVideo... { ... } StdVideo...;
        for m in re.finditer(r'typedef\s+enum\s+(StdVideo\w+)\s*\{(.*?)\}\s*\1\s*;', raw, re.S):
            ename, body = m.group(1), m.group(2)
            ty = VkType._get_type(ename, reg.type_table)
            if ty.name is None:
                ty.init(ename, VkType.ENUM)
            else:
                ty.category = VkType.ENUM
            ty.base = ty
            ty.enums = VkEnums()
            ty.requires = None
            next_val = 0
            for item in body.split(','):
                item = item.strip()
                if not item:
                    continue
                if '=' in item:
                    k, v = [p.strip() for p in item.split('=', 1)]
                    if v in ty.enums.values:
                        v = ty.enums.values[v]
                    ty.enums.values[k] = v
                    try:
                        next_val = int(v, 0) + 1
                    except ValueError:
                        pass
                else:
                    ty.enums.values[item] = str(next_val)
                    next_val += 1
            if ty not in std_types:
                std_types.append(ty)

        # typedef struct StdVideo... { ... } StdVideo...;
        for m in re.finditer(r'typedef\s+struct\s+(StdVideo\w+)\s*\{(.*?)\}\s*\1\s*;', raw, re.S):
            sname, body = m.group(1), m.group(2)
            ty = VkType._get_type(sname, reg.type_table)
            if ty.name is None:
                ty.init(sname, VkType.STRUCT)
            else:
                ty.category = VkType.STRUCT
            ty.base = ty
            ty.requires = None
            decls = [line.strip() for line in body.split(';') if line.strip()]
            if all(':' in d for d in decls):
                # Pure uint32_t bitfield flags struct (all StdVideo*Flags are 4 bytes).
                ty.attrs['bitfield_u32'] = True
                bf_var = VkVariable(VkType._get_type('uint32_t', reg.type_table), '_bitfield_0', {})
                ty.variables = [bf_var]
                ty.c_variables = [bf_var]
            else:
                members = []
                for d in decls:
                    decl = VkDecl.from_c(' '.join(d.split()))
                    mty = VkType._get_type(decl, reg.type_table)
                    attrs = {}
                    if mty.is_pointer():
                        attrs['optional'] = ['true']
                        len_fld = STD_VIDEO_PTR_LEN.get((sname, decl.name))
                        if len_fld:
                            attrs['len_exprs'] = [len_fld]
                            attrs['len_names'] = [len_fld]
                    members.append(VkVariable(mty, decl.name, attrs))
                ty.c_variables = list(members)
                ty.variables = VkType._sort_struct_members(members)
            if ty not in std_types:
                std_types.append(ty)

    return consts, std_types


class VenusGen:
    PRIMITIVE_TYPES = {
        'float': ('f32', 'f32', 4),
        'double': ('f64', 'f64', 8),
        'uint8_t': ('u8', 'u8', 1),
        'int8_t': ('i8', 'i8', 1),
        'uint16_t': ('u16', 'u16', 2),
        'int16_t': ('i16', 'i16', 2),
        'uint32_t': ('u32', 'u32', 4),
        'uint64_t': ('u64', 'u64', 8),
        'int32_t': ('i32', 'i32', 4),
        'int64_t': ('i64', 'i64', 8),
    }

    C_TO_RS_PRIM = {
        'void': 'core::ffi::c_void',
        'char': 'libc::c_char',
        'int': 'libc::c_int',
        'float': 'f32',
        'double': 'f64',
        'uint8_t': 'u8',
        'uint16_t': 'u16',
        'uint32_t': 'u32',
        'uint64_t': 'u64',
        'int8_t': 'i8',
        'int16_t': 'i16',
        'int32_t': 'i32',
        'int64_t': 'i64',
        'size_t': 'usize',
    }

    def __init__(self, vkxml_mod, xml_dir: Path):
        self.vkxml = vkxml_mod
        self.xml_dir = xml_dir
        self.reg = vkxml_mod.VkRegistry.parse(
            xml_dir / 'vk.xml',
            [
                xml_dir / 'VK_EXT_command_serialization.xml',
                xml_dir / 'VK_MESA_venus_protocol.xml',
            ],
        )
        self.api_constants = parse_api_constants(xml_dir / 'vk.xml', vkxml_mod)
        std_consts, self.std_video_types = parse_std_video_headers(
            xml_dir.parent / 'include' / 'vk_video',
            self.reg,
            vkxml_mod,
        )
        self.api_constants.extend(std_consts)
        self.nv_linear_defs = parse_nv_linear_color_attachment_defs(xml_dir / 'vk.xml', vkxml_mod)

        self._fixup_registry()
        self.supported_types = self._init_supported_types()
        self.extensions = sorted(
            [e for e in self.reg.extensions if e.name in VK_XML_EXTENSION_LIST],
            key=lambda e: e.name,
        )
        self.max_ext_number = max(e.number for e in self.extensions)

        self.global_cmds, self.instance_cmds, self.phys_cmds, self.device_cmds = self._collect_proc_tables()
        self.sys_types = self._collect_sys_types()

    @staticmethod
    def support_type_depends(deps: str) -> bool:
        if '+' not in deps and ',' not in deps:
            return deps in VK_XML_EXTENSION_LIST
        for or_dep in deps_split(deps, ','):
            if '+' not in or_dep and or_dep in VK_XML_EXTENSION_LIST:
                return True
            ok = True
            for and_dep in deps_split(or_dep, '+'):
                and_dep = and_dep.removeprefix('(').removesuffix(')')
                if not VenusGen.support_type_depends(and_dep):
                    ok = False
                    break
            if ok:
                return True
        return False

    def _fixup_registry(self):
        VkType = self.vkxml.VkType
        for ty in self.reg.type_table.values():
            if ty.category == VkType.COMMAND:
                ty.attrs['c_type'] = 'VK_COMMAND_TYPE_' + ty.name + '_EXT'
                if ty.ret:
                    ty.ret.attrs['var_out'] = True
                for var in ty.variables:
                    if var.ty.is_pointer() and not var.ty.is_const_pointer():
                        var.attrs['var_out'] = True
                    else:
                        var.attrs['var_in'] = True
                for var in ty.variables:
                    for name in var.attrs.get('len_names', []):
                        v = ty.find_variables(name)
                        if v:
                            v = v[0]
                        if v and 'var_out' in v.attrs:
                            v.attrs['var_in'] = var
                            v.attrs['var_out'] = var
                if ty.name == 'vkRegisterCustomBorderColorEXT':
                    for var in ty.variables:
                        if var.name == 'pIndex':
                            var.attrs['var_in'] = True
            elif ty.category == VkType.HANDLE:
                objtype = 'VK_OBJECT_TYPE_' + self.reg.upper_name(ty.name[2:])
                ty.attrs['c_objtype'] = objtype
            self._set_type_needs(ty)

    def _set_type_needs(self, ty):
        for var in ty.variables:
            if 'var_in' in var.attrs:
                var.ty.set_attribute('need_decode', True)
            if 'var_out' in var.attrs:
                var.ty.set_attribute('need_partial', True)
                var.ty.set_attribute('need_encode', True)
                # Direct writes to the reply need a fixed offset. With optional
                # codec feedback before pData, stage the parameter blob in the
                # decoder pool and copy it after serializing the feedback chain.
                if var.is_blob() and ty.name != 'vkGetEncodedVideoSessionParametersKHR':
                    ty.set_attribute('need_blob_encode', True)
            key = (ty.name, var.name)
            if key in IGNORABLE_LIST:
                var.attrs['condition'] = IGNORABLE_LIST[key]
        if ty.ret:
            ty.ret.ty.set_attribute('need_encode', True)

    def _init_supported_types(self):
        VkType = self.vkxml.VkType
        types = []
        for feat in self.reg.features:
            types.extend(feat.types)
        for ext in self.reg.extensions:
            if ext.name not in VK_XML_EXTENSION_LIST:
                continue
            types.extend(ext.types)
            for key, opt_tys in ext.optional_types.items():
                if self.support_type_depends(key):
                    types.extend(opt_tys)
        with_deps = set()
        for ty in types:
            if ty not in with_deps:
                with_deps.update(ty.get_dependencies())
        for ty in with_deps:
            ty.p_next = [t for t in ty.p_next if t in with_deps]
        supported = {cat: [] for cat in range(VkType.CATEGORY_COUNT)}
        for ty in self.reg.type_table.values():
            if ty not in with_deps:
                continue
            if ty not in supported[ty.category]:
                supported[ty.category].append(ty)
        return supported

    def is_serializable(self, var_or_ty) -> bool:
        VkType = self.vkxml.VkType
        VkVariable = self.vkxml.VkVariable
        if isinstance(var_or_ty, VkType):
            return self.is_serializable(VkVariable(var_or_ty))
        var = var_or_ty
        ty = var.ty.base
        if ty.category == VkType.BASETYPE:
            if not ty.typedef:
                return False
            ty = ty.typedef
        if ty.category in (VkType.INCLUDE, VkType.DEFINE, VkType.FUNCPOINTER):
            return False
        if ty.category == VkType.DEFAULT:
            if ty.name in self.PRIMITIVE_TYPES or ty.name in ('char', 'size_t'):
                return True
            if ty.name == 'void':
                return var.is_blob()
            return False
        if ty.category in (VkType.HANDLE, VkType.ENUM, VkType.BITMASK):
            return True
        if ty.category == VkType.UNION:
            return ty.is_valid_union() or ty.name in UNION_DEFAULT_TAGS
        if ty.category == VkType.STRUCT:
            if ty.name in ('VkBaseInStructure', 'VkBaseOutStructure'):
                return False
        elif ty.category == VkType.COMMAND:
            if ty.name in COMMAND_BLOCK_LIST:
                return False
            if ty.ret and not self.is_serializable(ty.ret):
                return False
        for m in ty.variables:
            if m.maybe_null() or m.is_p_next():
                continue
            if not self.is_serializable(m):
                return False
        return True

    def get_chain(self, ty):
        types, skipped = [], []
        for nt in ty.p_next:
            if self.is_serializable(nt):
                types.append(nt)
            else:
                skipped.append(nt)
        return types, skipped

    def _collect_proc_tables(self):
        VkType = self.vkxml.VkType
        global_cmds, inst_cmds, phys_cmds, dev_cmds = [], [], [], []
        seen_names = set()
        for cmd in self.supported_types[VkType.COMMAND]:
            if cmd.name == 'vkGetInstanceProcAddr' or cmd.is_private or not cmd.variables:
                continue
            seen_names.add(cmd.name)
            feat, exts = self._cmd_feat_exts(cmd)
            entry = (cmd, feat, exts)
            h = cmd.variables[0].ty
            if h.category != VkType.HANDLE:
                global_cmds.append(entry)
            elif h.name == 'VkInstance':
                inst_cmds.append(entry)
            elif h.name == 'VkPhysicalDevice' or cmd.name == 'vkGetDeviceProcAddr':
                phys_cmds.append(entry)
            else:
                dev_cmds.append(entry)
        for extra_name in HOST_EXTRA_DEVICE_PROCS:
            if extra_name not in seen_names:
                cmd = self.reg.type_table[extra_name]
                feat, exts = self._cmd_feat_exts(cmd)
                dev_cmds.append((cmd, feat, exts))
        return (
            sorted(global_cmds, key=lambda e: e[0].name),
            sorted(inst_cmds, key=lambda e: e[0].name),
            sorted(phys_cmds, key=lambda e: e[0].name),
            sorted(dev_cmds, key=lambda e: e[0].name),
        )

    def _cmd_feat_exts(self, cmd):
        cmd_feat = None
        cmd_exts = []
        for feat in self.reg.features:
            if cmd in feat.types:
                cmd_feat = feat
                break
        for ext in self.reg.extensions:
            if ext.name in VK_XML_EXTENSION_LIST:
                if cmd in ext.types:
                    cmd_exts.append(ext)
                    continue
                for key, opt_tys in ext.optional_types.items():
                    if cmd in opt_tys and self.support_type_depends(key):
                        cmd_exts.append(ext)
        return cmd_feat, cmd_exts

    def _collect_sys_types(self):
        VkType = self.vkxml.VkType
        seeds = []
        for cat in (VkType.DEFAULT, VkType.BASETYPE, VkType.HANDLE, VkType.ENUM, VkType.BITMASK, VkType.STRUCT, VkType.UNION, VkType.COMMAND):
            seeds.extend(self.supported_types[cat])
        for name in HOST_EXTRA_TYPES + HOST_EXTRA_DEVICE_PROCS:
            if name in self.reg.type_table:
                seeds.append(self.reg.type_table[name])
        closed = set()

        def visit(ty):
            b = ty.base
            if b in closed or b.category in (VkType.INCLUDE, VkType.DEFINE, VkType.DEFAULT, VkType.FUNCPOINTER):
                return
            closed.add(b)
            if b.typedef:
                visit(b.typedef)
            if b.requires:
                visit(b.requires)
            if b.category == VkType.COMMAND:
                if b.ret:
                    visit(b.ret.ty)
                for v in b.variables:
                    visit(v.ty)
            elif b.category in (VkType.STRUCT, VkType.UNION):
                for v in b.variables:
                    visit(v.ty)

        for s in seeds:
            visit(s)

        ordered = []
        seen_ids = set()
        for ty in self.reg.type_table.values():
            if ty.base == ty and ty in closed and ty.name not in seen_ids:
                seen_ids.add(ty.name)
                ordered.append(ty)
        return ordered

    def dim_to_rust_usize(self, dim: str) -> str:
        dim = dim.strip()
        if '][' in dim:
            parts = [self.dim_to_rust_usize(p) for p in dim.split('][')]
            return f'({" * ".join(parts)})'
        if dim.isdigit():
            return dim
        if '*' in dim:
            parts = [self.dim_to_rust_usize(p) for p in dim.split('*')]
            return f'({" * ".join(parts)})'
        return f'({dim} as usize)'

    def _wire_struct_union_types(self):
        VkType = self.vkxml.VkType
        reached = set()

        def walk(ty):
            b = ty.base
            if b.category not in (VkType.COMMAND, VkType.STRUCT, VkType.UNION):
                return
            if b in reached:
                return
            reached.add(b)
            if self.is_serializable(b):
                deps = [v.ty.base for v in b.variables] + b.p_next
                if b.ret:
                    deps.append(b.ret.ty.base)
                for d in deps:
                    walk(d)

        for cmd in self.supported_types[VkType.COMMAND]:
            walk(cmd)
        return [
            ty for ty in (self.supported_types[VkType.STRUCT] + self.supported_types[VkType.UNION])
            if ty in reached and self.is_serializable(ty)
        ]

    def rust_type(self, ty) -> str:
        VkType = self.vkxml.VkType
        b = ty.base
        if b.category == VkType.DEFAULT:
            base = self.C_TO_RS_PRIM[b.name]
        elif b.category == VkType.FUNCPOINTER:
            base = '*const core::ffi::c_void'
        else:
            base = b.name

        res = base
        if ty.decor and ty.decor.ref_quals:
            for qual in ty.decor.ref_quals:
                prefix = '*const ' if 'const' in qual else '*mut '
                res = prefix + res
        if ty.decor and ty.decor.dim:
            dims = [self.dim_to_rust_usize(d) for d in ty.decor.dim.split('][')]
            for d in reversed(dims):
                res = f'[{res}; {d}]'
        return res

    def rust_param_type(self, ty) -> str:
        """C ABI parameter type (ISO C 6.7.6.3p7): decay outermost array T[N] -> *const/*mut T."""
        if not (ty.decor and ty.decor.dim):
            return self.rust_type(ty)
        VkType = self.vkxml.VkType
        b = ty.base
        if b.category == VkType.DEFAULT:
            res = self.C_TO_RS_PRIM[b.name]
        elif b.category == VkType.FUNCPOINTER:
            res = '*const core::ffi::c_void'
        else:
            res = b.name
        if ty.decor.ref_quals:
            for qual in ty.decor.ref_quals:
                prefix = '*const ' if 'const' in qual else '*mut '
                res = prefix + res
        dims = [self.dim_to_rust_usize(d) for d in ty.decor.dim.split('][')]
        for d in reversed(dims[1:]):
            res = f'[{res}; {d}]'
        is_const = bool(ty.decor.qual and 'const' in ty.decor.qual)
        return ('*const ' if is_const else '*mut ') + res

    def rust_deref_type(self, ty, strip_levels: int) -> str:
        VkType = self.vkxml.VkType
        b = ty.base
        if b.category == VkType.DEFAULT:
            res = self.C_TO_RS_PRIM[b.name]
        elif b.category == VkType.FUNCPOINTER:
            res = '*const core::ffi::c_void'
        else:
            res = b.name
        quals = list(ty.decor.ref_quals) if (ty.decor and ty.decor.ref_quals) else []
        assert strip_levels <= len(quals), f'cannot strip {strip_levels} from {ty.name}'
        for qual in quals[:len(quals) - strip_levels]:
            res = ('*const ' if 'const' in qual else '*mut ') + res
        return res

    def _resolved_enum_literal(self, ty, raw_val: str) -> tuple[str, bool]:
        """Returns (rust_expr, needs_cast) for an enum enumerator."""
        bitwidth = ty.enums.bitwidth
        s = raw_val.strip()
        if bitwidth == 64:
            return s, False
        if s.startswith('-'):
            return s, False
        val = int(s, 0)
        if val > 0x7FFF_FFFF:
            return f'({s}_u32 as i32)', False
        return s, False

    def emit_vk_sys(self) -> str:
        VkType = self.vkxml.VkType
        lines = [
            '// Generated by gen_venus.py — do not edit manually.',
            '#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code, unused_imports, unused_unsafe, unused_parens, clippy::all)]',
            '',
            'use core::ffi::{c_char, c_int, c_void};',
            '',
            'const _: () = assert!(core::mem::size_of::<usize>() == 8, "64-bit host required");',
            '',
            'pub const VK_NULL_U64: u64 = 0;',
            '',
            '#[inline] pub const fn VK_MAKE_API_VERSION(variant: u32, major: u32, minor: u32, patch: u32) -> u32 {',
            '    (variant << 29) | (major << 22) | (minor << 12) | patch',
            '}',
            '#[inline] pub const fn VK_API_VERSION_VARIANT(version: u32) -> u32 { version >> 29 }',
            '#[inline] pub const fn VK_API_VERSION_MAJOR(version: u32) -> u32 { (version >> 22) & 0x7fu32 }',
            '#[inline] pub const fn VK_API_VERSION_MINOR(version: u32) -> u32 { (version >> 12) & 0x3ffu32 }',
            '#[inline] pub const fn VK_API_VERSION_PATCH(version: u32) -> u32 { version & 0xfffu32 }',
            'pub const VK_API_VERSION_1_0: u32 = VK_MAKE_API_VERSION(0, 1, 0, 0);',
            'pub const VK_API_VERSION_1_1: u32 = VK_MAKE_API_VERSION(0, 1, 1, 0);',
            'pub const VK_API_VERSION_1_2: u32 = VK_MAKE_API_VERSION(0, 1, 2, 0);',
            'pub const VK_API_VERSION_1_3: u32 = VK_MAKE_API_VERSION(0, 1, 3, 0);',
            'pub const VK_API_VERSION_1_4: u32 = VK_MAKE_API_VERSION(0, 1, 4, 0);',
            '',
        ]

        # API Constants
        const_types: dict[str, str] = {}
        for name, val in self.api_constants:
            rust_ty, expr = translate_c_constant(val, const_types)
            const_types[name] = rust_ty
            lines.append(f'pub const {name}: {rust_ty} = {expr};')
        lines.append('')

        # Basetypes, Handles, Bitmasks
        for ty in self.sys_types:
            if ty.category == VkType.BASETYPE:
                if ty.typedef:
                    rhs = self.rust_type(ty.typedef)
                else:
                    rhs = '*mut c_void'
                lines.append(f'pub type {ty.name} = {rhs};')
                for al in ty.aliases:
                    lines.append(f'pub type {al} = {ty.name};')
            elif ty.category == VkType.HANDLE:
                rhs = '*mut c_void' if ty.dispatchable else 'u64'
                lines.append(f'pub type {ty.name} = {rhs};')
                for al in ty.aliases:
                    lines.append(f'pub type {al} = {ty.name};')
            elif ty.category == VkType.BITMASK:
                rhs = ty.typedef.name if ty.typedef else 'VkFlags'
                lines.append(f'pub type {ty.name} = {rhs};')
                for al in ty.aliases:
                    lines.append(f'pub type {al} = {ty.name};')
        lines.append('')

        # Enums
        emitted_const_names = set(const_types.keys())
        for ty in self.sys_types:
            if ty.category != VkType.ENUM:
                continue
            rty = 'u64' if ty.enums.bitwidth == 64 else 'i32'
            lines.append(f'pub type {ty.name} = {rty};')
            for al in ty.aliases:
                lines.append(f'pub type {al} = {ty.name};')
            for k, v in ty.enums.values.items():
                if k in emitted_const_names:
                    continue
                emitted_const_names.add(k)
                expr, _ = self._resolved_enum_literal(ty, v)
                lines.append(f'pub const {k}: {ty.name} = {expr};')
        lines.append('')

        # Extra NV linear color attachment constants if not already emitted
        nv_ext_name, nv_stype, nv_feat_bit = self.nv_linear_defs
        lines.append(f'pub const VK_NV_LINEAR_COLOR_ATTACHMENT_EXTENSION_NAME: &core::ffi::CStr = c"{nv_ext_name}";')
        if 'VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_LINEAR_COLOR_ATTACHMENT_FEATURES_NV' not in emitted_const_names:
            lines.append(f'pub const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_LINEAR_COLOR_ATTACHMENT_FEATURES_NV: VkStructureType = {nv_stype};')
        if 'VK_FORMAT_FEATURE_2_LINEAR_COLOR_ATTACHMENT_BIT_NV' not in emitted_const_names:
            lines.append(f'pub const VK_FORMAT_FEATURE_2_LINEAR_COLOR_ATTACHMENT_BIT_NV: VkFormatFeatureFlagBits2 = {nv_feat_bit};')
        lines.append('')

        # Non-dispatchable helper bases
        lines.append('#[repr(C)]')
        lines.append('#[derive(Copy, Clone)]')
        lines.append('pub struct VkBaseInStructure {')
        lines.append('    pub sType: VkStructureType,')
        lines.append('    pub pNext: *const VkBaseInStructure,')
        lines.append('}')
        lines.append('impl Default for VkBaseInStructure { fn default() -> Self { unsafe { core::mem::zeroed() } } }')
        lines.append('#[repr(C)]')
        lines.append('#[derive(Copy, Clone)]')
        lines.append('pub struct VkBaseOutStructure {')
        lines.append('    pub sType: VkStructureType,')
        lines.append('    pub pNext: *mut VkBaseOutStructure,')
        lines.append('}')
        lines.append('impl Default for VkBaseOutStructure { fn default() -> Self { unsafe { core::mem::zeroed() } } }')
        lines.append('')

        # Structs & Unions (in exact C ABI field order: c_variables!)
        for ty in self.sys_types:
            if ty.category not in (VkType.STRUCT, VkType.UNION):
                continue
            if ty.name in ('VkBaseInStructure', 'VkBaseOutStructure'):
                continue
            c_vars = getattr(ty, 'c_variables', ty.variables)
            kw = 'union' if ty.category == VkType.UNION else 'struct'
            lines.append('#[repr(C)]')
            lines.append('#[derive(Copy, Clone)]')
            lines.append(f'pub {kw} {ty.name} {{')
            i = 0
            bf_idx = 0
            while i < len(c_vars):
                v = c_vars[i]
                if v.ty.decor and v.ty.decor.bit_size:
                    bits = 0
                    while i < len(c_vars) and c_vars[i].ty.decor and c_vars[i].ty.decor.bit_size:
                        b = int(c_vars[i].ty.decor.bit_size)
                        if bits + b > 32:
                            break
                        bits += b
                        i += 1
                    lines.append(f'    pub _bitfield_{bf_idx}: u32,')
                    bf_idx += 1
                    continue
                rty = self.rust_type(v.ty)
                lines.append(f'    pub {rs_ident(v.name)}: {rty},')
                i += 1
            lines.append('}')
            lines.append(f'impl Default for {ty.name} {{')
            lines.append('    fn default() -> Self { unsafe { core::mem::zeroed() } }')
            lines.append('}')
            for al in ty.aliases:
                lines.append(f'pub type {al} = {ty.name};')
        lines.append('')

        # PFN types and proc tables
        all_proc_cmds = []
        seen_pfns = set()
        for cmd, _, _ in self.global_cmds + self.instance_cmds + self.phys_cmds + self.device_cmds:
            if cmd.name in seen_pfns:
                continue
            seen_pfns.add(cmd.name)
            all_proc_cmds.append(cmd)
        for cmd in all_proc_cmds:
            params = ', '.join(f'{rs_ident(v.name)}: {self.rust_param_type(v.ty)}' for v in cmd.variables)
            ret = f' -> {self.rust_type(cmd.ret.ty)}' if cmd.ret else ''
            lines.append(f'pub type PFN_{cmd.name} = Option<unsafe extern "C" fn({params}){ret}>;')
        lines.append('pub type PFN_vkGetInstanceProcAddr = Option<unsafe extern "C" fn(instance: VkInstance, pName: *const c_char) -> *const c_void>;')
        lines.append('')

        def emit_proc_table(struct_name: str, entries):
            lines.append('#[derive(Copy, Clone, Default)]')
            lines.append(f'pub struct {struct_name} {{')
            for cmd, _, _ in entries:
                lines.append(f'    pub {cmd.name[2:]}: PFN_{cmd.name},')
            lines.append('}')
            lines.append('')

        emit_proc_table('GlobalProcTable', self.global_cmds)
        emit_proc_table('InstanceProcTable', self.instance_cmds)
        emit_proc_table('PhysicalDeviceProcTable', self.phys_cmds)
        emit_proc_table('DeviceProcTable', self.device_cmds)

        # Loaders
        lines.append('pub unsafe fn init_global_proc_table(gipa: PFN_vkGetInstanceProcAddr) -> GlobalProcTable {')
        lines.append('    let mut t = GlobalProcTable::default();')
        lines.append('    if let Some(f) = gipa {')
        for cmd, _, _ in self.global_cmds:
            cname = f'c"{cmd.name}"'
            lines.append(f'        t.{cmd.name[2:]} = unsafe {{ core::mem::transmute(f(core::ptr::null_mut(), {cname}.as_ptr())) }};')
        lines.append('    }')
        lines.append('    t')
        lines.append('}')
        lines.append('')

        def emit_inst_like_loader(fn_name: str, handle_ty: str, table_ty: str, entries):
            lines.append(f'pub unsafe fn {fn_name}(handle: {handle_ty}, gipa: PFN_vkGetInstanceProcAddr) -> {table_ty} {{')
            lines.append(f'    let mut t = {table_ty}::default();')
            lines.append('    if let Some(f) = gipa {')
            for cmd, _, _ in entries:
                cname = f'c"{cmd.name}"'
                lines.append(f'        t.{cmd.name[2:]} = unsafe {{ core::mem::transmute(f(handle, {cname}.as_ptr())) }};')
                for alias in cmd.aliases:
                    acname = f'c"{alias}"'
                    lines.append(f'        if t.{cmd.name[2:]}.is_none() {{ t.{cmd.name[2:]} = unsafe {{ core::mem::transmute(f(handle, {acname}.as_ptr())) }}; }}')
            lines.append('    }')
            lines.append('    t')
            lines.append('}')
            lines.append('')

        emit_inst_like_loader('init_instance_proc_table', 'VkInstance', 'InstanceProcTable', self.instance_cmds)
        emit_inst_like_loader('init_physical_device_proc_table', 'VkInstance', 'PhysicalDeviceProcTable', self.phys_cmds)

        lines.append('pub unsafe fn init_device_proc_table(')
        lines.append('    dev: VkDevice,')
        lines.append('    gdpa: PFN_vkGetDeviceProcAddr,')
        lines.append('    api_version: u32,')
        lines.append('    ext_table: &super::info::ExtensionTable,')
        lines.append(') -> DeviceProcTable {')
        lines.append('    let mut t = DeviceProcTable::default();')
        lines.append('    let Some(f) = gdpa else { return t; };')
        for cmd, feat, exts in self.device_cmds:
            field = cmd.name[2:]
            if (feat and feat.number == '1.0') or (feat is None and not exts):
                lines.append(f'    t.{field} = unsafe {{ core::mem::transmute(f(dev, c"{cmd.name}".as_ptr())) }};')
            else:
                lines.append(f'    t.{field} = {{')
                conds = []
                if feat:
                    maj, min_ = feat.number.split('.')
                    conds.append((f'api_version >= VK_MAKE_API_VERSION(0, {maj}, {min_}, 0)', f'c"{cmd.name}".as_ptr()'))
                for ext in exts:
                    idx = self._ext_index(ext.name)
                    cname = cmd.ext_aliases[ext.name]
                    conds.append((f'ext_table.enabled[{idx}]', f'c"{cname}".as_ptr()'))
                lines.append('        let mut p = None;')
                for cond_expr, cstr in conds:
                    lines.append(f'        if p.is_none() && {cond_expr} {{ p = unsafe {{ core::mem::transmute(f(dev, {cstr})) }}; }}')
                lines.append('        p')
                lines.append('    };')
        lines.append('    t')
        lines.append('}')
        lines.append('')
        return '\n'.join(lines)

    def _ext_index(self, name: str) -> int:
        for i, e in enumerate(self.extensions):
            if e.name == name:
                return i
        raise KeyError(name)

    def emit_info(self) -> str:
        vk_xml_ver = compute_vk_xml_version(self.reg)
        nv_ext_name, _, _ = self.nv_linear_defs
        lines = [
            '// Generated by gen_venus.py — do not edit manually.',
            '#![allow(non_snake_case, non_upper_case_globals, dead_code)]',
            '',
            'use core::ffi::CStr;',
            '',
            f'pub const VN_WIRE_FORMAT_VERSION: u32 = {VN_WIRE_FORMAT_VERSION};',
            f'pub const VN_VK_XML_VERSION: u32 = {vk_xml_ver:#010x};',
            f'pub const VN_INFO_EXTENSION_MAX_NUMBER: u32 = {self.max_ext_number};',
            '',
            '#[derive(Copy, Clone, Debug)]',
            'pub struct ExtensionInfo {',
            '    pub name: &\'static str,',
            '    pub number: u32,',
            '    pub spec_version: u32,',
            '}',
            '',
            f'pub static VN_INFO_EXTENSIONS: [ExtensionInfo; {len(self.extensions)}] = [',
        ]
        for ext in self.extensions:
            lines.append(f'    ExtensionInfo {{ name: "{ext.name}", number: {ext.number}, spec_version: {ext.version} }},')
        lines.append('];')
        lines.append('')
        lines.append(f'pub static VKR_SUPPORTED_EXTENSIONS: [bool; {len(self.extensions)}] = [')
        for ext in self.extensions:
            enabled = 'false' if ext.name in VKR_DISABLED_EXTENSIONS else 'true'
            lines.append(f'    {enabled}, // {ext.name}')
        lines.append('];')
        lines.append('')
        lines.append(f'#[derive(Clone)]')
        lines.append('pub struct ExtensionTable {')
        lines.append(f'    pub enabled: [bool; {len(self.extensions)}],')
        lines.append('}')
        lines.append('')
        lines.append('impl Default for ExtensionTable {')
        lines.append('    fn default() -> Self {')
        lines.append(f'        Self {{ enabled: [false; {len(self.extensions)}] }}')
        lines.append('    }')
        lines.append('}')
        lines.append('')
        lines.append('impl ExtensionTable {')
        lines.append('    pub fn from_cstrs(exts: &[*const core::ffi::c_char]) -> Self {')
        lines.append('        let mut t = Self::default();')
        lines.append('        for &p in exts {')
        lines.append('            if p.is_null() { continue; }')
        lines.append('            if let Ok(name) = unsafe { CStr::from_ptr(p) }.to_str() {')
        lines.append('                if let Some(idx) = vn_info_extension_index(name) {')
        lines.append('                    t.enabled[idx] = true;')
        lines.append('                }')
        lines.append('            }')
        lines.append('        }')
        lines.append('        t')
        lines.append('    }')
        lines.append('}')
        lines.append('')
        lines.append('pub fn vn_info_extension_index(name: &str) -> Option<usize> {')
        lines.append('    VN_INFO_EXTENSIONS.binary_search_by(|e| e.name.cmp(name)).ok()')
        lines.append('}')
        lines.append('')
        lines.append('pub fn vkr_extension_get_spec_version(name: &str) -> u32 {')
        lines.append('    match vn_info_extension_index(name) {')
        lines.append('        Some(idx) if VKR_SUPPORTED_EXTENSIONS[idx] => VN_INFO_EXTENSIONS[idx].spec_version,')
        lines.append('        _ => 0,')
        lines.append('    }')
        lines.append('}')
        lines.append('')
        lines.append('pub fn vn_info_extension_mask_init(out_mask: &mut [u32]) {')
        lines.append('    for ext in &VN_INFO_EXTENSIONS {')
        lines.append('        let word = (ext.number / 32) as usize;')
        lines.append('        if word < out_mask.len() {')
        lines.append('            out_mask[word] |= 1u32 << (ext.number % 32);')
        lines.append('        }')
        lines.append('    }')
        lines.append('}')
        lines.append('')
        lines.append('pub fn is_vvv_video_extension(name: &str) -> bool {')
        lines.append('    matches!(')
        lines.append('        name,')
        vvv_video_pats = ' | '.join(f'"{e}"' for e in sorted(VVV_VIDEO_EXTENSIONS))
        lines.append(f'        {vvv_video_pats}')
        lines.append('    )')
        lines.append('}')
        lines.append('')
        return '\n'.join(lines)

    # ------------------------------------------------------------------
    # Wire code generation helpers (mirrors vn_protocol.py VariableInfo)
    # ------------------------------------------------------------------

    def _get_variable_validity(self, ty, var, initialized: bool) -> int:
        VkType = self.vkxml.VkType
        if initialized:
            return 0  # VALID
        for other in ty.variables:
            if var == other:
                continue
            if 'wa_require_static_len' not in other.attrs:
                for name in other.attrs.get('len_names', []):
                    if var in ty.find_variables(name):
                        return 0  # VALID
        if var.ty.base.category in (VkType.HANDLE, VkType.STRUCT):
            return 2  # PARTIAL
        return 1  # INVALID

    def _rust_expr(self, parent_ty, expr: str, prefix: str) -> str:
        """Translate a C len_expr / condition expression to Rust."""
        s = expr.strip()
        if s == '2*VK_UUID_SIZE':
            return '2 * (VK_UUID_SIZE as usize)'
        if s == '(rasterizationSamples + 31) / 32':
            return f'(((*{prefix}).rasterizationSamples as usize) + 31) / 32'
        if s == '(samples + 31) / 32':
            return '(args.samples as usize + 31) / 32'
        if s == 'codeSize / 4':
            return f'((*{prefix}).codeSize as usize) / 4'
        if s == 'sharingMode == VK_SHARING_MODE_CONCURRENT':
            return f'(*{prefix}).sharingMode == VK_SHARING_MODE_CONCURRENT'
        if s == '(flags & VK_FRAMEBUFFER_CREATE_IMAGELESS_BIT) == 0':
            return f'((*{prefix}).flags & (VK_FRAMEBUFFER_CREATE_IMAGELESS_BIT as u32)) == 0'
        if '->' in s:
            root, fld = s.split('->', 1)
            rref = self._rust_val_expr(root, prefix)
            return f'(if !({rref}).is_null() {{ (*({rref})).{rs_ident(fld)} as usize }} else {{ 0 }})'
        if '[i].' in s:
            root, fld = s.split('[i].', 1)
            rref = self._rust_val_expr(root, prefix)
            return f'((*({rref}).add(i)).{rs_ident(fld)} as usize)'
        if s.isdigit():
            return s
        # Plain identifier referring to sibling field/param (deref if pointer like *pCount)
        vref = self._rust_val_expr(s, prefix)
        vars_found = parent_ty.find_variables(s)
        if vars_found and vars_found[-1].ty.is_pointer():
            return f'(if !({vref}).is_null() {{ *({vref}) as usize }} else {{ 0 }})'
        return f'({vref} as usize)'

    def _rust_val_expr(self, name: str, prefix: str) -> str:
        if prefix == 'args':
            return f'args.{rs_ident(name)}'
        return f'(*{prefix}).{rs_ident(name)}'

    def _prim_stem(self, ty_base) -> str:
        VkType = self.vkxml.VkType
        if ty_base.category == VkType.BITMASK:
            return self._prim_stem(ty_base.typedef)
        if ty_base.category == VkType.BASETYPE:
            return self._prim_stem(ty_base.typedef)
        if ty_base.category == VkType.ENUM:
            return 'u64' if ty_base.enums.bitwidth == 64 else 'i32'
        if ty_base.name == 'size_t':
            return 'u64'
        if ty_base.name in self.PRIMITIVE_TYPES:
            return self.PRIMITIVE_TYPES[ty_base.name][1]
        if ty_base.name == 'char':
            return 'char'
        return ty_base.name

    def _scalar_read_call(self, ty_base, dec_var: str = 'dec') -> str:
        stem = self._prim_stem(ty_base)
        return {
            'u8': f'{dec_var}.read_u8()',
            'i8': f'{dec_var}.read_i8()',
            'u16': f'{dec_var}.read_u16()',
            'i16': f'{dec_var}.read_i16()',
            'u32': f'{dec_var}.read_u32()',
            'i32': f'{dec_var}.read_i32()',
            'f32': f'{dec_var}.read_f32()',
            'u64': f'{dec_var}.read_u64()',
            'i64': f'{dec_var}.read_i64()',
            'f64': f'{dec_var}.read_f64()',
        }[stem]

    def _scalar_write_call(self, ty_base, val_expr: str, enc_var: str = 'enc') -> str:
        stem = self._prim_stem(ty_base)
        cast_expr = {
            'u8': f'{val_expr} as u8',
            'i8': f'{val_expr} as i8',
            'u16': f'{val_expr} as u16',
            'i16': f'{val_expr} as i16',
            'u32': f'{val_expr} as u32',
            'i32': f'{val_expr} as i32',
            'f32': f'{val_expr} as f32',
            'u64': f'{val_expr} as u64',
            'i64': f'{val_expr} as i64',
            'f64': f'{val_expr} as f64',
        }[stem]
        return f'{enc_var}.write_{stem}({cast_expr});'

    def _scalar_array_read_call(self, ty_base, dst_ptr: str, count_expr: str, dec_var: str = 'dec') -> str:
        VkType = self.vkxml.VkType
        if ty_base.name == 'size_t':
            return f'for _k in 0..({count_expr}) {{ *({dst_ptr}).add(_k) = {dec_var}.read_u64() as usize; }}'
        stem = self._prim_stem(ty_base)
        if stem == 'char':
            return f'{dec_var}.read_char_array_into({dst_ptr} as *mut c_char, {count_expr});'
        return f'{dec_var}.read_{stem}_array({dst_ptr} as *mut _, {count_expr});'

    def _scalar_array_write_call(self, ty_base, src_ptr: str, count_expr: str, enc_var: str = 'enc') -> str:
        if ty_base.name == 'size_t':
            return f'for _k in 0..({count_expr}) {{ {enc_var}.write_u64(*({src_ptr}).add(_k) as u64); }}'
        stem = self._prim_stem(ty_base)
        if stem == 'char':
            return f'{enc_var}.write_char_array({src_ptr} as *const c_char, {count_expr});'
        return f'{enc_var}.write_{stem}_array({src_ptr} as *const _, {count_expr});'

    def _emit_decode_var(
        self,
        parent_ty,
        var,
        prefix: str,
        validity: int,
        alloc_storage: bool,
        indent: str,
        blob_offset_mode: bool = False,
    ) -> list[str]:
        VkType = self.vkxml.VkType
        lines = []
        vref = self._rust_val_expr(var.name, prefix)

        # Unserializable optional/union member
        if not self.is_serializable(var):
            assert var.maybe_null() or parent_ty.name in UNION_DEFAULT_TAGS
            if var.ty.is_pointer():
                lines.append(f'{indent}if dec.read_simple_pointer() {{ dec.set_fatal(); }}')
                lines.append(f'{indent}{vref} = core::ptr::null_mut() as _;')
            else:
                lines.append(f'{indent}dec.set_fatal();')
            return lines

        # Determine loop structure like vn_protocol.py::VariableInfo
        loop_exprs = []
        if 'wa_require_static_len' not in var.attrs and 'len_exprs' in var.attrs:
            for e in var.attrs['len_exprs']:
                loop_exprs.append(('dyn', e))
        elif var.ty.is_static_array():
            loop_exprs.append(('static', var.ty.static_array_size()))

        unrolled_expr = None
        if loop_exprs and var.ty.base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM):
            unrolled_expr = loop_exprs.pop()

        # Helper emitting body once pointers/indices exist
        def emit_leaf_decode(target_ptr: str, array_count_var: str | None, pad_indent: str) -> list[str]:
            out = []
            if validity == 1:  # INVALID
                return out
            base = var.ty.base
            if unrolled_expr is not None:
                if var.is_blob():
                    out.append(f'{pad_indent}dec.read_blob_array({target_ptr} as *mut u8, {array_count_var});')
                elif base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM):
                    out.append(f'{pad_indent}{self._scalar_array_read_call(base, target_ptr, array_count_var)}')
                else:
                    raise AssertionError(f'unexpected unrolled type {base.name}')
                return out

            # Non-unrolled single element
            if base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM, VkType.BITMASK):
                if base.name == 'size_t':
                    out.append(f'{pad_indent}*({target_ptr}) = dec.read_u64() as usize;')
                else:
                    out.append(f'{pad_indent}*({target_ptr}) = {self._scalar_read_call(base)} as _;')
            elif base.category == VkType.HANDLE:
                if validity == 0:
                    if base.dispatchable:
                        out.append(f'{pad_indent}*({target_ptr}) = (dec.read_handle_lookup(lookup, {base.attrs["c_objtype"]}) as usize) as *mut c_void;')
                    else:
                        out.append(f'{pad_indent}*({target_ptr}) = dec.read_handle_lookup(lookup, {base.attrs["c_objtype"]});')
                else:
                    if base.dispatchable:
                        out.append(f'{pad_indent}*({target_ptr}) = (dec.read_u64() as usize) as *mut c_void;')
                    else:
                        out.append(f'{pad_indent}*({target_ptr}) = dec.read_u64();')
            elif base.category in (VkType.STRUCT, VkType.UNION):
                fn = f'vn_decode_{base.name}'
                if validity == 2 and base.category == VkType.STRUCT:
                    fn += '_partial'
                if alloc_storage:
                    fn += '_temp'
                out.append(f'{pad_indent}{fn}(dec, lookup, {target_ptr} as *mut {base.name});')
            else:
                raise AssertionError(f'unhandled base category {base.name}')
            return out

        # Pointer wrapping
        if var.is_dynamic_array():
            # C-string special fast path when depth==1 & unrolled null-terminated
            if len(loop_exprs) == 0 and var.has_c_string():
                assert unrolled_expr == ('dyn', 'null-terminated')
                lines.append(f'{indent}if dec.peek_array_size() != 0 {{')
                if alloc_storage:
                    lines.append(f'{indent}    {vref} = dec.read_cstr_temp();')
                else:
                    lines.append(f'{indent}    dec.set_fatal(); // unexpected inplace cstr')
                lines.append(f'{indent}}} else {{')
                lines.append(f'{indent}    dec.read_array_size_unchecked();')
                lines.append(f'{indent}    {vref} = core::ptr::null();')
                lines.append(f'{indent}}}')
                return lines

            # Outer loop / unrolled dynamic array
            if loop_exprs:
                kind0, expr0 = loop_exprs[0]
                exp0_rs = self._rust_expr(parent_ty, expr0, prefix)
            else:
                kind0, expr0 = unrolled_expr
                exp0_rs = self._rust_expr(parent_ty, expr0, prefix)

            lines.append(f'{indent}if dec.peek_array_size() != 0 {{')
            ind = indent + '    '
            if blob_offset_mode and 'var_out' in var.attrs and var.is_blob():
                lines.append(f'{ind}offset += 8;')
            if loop_exprs:
                lines.append(f'{ind}let iter_count_0 = dec.read_array_size(({exp0_rs}) as u64) as usize;')
                elem0_ty = self.rust_deref_type(var.ty, 1)
                if alloc_storage:
                    lines.append(f'{ind}let ptr_0 = dec.alloc_array::<{elem0_ty}>(iter_count_0);')
                    lines.append(f'{ind}if ptr_0.is_null() {{ return; }}')
                    lines.append(f'{ind}{vref} = ptr_0 as _;')
                else:
                    lines.append(f'{ind}let ptr_0 = {vref} as *mut {elem0_ty};')
                lines.append(f'{ind}for i in 0..iter_count_0 {{')
                ind2 = ind + '    '
                if len(loop_exprs) == 1 and unrolled_expr is None:
                    # Single level dynamic struct/handle/bitmask/ptr array
                    lines.extend(emit_leaf_decode(f'ptr_0.add(i)', None, ind2))
                elif len(loop_exprs) == 1 and unrolled_expr == ('dyn', 'null-terminated'):
                    # const char* const*
                    assert alloc_storage
                    lines.append(f'{ind2}*ptr_0.add(i) = dec.read_cstr_temp();')
                elif len(loop_exprs) == 1 and unrolled_expr is not None:
                    # 2-level scalar array like ppMaxPrimitiveCounts
                    _, uexpr = unrolled_expr
                    uexp_rs = self._rust_expr(parent_ty, uexpr, prefix)
                    elem1_ty = self.rust_deref_type(var.ty, 2)
                    lines.append(f'{ind2}let array_size_1 = dec.read_array_size(({uexp_rs}) as u64) as usize;')
                    if alloc_storage:
                        lines.append(f'{ind2}let ptr_1 = dec.alloc_array::<{elem1_ty}>(array_size_1);')
                        lines.append(f'{ind2}if ptr_1.is_null() {{ return; }}')
                        lines.append(f'{ind2}*ptr_0.add(i) = ptr_1 as _;')
                    else:
                        lines.append(f'{ind2}let ptr_1 = (*ptr_0.add(i)) as *mut {elem1_ty};')
                    lines.extend(emit_leaf_decode('ptr_1', 'array_size_1', ind2))
                elif len(loop_exprs) == 2 and unrolled_expr is None:
                    # 2-level non-scalar array like ppGeometries / ppBuildRangeInfos / ppUsageCounts
                    _, expr1 = loop_exprs[1]
                    exp1_rs = self._rust_expr(parent_ty, expr1, prefix)
                    elem1_ty = self.rust_deref_type(var.ty, 2)
                    lines.append(f'{ind2}let iter_count_1 = dec.read_array_size(({exp1_rs}) as u64) as usize;')
                    if alloc_storage:
                        lines.append(f'{ind2}let ptr_1 = dec.alloc_array::<{elem1_ty}>(iter_count_1);')
                        lines.append(f'{ind2}if ptr_1.is_null() {{ return; }}')
                        lines.append(f'{ind2}*ptr_0.add(i) = ptr_1 as _;')
                    else:
                        lines.append(f'{ind2}let ptr_1 = (*ptr_0.add(i)) as *mut {elem1_ty};')
                    lines.append(f'{ind2}for j in 0..iter_count_1 {{')
                    lines.extend(emit_leaf_decode('ptr_1.add(j)', None, ind2 + '    '))
                    lines.append(f'{ind2}}}')
                else:
                    raise AssertionError(f'unsupported nested array on {parent_ty.name}::{var.name}')
                lines.append(f'{ind}}}')
            else:
                # 1-level unrolled scalar/blob dynamic array
                lines.append(f'{ind}let array_size = dec.read_array_size(({exp0_rs}) as u64) as usize;')
                if var.is_blob():
                    if 'var_out' in var.attrs and alloc_storage and blob_offset_mode:
                        lines.append(f'{ind}let ptr_0 = match enc.as_mut() {{')
                        lines.append(f'{ind}    Some(g) => g.get_blob_storage(offset, array_size),')
                        lines.append(f'{ind}    None => {{ dec.set_fatal(); core::ptr::null_mut() }}')
                        lines.append(f'{ind}}};')
                        lines.append(f'{ind}if ptr_0.is_null() {{ return; }}')
                        lines.append(f'{ind}{vref} = ptr_0 as _;')
                        lines.append(f'{ind}offset += (array_size + 3) & !3;')
                    elif var.ty.is_const_pointer() and alloc_storage:
                        lines.append(f'{ind}let ptr_0 = dec.get_blob_storage(array_size);')
                        lines.append(f'{ind}if ptr_0.is_null() {{ return; }}')
                        lines.append(f'{ind}{vref} = ptr_0 as _;')
                        lines.append(f'{ind}dec.read_blob_array(ptr_0 as *mut u8, array_size);')
                    else:
                        if alloc_storage:
                            lines.append(f'{ind}let ptr_0 = dec.alloc_blob(array_size);')
                            lines.append(f'{ind}if ptr_0.is_null() {{ return; }}')
                            lines.append(f'{ind}{vref} = ptr_0 as _;')
                        else:
                            lines.append(f'{ind}let ptr_0 = {vref} as *mut u8;')
                        lines.extend(emit_leaf_decode('ptr_0', 'array_size', ind))
                else:
                    elem0_ty = self.rust_deref_type(var.ty, 1)
                    if alloc_storage:
                        lines.append(f'{ind}let ptr_0 = dec.alloc_array::<{elem0_ty}>(array_size);')
                        lines.append(f'{ind}if ptr_0.is_null() {{ return; }}')
                        lines.append(f'{ind}{vref} = ptr_0 as _;')
                    else:
                        lines.append(f'{ind}let ptr_0 = {vref} as *mut {elem0_ty};')
                    lines.extend(emit_leaf_decode('ptr_0', 'array_size', ind))
            lines.append(f'{indent}}} else {{')
            # Null array branch
            no_dyn_size = var.has_c_string() and not loop_exprs
            if not var.is_optional() and var.can_validate() and not no_dyn_size:
                lines.append(f'{ind}dec.read_array_size(({exp0_rs}) as u64);')
            else:
                lines.append(f'{ind}dec.read_array_size_unchecked();')
            lines.append(f'{ind}{vref} = core::ptr::null_mut() as _;')
            lines.append(f'{indent}}}')
            return lines

        if var.ty.is_pointer():
            assert not loop_exprs and unrolled_expr is None
            elem0_ty = self.rust_deref_type(var.ty, 1)
            lines.append(f'{indent}if dec.read_simple_pointer() {{')
            ind = indent + '    '
            if blob_offset_mode and 'var_out' in var.attrs:
                lines.append(f'{ind}offset += 8;')
            if alloc_storage:
                lines.append(f'{ind}let ptr_0 = dec.alloc::<{elem0_ty}>();')
                lines.append(f'{ind}if ptr_0.is_null() {{ return; }}')
                lines.append(f'{ind}{vref} = ptr_0 as _;')
            else:
                lines.append(f'{ind}let ptr_0 = {vref} as *mut {elem0_ty};')
            lines.extend(emit_leaf_decode('ptr_0', None, ind))
            if blob_offset_mode and 'var_out' in var.attrs:
                # Preceding var_out param size before blob
                if var.ty.base.name == 'size_t':
                    lines.append(f'{ind}offset += 8;')
                elif var.ty.base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM):
                    _, _, sz = self.PRIMITIVE_TYPES.get(var.ty.base.name, (None, None, 4))
                    lines.append(f'{ind}offset += {max(4, sz)};')
            lines.append(f'{indent}}} else {{')
            lines.append(f'{ind}{vref} = core::ptr::null_mut() as _;')
            if not var.is_optional() and var.can_validate():
                lines.append(f'{ind}dec.set_fatal();')
            lines.append(f'{indent}}}')
            return lines

        # Static array (non-pointer)
        if loop_exprs or unrolled_expr is not None:
            if validity == 1:
                lines.append(f'{indent}// skip partial INVALID static array {var.name}')
                return lines
            if unrolled_expr is not None:
                _, dim = unrolled_expr
                dim_rs = self.dim_to_rust_usize(dim)
                lines.append(f'{indent}let array_size = dec.read_array_size({dim_rs} as u64) as usize;')
                lines.extend(emit_leaf_decode(f'{vref}.as_mut_ptr()', 'array_size', indent))
            else:
                _, dim = loop_exprs[0]
                dim_rs = self.dim_to_rust_usize(dim)
                lines.append(f'{indent}let iter_count = dec.read_array_size({dim_rs} as u64) as usize;')
                lines.append(f'{indent}for i in 0..iter_count {{')
                lines.extend(emit_leaf_decode(f'&mut ({vref})[i]', None, indent + '    '))
                lines.append(f'{indent}}}')
            return lines

        # Non-pointer, non-array scalar/handle/struct/union
        if validity == 1:
            lines.append(f'{indent}// skip INVALID scalar {var.name}')
            return lines
        lines.extend(emit_leaf_decode(f'&mut ({vref})', None, indent))
        return lines

    def _emit_encode_var(self, parent_ty, var, prefix: str, validity: int, indent: str) -> list[str]:
        VkType = self.vkxml.VkType
        lines = []
        vref = self._rust_val_expr(var.name, prefix)

        if not self.is_serializable(var):
            assert var.maybe_null() or parent_ty.name in UNION_DEFAULT_TAGS
            if var.ty.is_pointer():
                lines.append(f'{indent}enc.write_simple_pointer(false);')
            return lines

        loop_exprs = []
        if 'wa_require_static_len' not in var.attrs and 'len_exprs' in var.attrs:
            for e in var.attrs['len_exprs']:
                loop_exprs.append(('dyn', e))
        elif var.ty.is_static_array():
            loop_exprs.append(('static', var.ty.static_array_size()))

        unrolled_expr = None
        if loop_exprs and var.ty.base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM):
            unrolled_expr = loop_exprs.pop()

        def emit_leaf_encode(target_ptr: str, array_count_var: str | None, pad_indent: str) -> list[str]:
            out = []
            if validity == 1:
                return out
            base = var.ty.base
            if unrolled_expr is not None:
                if var.is_blob():
                    out.append(f'{pad_indent}enc.write_blob_array({target_ptr} as *const u8, {array_count_var});')
                elif base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM):
                    out.append(f'{pad_indent}{self._scalar_array_write_call(base, target_ptr, array_count_var)}')
                else:
                    raise AssertionError(base.name)
                return out
            if base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM, VkType.BITMASK):
                if base.name == 'size_t':
                    out.append(f'{pad_indent}enc.write_u64(*({target_ptr}) as u64);')
                else:
                    out.append(f'{pad_indent}{self._scalar_write_call(base, f"*({target_ptr})")}')
            elif base.category == VkType.HANDLE:
                if base.dispatchable:
                    out.append(f'{pad_indent}enc.write_u64(*({target_ptr}) as usize as u64);')
                else:
                    out.append(f'{pad_indent}enc.write_u64(*({target_ptr}));')
            elif base.is_valid_union():
                sel = var.attrs['selector']
                sel_expr = self._rust_val_expr(sel, prefix)
                out.append(f'{pad_indent}vn_encode_{base.name}(enc, {target_ptr}, {sel_expr});')
            elif base.category in (VkType.STRUCT, VkType.UNION):
                fn = f'vn_encode_{base.name}'
                if validity == 2 and base.category == VkType.STRUCT:
                    fn += '_partial'
                out.append(f'{pad_indent}{fn}(enc, {target_ptr});')
            return out

        if var.is_dynamic_array():
            if len(loop_exprs) == 0 and var.has_c_string():
                lines.append(f'{indent}if !({vref}).is_null() {{')
                lines.append(f'{indent}    let len = unsafe {{ libc::strlen({vref}) + 1 }};')
                lines.append(f'{indent}    enc.write_array_size(len as u64);')
                lines.append(f'{indent}    enc.write_char_array({vref}, len);')
                lines.append(f'{indent}}} else {{')
                lines.append(f'{indent}    enc.write_array_size(0);')
                lines.append(f'{indent}}}')
                return lines

            if loop_exprs:
                _, expr0 = loop_exprs[0]
                exp0_rs = self._rust_expr(parent_ty, expr0, prefix)
            else:
                _, expr0 = unrolled_expr
                exp0_rs = self._rust_expr(parent_ty, expr0, prefix)
            cond_expr = f'!({vref}).is_null()'
            if 'condition' in var.attrs:
                cond_expr = f'!({vref}).is_null() && ({self._rust_expr(parent_ty, var.attrs["condition"], prefix)})'

            lines.append(f'{indent}if {cond_expr} {{')
            ind = indent + '    '
            if loop_exprs:
                lines.append(f'{ind}let n0 = ({exp0_rs}) as usize;')
                lines.append(f'{ind}enc.write_array_size(n0 as u64);')
                lines.append(f'{ind}for i in 0..n0 {{')
                ind2 = ind + '    '
                if len(loop_exprs) == 1 and unrolled_expr is None:
                    lines.extend(emit_leaf_encode(f'({vref}).add(i)', None, ind2))
                elif len(loop_exprs) == 1 and unrolled_expr == ('dyn', 'null-terminated'):
                    lines.append(f'{ind2}let s = *({vref}).add(i);')
                    lines.append(f'{ind2}let len = unsafe {{ libc::strlen(s) + 1 }};')
                    lines.append(f'{ind2}enc.write_array_size(len as u64);')
                    lines.append(f'{ind2}enc.write_char_array(s, len);')
                elif len(loop_exprs) == 1 and unrolled_expr is not None:
                    _, expr1 = unrolled_expr
                    exp1_rs = self._rust_expr(parent_ty, expr1, prefix)
                    lines.append(f'{ind2}let n1 = ({exp1_rs}) as usize;')
                    lines.append(f'{ind2}enc.write_array_size(n1 as u64);')
                    lines.extend(emit_leaf_encode(f'*({vref}).add(i)', 'n1', ind2))
                elif len(loop_exprs) == 2:
                    _, expr1 = loop_exprs[1]
                    exp1_rs = self._rust_expr(parent_ty, expr1, prefix)
                    lines.append(f'{ind2}let n1 = ({exp1_rs}) as usize;')
                    lines.append(f'{ind2}enc.write_array_size(n1 as u64);')
                    lines.append(f'{ind2}for j in 0..n1 {{')
                    lines.extend(emit_leaf_encode(f'(*({vref}).add(i)).add(j)', None, ind2 + '    '))
                    lines.append(f'{ind2}}}')
                lines.append(f'{ind}}}')
            else:
                lines.append(f'{ind}let n0 = ({exp0_rs}) as usize;')
                lines.append(f'{ind}enc.write_array_size(n0 as u64);')
                lines.extend(emit_leaf_encode(vref, 'n0', ind))
            lines.append(f'{indent}}} else {{')
            lines.append(f'{indent}    enc.write_array_size(0);')
            lines.append(f'{indent}}}')
            return lines

        if var.ty.is_pointer():
            lines.append(f'{indent}if enc.write_simple_pointer(!({vref}).is_null()) {{')
            lines.extend(emit_leaf_encode(vref, None, indent + '    '))
            lines.append(f'{indent}}}')
            return lines

        if loop_exprs or unrolled_expr is not None:
            if validity == 1:
                return lines
            if unrolled_expr is not None:
                _, dim = unrolled_expr
                dim_rs = self.dim_to_rust_usize(dim)
                lines.append(f'{indent}enc.write_array_size(({dim_rs}) as u64);')
                lines.extend(emit_leaf_encode(f'({vref}).as_ptr()', dim_rs, indent))
            else:
                _, dim = loop_exprs[0]
                dim_rs = self.dim_to_rust_usize(dim)
                lines.append(f'{indent}enc.write_array_size(({dim_rs}) as u64);')
                lines.append(f'{indent}for i in 0..({dim_rs}) {{')
                lines.extend(emit_leaf_encode(f'&({vref})[i]', None, indent + '    '))
                lines.append(f'{indent}}}')
            return lines

        if validity == 1:
            return lines
        lines.extend(emit_leaf_encode(f'&({vref})', None, indent))
        return lines

    def _emit_replace_var(self, ty, var, prefix: str, validity: int, indent: str) -> list[str]:
        VkType = self.vkxml.VkType
        if validity != 0 or not var.ty.base.might_contain_handle() or not self.is_serializable(var):
            return []
        vref = self._rust_val_expr(var.name, prefix)
        base = var.ty.base

        def leaf_replace(target_ptr: str) -> str:
            if base.is_valid_union():
                sel_expr = self._rust_val_expr(var.attrs['selector'], prefix)
                return f'vn_replace_{base.name}_handle({target_ptr} as *mut {base.name}, {sel_expr}, lookup);'
            return f'vn_replace_{base.name}_handle({target_ptr} as *mut _, lookup);'

        loop_exprs = []
        if 'wa_require_static_len' not in var.attrs and 'len_exprs' in var.attrs:
            for e in var.attrs['len_exprs']:
                loop_exprs.append(e)
        elif var.ty.is_static_array():
            loop_exprs.append(var.ty.static_array_size())

        lines = []
        if var.is_dynamic_array():
            assert len(loop_exprs) in (1, 2)
            elem0_ty = self.rust_deref_type(var.ty, 1)
            lines.append(f'{indent}if !({vref}).is_null() {{')
            ind = indent + '    '
            exp0_rs = self._rust_expr(ty, loop_exprs[0], prefix)
            lines.append(f'{ind}for i in 0..(({exp0_rs}) as usize) {{')
            if len(loop_exprs) == 1:
                lines.append(f'{ind}    {leaf_replace(f"({vref} as *mut {elem0_ty}).add(i)")}')
            else:
                exp1_rs = self._rust_expr(ty, loop_exprs[1], prefix)
                lines.append(f'{ind}    let inner = *({vref} as *mut *mut {base.name}).add(i);')
                lines.append(f'{ind}    if !inner.is_null() {{')
                lines.append(f'{ind}        for j in 0..(({exp1_rs}) as usize) {{')
                lines.append(f'{ind}            {leaf_replace("inner.add(j)")}')
                lines.append(f'{ind}        }}')
                lines.append(f'{ind}    }}')
            lines.append(f'{ind}}}')
            lines.append(f'{indent}}}')
        elif var.ty.is_pointer():
            lines.append(f'{indent}if !({vref}).is_null() {{ {leaf_replace(vref)} }}')
        elif loop_exprs:
            dim_rs = self.dim_to_rust_usize(loop_exprs[0])
            lines.append(f'{indent}for i in 0..({dim_rs}) {{ {leaf_replace(f"&mut ({vref})[i]")} }}')
        else:
            lines.append(f'{indent}{leaf_replace(f"&mut ({vref})")}')
        return lines

    def emit_wire_structs(self) -> str:
        VkType = self.vkxml.VkType
        lines = [
            '// Generated by gen_venus.py — do not edit manually.',
            '#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code, unused_variables, unused_mut, unused_parens, unused_unsafe, unused_assignments, unused_imports, clippy::all)]',
            '',
            'use core::ffi::{c_char, c_void};',
            'use crate::cs::{CsDecoder, CsEncoderGuard, HandleLookup};',
            'use super::vk_sys::*;',
            '',
        ]

        # Emit VkDeviceCreateInfo::pNext feature canonicalization helper before handle helpers
        # so prune_wire_structs retains it unconditionally in the file header.
        dev_ci_ty = self.reg.type_table.get('VkDeviceCreateInfo')
        lines.append('pub fn vn_device_create_info_pnext_payload_len(stype: VkStructureType) -> Option<usize> {')
        lines.append('    match stype {')
        if dev_ci_ty is not None:
            next_types, _ = self.get_chain(dev_ci_ty)
            for nt in next_types:
                if nt.name == 'VkPhysicalDeviceFeatures2':
                    lines.append(
                        f'        {nt.s_type} => Some(core::mem::size_of::<VkPhysicalDeviceFeatures>()),'
                    )
                    continue
                if nt.name in ('VkDevicePrivateDataCreateInfo', 'VkDeviceGroupDeviceCreateInfo'):
                    continue
                vars_rest = nt.variables[2:]
                if not vars_rest:
                    continue
                ok = True
                total_bytes = 0
                for v in vars_rest:
                    if v.ty.is_pointer():
                        ok = False
                        break
                    if v.ty.base.name not in ('VkBool32', 'uint32_t', 'int32_t'):
                        ok = False
                        break
                    if v.ty.decor and v.ty.decor.dim:
                        try:
                            dim_val = int(v.ty.decor.dim)
                        except ValueError:
                            ok = False
                            break
                        total_bytes += 4 * dim_val
                    else:
                        total_bytes += 4
                if ok:
                    lines.append(f'        {nt.s_type} => Some({total_bytes}),')
        lines.append('        _ => None,')
        lines.append('    }')
        lines.append('}')
        lines.append('')

        # Emit handle replace helpers
        for h in self.supported_types[VkType.HANDLE]:
            ot = h.attrs['c_objtype']
            if h.dispatchable:
                lines.append(f'#[inline] pub unsafe fn vn_replace_{h.name}_handle(val: *mut {h.name}, lookup: &dyn HandleLookup) {{')
                lines.append(f'    let id = unsafe {{ (*val) as usize as u64 }};')
                lines.append(f'    if id != 0 {{ unsafe {{ *val = (lookup.resolve_handle(id, {ot}) as usize) as *mut c_void; }} }}')
                lines.append('}')
            else:
                lines.append(f'#[inline] pub unsafe fn vn_replace_{h.name}_handle(val: *mut {h.name}, lookup: &dyn HandleLookup) {{')
                lines.append(f'    let id = unsafe {{ *val }};')
                lines.append(f'    if id != 0 {{ unsafe {{ *val = lookup.resolve_handle(id, {ot}); }} }}')
                lines.append('}')
        lines.append('')

        struct_union_tys = self._wire_struct_union_types()

        for ty in struct_union_tys:
            if ty.category == VkType.UNION:
                self._emit_union_codec(ty, lines)
            elif ty.s_type:
                self._emit_chain_codec(ty, lines)
            else:
                self._emit_struct_codec(ty, lines)

        return '\n'.join(lines)

    def _emit_union_codec(self, ty, lines: list[str]):
        # encode
        if ty.is_valid_union():
            lines.append(f'pub unsafe fn vn_encode_{ty.name}(enc: &mut CsEncoderGuard<\'_>, val: *const {ty.name}, tag: {ty.sty.name}) {{')
            lines.append('    unsafe {')
            lines.append(f'    {self._scalar_write_call(ty.sty, "tag")}')
        else:
            tag = UNION_DEFAULT_TAGS[ty.name]
            lines.append(f'pub unsafe fn vn_encode_{ty.name}(enc: &mut CsEncoderGuard<\'_>, val: *const {ty.name}) {{')
            lines.append('    unsafe {')
            lines.append(f'    let tag: u32 = {tag};')
            lines.append('    enc.write_u32(tag);')
        lines.append('    match tag {')
        seen_cases = set()
        for case_val, var in ty.get_union_cases():
            if case_val in seen_cases:
                continue
            seen_cases.add(case_val)
            lines.append(f'        {case_val} => {{')
            lines.extend(self._emit_encode_var(ty, var, 'val', 0, '            '))
            lines.append('        }')
        lines.append('        _ => unreachable!(),')
        lines.append('    }')
        lines.append('    }')
        lines.append('}')

        # decode_temp
        lines.append(f'pub unsafe fn vn_decode_{ty.name}_temp(dec: &mut CsDecoder, lookup: &dyn HandleLookup, val: *mut {ty.name}) {{')
        lines.append('    unsafe {')
        if ty.is_valid_union():
            lines.append(f'    let tag = {self._scalar_read_call(ty.sty)};')
        else:
            lines.append('    let tag = dec.read_u32();')
        lines.append('    match tag {')
        seen_cases = set()
        for case_val, var in ty.get_union_cases():
            if case_val in seen_cases:
                continue
            seen_cases.add(case_val)
            lines.append(f'        {case_val} => {{')
            lines.extend(self._emit_decode_var(ty, var, 'val', 0, True, '            '))
            lines.append('        }')
        lines.append('        _ => dec.set_fatal(),')
        lines.append('    }')
        lines.append('    }')
        lines.append('}')

        # replace_handle (valid unions only)
        if ty.is_valid_union():
            lines.append(f'pub unsafe fn vn_replace_{ty.name}_handle(val: *mut {ty.name}, tag: {ty.sty.name}, lookup: &dyn HandleLookup) {{')
            lines.append('    unsafe {')
            lines.append('    match tag {')
            seen_cases = set()
            for case_val, var in ty.get_union_cases():
                if case_val in seen_cases:
                    continue
                seen_cases.add(case_val)
                lines.append(f'        {case_val} => {{')
                lines.extend(self._emit_replace_var(ty, var, 'val', 0, '            '))
                lines.append('        }')
            lines.append('        _ => {}')
            lines.append('    }')
            lines.append('    }')
            lines.append('}')
        lines.append('')

    def _emit_struct_codec(self, ty, lines: list[str]):
        # encode
        lines.append(f'pub unsafe fn vn_encode_{ty.name}(enc: &mut CsEncoderGuard<\'_>, val: *const {ty.name}) {{')
        lines.append('    unsafe {')
        for v in ty.variables:
            lines.extend(self._emit_encode_var(ty, v, 'val', 0, '        '))
        lines.append('    }')
        lines.append('}')
        # decode_temp
        lines.append(f'pub unsafe fn vn_decode_{ty.name}_temp(dec: &mut CsDecoder, lookup: &dyn HandleLookup, val: *mut {ty.name}) {{')
        lines.append('    unsafe {')
        for v in ty.variables:
            lines.extend(self._emit_decode_var(ty, v, 'val', 0, True, '        '))
        lines.append('    }')
        lines.append('}')
        # decode_partial_temp
        if 'need_partial' in ty.attrs and ty.might_contain_handle():
            lines.append(f'pub unsafe fn vn_decode_{ty.name}_partial_temp(dec: &mut CsDecoder, lookup: &dyn HandleLookup, val: *mut {ty.name}) {{')
            lines.append('    unsafe {')
            for v in ty.variables:
                val_mode = self._get_variable_validity(ty, v, False)
                lines.extend(self._emit_decode_var(ty, v, 'val', val_mode, True, '        '))
            lines.append('    }')
            lines.append('}')
        # replace_handle
        if ty.might_contain_handle():
            lines.append(f'pub unsafe fn vn_replace_{ty.name}_handle(val: *mut {ty.name}, lookup: &dyn HandleLookup) {{')
            lines.append('    unsafe {')
            for v in ty.variables:
                lines.extend(self._emit_replace_var(ty, v, 'val', 0, '        '))
            lines.append('    }')
            lines.append('}')
        lines.append('')

    def _emit_chain_codec(self, ty, lines: list[str]):
        next_types, _ = self.get_chain(ty)

        # encode pnext + self + full
        lines.append(f'pub unsafe fn vn_encode_{ty.name}_pnext(enc: &mut CsEncoderGuard<\'_>, val: *const c_void) {{')
        if next_types:
            lines.append('    unsafe {')
            lines.append('    let mut pnext = val;')
            lines.append('    while !pnext.is_null() {')
            lines.append('        let stype = (*(pnext as *const VkBaseInStructure)).sType;')
            lines.append('        match stype {')
            for nt in next_types:
                lines.append(f'            {nt.s_type} => {{')
                lines.append('                enc.write_simple_pointer(true);')
                lines.append('                enc.write_i32(stype);')
                lines.append(f'                let node = pnext as *const {nt.name};')
                lines.append(f'                vn_encode_{ty.name}_pnext(enc, (*node).pNext as *const c_void);')
                lines.append(f'                vn_encode_{nt.name}_self(enc, node);')
                lines.append('                return;')
                lines.append('            }')
            lines.append('            _ => {}')
            lines.append('        }')
            lines.append('        pnext = (*(pnext as *const VkBaseInStructure)).pNext as *const c_void;')
            lines.append('    }')
            lines.append('    enc.write_simple_pointer(false);')
            lines.append('    }')
        else:
            lines.append('    enc.write_simple_pointer(false);')
        lines.append('}')

        lines.append(f'pub unsafe fn vn_encode_{ty.name}_self(enc: &mut CsEncoderGuard<\'_>, val: *const {ty.name}) {{')
        lines.append('    unsafe {')
        for v in ty.variables[2:]:
            lines.extend(self._emit_encode_var(ty, v, 'val', 0, '        '))
        lines.append('    }')
        lines.append('}')

        lines.append(f'pub unsafe fn vn_encode_{ty.name}(enc: &mut CsEncoderGuard<\'_>, val: *const {ty.name}) {{')
        lines.append('    unsafe {')
        lines.append(f'    enc.write_i32({ty.s_type});')
        lines.append(f'    vn_encode_{ty.name}_pnext(enc, (*val).pNext as *const c_void);')
        lines.append(f'    vn_encode_{ty.name}_self(enc, val);')
        lines.append('    }')
        lines.append('}')

        # decode temp & partial_temp
        for is_partial in ([False, True] if ('need_partial' in ty.attrs and ty.might_contain_handle()) else [False]):
            sfx = '_partial' if is_partial else ''
            lines.append(f'pub unsafe fn vn_decode_{ty.name}_pnext{sfx}_temp(dec: &mut CsDecoder, lookup: &dyn HandleLookup) -> *mut c_void {{')
            lines.append('    unsafe {')
            if next_types:
                lines.append('    if !dec.read_simple_pointer() { return core::ptr::null_mut(); }')
                lines.append('    let stype = dec.read_i32();')
                lines.append('    match stype {')
                for nt in next_types:
                    lines.append(f'        {nt.s_type} => {{')
                    lines.append(f'            let p = dec.alloc::<{nt.name}>();')
                    lines.append('            if p.is_null() { return core::ptr::null_mut(); }')
                    lines.append('            (*p).sType = stype;')
                    lines.append(f'            (*p).pNext = vn_decode_{ty.name}_pnext{sfx}_temp(dec, lookup) as _;')
                    lines.append(f'            vn_decode_{nt.name}_self{sfx}_temp(dec, lookup, p);')
                    lines.append('            p as *mut c_void')
                    lines.append('        }')
                lines.append(f'        _ => {{ dec.fail_pnext("{ty.name}", stype); core::ptr::null_mut() }}')
                lines.append('    }')
            else:
                lines.append(f'    if dec.read_simple_pointer() {{ dec.fail_pnext("{ty.name}", 0); }}')
                lines.append('    core::ptr::null_mut()')
            lines.append('    }')
            lines.append('}')

            lines.append(f'pub unsafe fn vn_decode_{ty.name}_self{sfx}_temp(dec: &mut CsDecoder, lookup: &dyn HandleLookup, val: *mut {ty.name}) {{')
            lines.append('    unsafe {')
            for v in ty.variables[2:]:
                val_mode = self._get_variable_validity(ty, v, not is_partial)
                lines.extend(self._emit_decode_var(ty, v, 'val', val_mode, True, '        '))
            lines.append('    }')
            lines.append('}')

            lines.append(f'pub unsafe fn vn_decode_{ty.name}{sfx}_temp(dec: &mut CsDecoder, lookup: &dyn HandleLookup, val: *mut {ty.name}) {{')
            lines.append('    unsafe {')
            lines.append('    let stype = dec.read_i32();')
            lines.append(f'    if stype != {ty.s_type} {{ dec.fail_stype({ty.s_type}, stype); }}')
            lines.append('    (*val).sType = stype;')
            lines.append(f'    (*val).pNext = vn_decode_{ty.name}_pnext{sfx}_temp(dec, lookup) as _;')
            lines.append(f'    vn_decode_{ty.name}_self{sfx}_temp(dec, lookup, val);')
            lines.append('    }')
            lines.append('}')

        # replace_handle
        if ty.might_contain_handle():
            lines.append(f'pub unsafe fn vn_replace_{ty.name}_handle_self(val: *mut {ty.name}, lookup: &dyn HandleLookup) {{')
            lines.append('    unsafe {')
            for v in ty.variables:
                lines.extend(self._emit_replace_var(ty, v, 'val', 0, '        '))
            lines.append('    }')
            lines.append('}')

            lines.append(f'pub unsafe fn vn_replace_{ty.name}_handle(val: *mut {ty.name}, lookup: &dyn HandleLookup) {{')
            lines.append('    unsafe {')
            lines.append('    let mut pnext = val as *mut VkBaseOutStructure;')
            lines.append('    while !pnext.is_null() {')
            lines.append('        match (*pnext).sType {')
            for nt in [ty] + next_types:
                if nt.might_contain_handle():
                    lines.append(f'            {nt.s_type} => vn_replace_{nt.name}_handle_self(pnext as *mut {nt.name}, lookup),')
            lines.append('            _ => {}')
            lines.append('        }')
            lines.append('        pnext = (*pnext).pNext;')
            lines.append('    }')
            lines.append('    }')
            lines.append('}')
        lines.append('')

    def emit_wire_commands(self) -> str:
        VkType = self.vkxml.VkType
        serial_cmds = [c for c in self.supported_types[VkType.COMMAND] if self.is_serializable(c)]
        all_cmds = self.supported_types[VkType.COMMAND]
        cmd_table_size = self.reg.max_vk_command_type_value + 1

        lines = [
            '// Generated by gen_venus.py — do not edit manually.',
            '#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code, unused_variables, unused_mut, unused_parens, unused_unsafe, unused_assignments, unused_imports, clippy::all)]',
            '',
            'use core::ffi::{c_char, c_void};',
            'use crate::cs::{CsDecoder, CsEncoder, CsEncoderGuard, HandleLookup};',
            'use super::vk_sys::*;',
            'use super::wire_structs::*;',
            '',
            'pub const VK_COMMAND_GENERATE_REPLY_BIT_EXT: u32 = 1;',
            '',
        ]

        # Cmd_* structs & decode/replace/reply helpers
        for cmd in serial_cmds:
            lines.append('#[repr(C)]')
            lines.append('#[derive(Copy, Clone)]')
            lines.append(f'pub struct Cmd_{cmd.name} {{')
            for v in cmd.variables:
                lines.append(f'    pub {rs_ident(v.name)}: {self.rust_type(v.ty)},')
            if cmd.ret:
                lines.append(f'    pub ret: {self.rust_type(cmd.ret.ty)},')
            lines.append('}')
            lines.append(f'impl Default for Cmd_{cmd.name} {{ fn default() -> Self {{ unsafe {{ core::mem::zeroed() }} }} }}')

            blob_mode = 'need_blob_encode' in cmd.attrs
            enc_sig = ', enc: &mut Option<CsEncoderGuard<\'_>>' if blob_mode else ''
            lines.append(f'pub unsafe fn vn_decode_{cmd.name}_args_temp(dec: &mut CsDecoder, lookup: &dyn HandleLookup{enc_sig}, args: &mut Cmd_{cmd.name}) {{')
            lines.append('    unsafe {')
            if blob_mode:
                lines.append('    let mut offset: usize = 4;')
                if cmd.ret:
                    _, _, rsz = self.PRIMITIVE_TYPES.get(cmd.ret.ty.base.name, (None, None, 4))
                    lines.append(f'    offset += {max(4, rsz)};')
            for v in cmd.variables:
                validity = self._get_variable_validity(cmd, v, 'var_in' in v.attrs)
                lines.extend(self._emit_decode_var(cmd, v, 'args', validity, True, '    ', blob_mode))
            lines.append('    }')
            lines.append('}')

            lines.append(f'pub unsafe fn vn_replace_{cmd.name}_args_handle(args: &mut Cmd_{cmd.name}, lookup: &dyn HandleLookup) {{')
            lines.append('    unsafe {')
            for v in cmd.variables:
                validity = self._get_variable_validity(cmd, v, 'var_in' in v.attrs)
                lines.extend(self._emit_replace_var(cmd, v, 'args', validity, '    '))
            lines.append('    }')
            lines.append('}')

            lines.append(f'pub unsafe fn vn_encode_{cmd.name}_reply(enc: &mut CsEncoderGuard<\'_>, args: &Cmd_{cmd.name}) {{')
            lines.append('    unsafe {')
            lines.append(f'    enc.write_i32({cmd.attrs["c_type"]});')
            if cmd.ret:
                lines.extend(self._emit_encode_var(cmd, cmd.ret, 'args', 0, '    '))
            for v in cmd.variables:
                if 'var_out' in v.attrs:
                    lines.extend(self._emit_encode_var(cmd, v, 'args', 0, '    '))
            lines.append('    }')
            lines.append('}')
            lines.append('')

        # Dispatch trait
        transport_cmds = {
            'vkSetReplyCommandStreamMESA',
            'vkSeekReplyCommandStreamMESA',
            'vkExecuteCommandStreamsMESA',
        }
        # Video commands need `dec` to pin decoded TempPool slabs until object/CB
        # reset or destroy (NVIDIA drivers may retain raw pNext/StdVideo* pointers).
        decoder_cmds = {
            'vkCreateVideoSessionKHR',
            'vkCreateVideoSessionParametersKHR',
            'vkUpdateVideoSessionParametersKHR',
            'vkCmdBeginVideoCodingKHR',
            'vkCmdControlVideoCodingKHR',
            'vkCmdDecodeVideoKHR',
            'vkCmdEncodeVideoKHR',
            'vkCmdEndVideoCodingKHR',
        }
        lines.append('pub trait VenusDispatch {')
        lines.append('    fn handle_lookup(&self) -> &dyn HandleLookup;')
        lines.append('    fn set_fatal(&self);')
        for cmd in serial_cmds:
            if cmd.name in transport_cmds:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, dec: &mut CsDecoder, enc: &CsEncoder, args: &mut Cmd_{cmd.name});')
            elif cmd.name in decoder_cmds:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, dec: &mut CsDecoder, args: &mut Cmd_{cmd.name});')
            else:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, args: &mut Cmd_{cmd.name});')
        lines.append('}')
        lines.append('')
        lines.append('/// Test-only partial dispatch helper with default `set_fatal()` fallbacks.')
        lines.append('/// Production dispatchers MUST implement `VenusDispatch` directly for compile-time exhaustiveness.')
        lines.append('pub trait PartialVenusDispatch {')
        lines.append('    fn handle_lookup(&self) -> &dyn HandleLookup;')
        lines.append('    fn set_fatal(&self);')
        for cmd in serial_cmds:
            if cmd.name in transport_cmds:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, dec: &mut CsDecoder, enc: &CsEncoder, args: &mut Cmd_{cmd.name}) {{ let _ = (dec, enc, args); self.set_fatal(); }}')
            elif cmd.name in decoder_cmds:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, dec: &mut CsDecoder, args: &mut Cmd_{cmd.name}) {{ let _ = (dec, args); self.set_fatal(); }}')
            else:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, args: &mut Cmd_{cmd.name}) {{ let _ = args; self.set_fatal(); }}')
        lines.append('}')
        lines.append('')
        lines.append("pub struct PartialDispatchAdapter<'a, T: PartialVenusDispatch>(pub &'a mut T);")
        lines.append('')
        lines.append("impl<T: PartialVenusDispatch> VenusDispatch for PartialDispatchAdapter<'_, T> {")
        lines.append('    fn handle_lookup(&self) -> &dyn HandleLookup { self.0.handle_lookup() }')
        lines.append('    fn set_fatal(&self) { self.0.set_fatal(); }')
        for cmd in serial_cmds:
            if cmd.name in transport_cmds:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, dec: &mut CsDecoder, enc: &CsEncoder, args: &mut Cmd_{cmd.name}) {{ self.0.dispatch_{cmd.name}(dec, enc, args); }}')
            elif cmd.name in decoder_cmds:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, dec: &mut CsDecoder, args: &mut Cmd_{cmd.name}) {{ self.0.dispatch_{cmd.name}(dec, args); }}')
            else:
                lines.append(f'    fn dispatch_{cmd.name}(&mut self, args: &mut Cmd_{cmd.name}) {{ self.0.dispatch_{cmd.name}(args); }}')
        lines.append('}')
        lines.append('')

        lines.append('pub fn vn_dispatch_command_name(cmd_type: i32) -> &\'static str {')
        lines.append('    match cmd_type {')
        for cmd in all_cmds:
            lines.append(f'        {cmd.attrs["c_type"]} => "{cmd.name}",')
        lines.append('        _ => "unknown",')
        lines.append('    }')
        lines.append('}')
        lines.append('')

        lines.append('pub unsafe fn vn_dispatch_command(ctx: &mut impl VenusDispatch, dec: &mut CsDecoder, enc: &CsEncoder) {')
        lines.append('    let cmd_type = dec.read_i32();')
        lines.append('    let cmd_flags = dec.read_u32();')
        lines.append('    if dec.get_fatal() { return; }')
        lines.append('    match cmd_type {')
        for cmd in serial_cmds:
            lines.append(f'        {cmd.attrs["c_type"]} => {{')
            lines.append(f'            let mut args = Cmd_{cmd.name}::default();')
            blob_mode = 'need_blob_encode' in cmd.attrs
            if blob_mode:
                lines.append('            let mut enc_guard = if (cmd_flags & VK_COMMAND_GENERATE_REPLY_BIT_EXT) != 0 {')
                lines.append('                let Some(g) = enc.acquire() else { return; };')
                lines.append('                Some(g)')
                lines.append('            } else {')
                lines.append('                None')
                lines.append('            };')
                lines.append(f'            unsafe {{ vn_decode_{cmd.name}_args_temp(dec, ctx.handle_lookup(), &mut enc_guard, &mut args); }}')
            else:
                lines.append(f'            unsafe {{ vn_decode_{cmd.name}_args_temp(dec, ctx.handle_lookup(), &mut args); }}')

            if cmd.variables and cmd.variables[0].ty.base.dispatchable:
                p0 = rs_ident(cmd.variables[0].name)
                lines.append(f'            if args.{p0}.is_null() {{')
                lines.append('                dec.fail_reason("null dispatchable handle");')
                lines.append('                eprintln!("venus: {} resulted in CS error", vn_dispatch_command_name(cmd_type));')
                lines.append('                dec.reset_temp_pool();')
                lines.append('                return;')
                lines.append('            }')

            lines.append('            if !dec.get_fatal() {')
            if cmd.name in transport_cmds:
                lines.append(f'                ctx.dispatch_{cmd.name}(dec, enc, &mut args);')
            elif cmd.name in decoder_cmds:
                lines.append(f'                ctx.dispatch_{cmd.name}(dec, &mut args);')
            else:
                lines.append(f'                ctx.dispatch_{cmd.name}(&mut args);')
            lines.append('            }')

            if blob_mode:
                lines.append('            if (cmd_flags & VK_COMMAND_GENERATE_REPLY_BIT_EXT) != 0 && !dec.get_fatal() {')
                lines.append('                if let Some(ref mut g) = enc_guard {')
                lines.append(f'                    unsafe {{ vn_encode_{cmd.name}_reply(g, &args); }}')
                lines.append('                }')
                lines.append('            }')
                if cmd.ret and cmd.ret.ty.base.name == 'VkResult':
                    lines.append('            else if (cmd_flags & VK_COMMAND_GENERATE_REPLY_BIT_EXT) == 0 {')
                    lines.append('                if !dec.get_fatal() && args.ret < 0 {')
                    lines.append('                    eprintln!("venus: async {} failed on host ret={}", vn_dispatch_command_name(cmd_type), args.ret);')
                    lines.append('                }')
                    if cmd.can_device_lost:
                        lines.append('                if args.ret == VK_ERROR_DEVICE_LOST {')
                        lines.append('                    dec.set_fatal();')
                        lines.append('                }')
                    lines.append('            }')
                lines.append('            drop(enc_guard);')
            else:
                lines.append('            if (cmd_flags & VK_COMMAND_GENERATE_REPLY_BIT_EXT) != 0 {')
                lines.append('                if !dec.get_fatal() {')
                lines.append('                    if let Some(mut g) = enc.acquire() {')
                lines.append(f'                        unsafe {{ vn_encode_{cmd.name}_reply(&mut g, &args); }}')
                lines.append('                    }')
                lines.append('                }')
                lines.append('            }')
                if cmd.ret and cmd.ret.ty.base.name == 'VkResult':
                    lines.append('            else {')
                    lines.append('                if !dec.get_fatal() && args.ret < 0 {')
                    lines.append('                    eprintln!("venus: async {} failed on host ret={}", vn_dispatch_command_name(cmd_type), args.ret);')
                    lines.append('                }')
                    if cmd.can_device_lost:
                        lines.append('                if args.ret == VK_ERROR_DEVICE_LOST {')
                        lines.append('                    dec.set_fatal();')
                        lines.append('                }')
                    lines.append('            }')
            lines.append('            dec.reset_temp_pool();')
            lines.append('        }')
        lines.append('        _ => { dec.set_fatal(); }')
        lines.append('    }')
        lines.append('    if dec.get_fatal() {')
        lines.append('        eprintln!("venus: {} resulted in CS error", vn_dispatch_command_name(cmd_type));')
        lines.append('    }')
        lines.append('}')
        lines.append('')
        lines.append(f'pub const COMMAND_TABLE_SIZE: usize = {cmd_table_size};')
        return '\n'.join(lines)

    def emit_passthrough(self) -> str:
        VkType = self.vkxml.VkType
        serial_cmds = {c.name: c for c in self.supported_types[VkType.COMMAND] if self.is_serializable(c)}
        trivial_cmds = [
            c for name, c in sorted(serial_cmds.items())
            if name.startswith('vkCmd') or name in TRIVIAL_PASSTHROUGH_NON_CMD
        ]
        # Remove unassigned/blocked cmds if any
        trivial_cmds = [
            c for c in trivial_cmds
            if c.name not in (
                'vkCmdCopyMemoryIndirectKHR',
                'vkCmdCopyMemoryToImageIndirectKHR',
                'vkCmdPushDescriptorSetWithTemplate',
                'vkCmdPushDescriptorSetWithTemplate2',
            )
        ]

        lines = [
            '// Generated by gen_venus.py — do not edit manually.',
            '#![allow(non_camel_case_types, non_snake_case, unused_variables, unused_unsafe, clippy::all)]',
            '',
            'use super::vk_sys::*;',
            'use super::wire_commands::*;',
            'use crate::cs::HandleLookup;',
            'use crate::object::ObjectTable;',
            '',
            'pub trait PassthroughHost {',
            '    fn object_table(&self) -> &ObjectTable;',
            '    fn phys_procs_for_id(&self, phys_id: u64) -> Option<PhysicalDeviceProcTable>;',
            '    fn dev_procs_for_device_id(&self, dev_id: u64) -> Option<(u64, DeviceProcTable)>;',
            '    fn dev_procs_for_queue_id(&self, queue_id: u64) -> Option<DeviceProcTable>;',
            '    fn dev_procs_for_cmdbuf_id(&self, cb_id: u64) -> Option<DeviceProcTable>;',
            '    fn alloc_simple_object(&self, obj_type: VkObjectType, id: u64, handle: u64, dev_id: u64) -> bool;',
            '    fn destroy_simple_object(&self, obj_type: VkObjectType, id: u64) -> Option<(u64, u64)>;',
            '    fn set_fatal(&self);',
            '}',
            '',
        ]

        for cmd in trivial_cmds:
            h0 = cmd.variables[0].ty.base.name
            p0 = rs_ident(cmd.variables[0].name)
            lines.append(f'pub fn pass_{cmd.name}(host: &impl PassthroughHost, lookup: &dyn HandleLookup, args: &mut Cmd_{cmd.name}) {{')
            lines.append(f'    let id = args.{p0} as usize as u64;')
            if h0 == 'VkPhysicalDevice':
                lines.append('    let Some(vk) = host.phys_procs_for_id(id) else { host.set_fatal(); return; };')
            elif h0 == 'VkDevice':
                lines.append('    let Some((_, vk)) = host.dev_procs_for_device_id(id) else { host.set_fatal(); return; };')
            elif h0 == 'VkQueue':
                lines.append('    let Some(vk) = host.dev_procs_for_queue_id(id) else { host.set_fatal(); return; };')
            elif h0 == 'VkCommandBuffer':
                lines.append('    let Some(vk) = host.dev_procs_for_cmdbuf_id(id) else { host.set_fatal(); return; };')
            else:
                raise AssertionError(h0)
            lines.append(f'    let Some(f) = vk.{cmd.name[2:]} else {{ host.set_fatal(); return; }};')
            lines.append(f'    unsafe {{ vn_replace_{cmd.name}_args_handle(args, lookup); }}')
            def passthrough_arg(v):
                ident = f'args.{rs_ident(v.name)}'
                if v.ty.decor and v.ty.decor.dim:
                    is_const = bool(v.ty.decor.qual and 'const' in v.ty.decor.qual)
                    return f'{ident}.as_ptr()' if is_const else f'{ident}.as_mut_ptr()'
                return ident
            call_args = ', '.join(passthrough_arg(v) for v in cmd.variables)
            if cmd.ret:
                lines.append(f'    args.ret = unsafe {{ f({call_args}) }};')
            else:
                lines.append(f'    unsafe {{ f({call_args}); }}')
            lines.append('}')
        lines.append('')

        # Standard simple object helpers
        for vkr_type, vk_type, vk_enum, c_cmd, c_info, c_obj, d_cmd, d_obj in STANDARD_SIMPLE_OBJECTS:
            lines.append(f'pub fn pass_{c_cmd}(host: &impl PassthroughHost, lookup: &dyn HandleLookup, args: &mut Cmd_{c_cmd}) {{')
            lines.append('    let dev_id = args.device as usize as u64;')
            lines.append('    let Some((_, vk)) = host.dev_procs_for_device_id(dev_id) else { host.set_fatal(); return; };')
            lines.append(f'    let Some(f) = vk.{c_cmd[2:]} else {{ host.set_fatal(); return; }};')
            lines.append(f'    let guest_id = unsafe {{ *args.{c_obj} }};')
            lines.append('    if !host.object_table().reserve_check(guest_id) { host.set_fatal(); return; }')
            lines.append(f'    unsafe {{ vn_replace_{c_cmd}_args_handle(args, lookup); }}')
            lines.append('    let mut host_handle: u64 = 0;')
            lines.append(f'    args.ret = unsafe {{ f(args.device, args.{c_info}, core::ptr::null(), &mut host_handle) }};')
            lines.append('    if args.ret != VK_SUCCESS { return; }')
            lines.append(f'    if !host.alloc_simple_object({vk_enum}, guest_id, host_handle, dev_id) {{ host.set_fatal(); }}')
            lines.append('}')
            if d_cmd:
                lines.append(f'pub fn pass_{d_cmd}(host: &impl PassthroughHost, lookup: &dyn HandleLookup, args: &mut Cmd_{d_cmd}) {{')
                lines.append('    let dev_id = args.device as usize as u64;')
                lines.append('    let Some((_, vk)) = host.dev_procs_for_device_id(dev_id) else { host.set_fatal(); return; };')
                lines.append(f'    let Some(f) = vk.{d_cmd[2:]} else {{ host.set_fatal(); return; }};')
                lines.append(f'    let obj_id = args.{d_obj};')
                lines.append('    if obj_id == 0 { return; }')
                lines.append(f'    if !host.object_table().has_type(obj_id, {vk_enum}) {{ return; }}')
                lines.append(f'    unsafe {{ vn_replace_{d_cmd}_args_handle(args, lookup); }}')
                lines.append(f'    unsafe {{ f(args.device, args.{d_obj}, core::ptr::null()); }}')
                lines.append(f'    let _ = host.destroy_simple_object({vk_enum}, obj_id);')
                lines.append('}')
        lines.append('')

        # Standard pipeline objects (Graphics, Compute, RayTracing) + DestroyPipeline
        pipeline_variants = [
            ('vkCreateGraphicsPipelines', None),
            ('vkCreateComputePipelines', None),
            ('vkCreateRayTracingPipelinesKHR', 'deferredOperation'),
        ]
        for c_cmd, hop in pipeline_variants:
            lines.append(f'pub fn pass_{c_cmd}(host: &impl PassthroughHost, lookup: &dyn HandleLookup, args: &mut Cmd_{c_cmd}) {{')
            lines.append('    let dev_id = args.device as usize as u64;')
            lines.append('    let Some((_, vk)) = host.dev_procs_for_device_id(dev_id) else { host.set_fatal(); return; };')
            lines.append(f'    let Some(f) = vk.{c_cmd[2:]} else {{ host.set_fatal(); return; }};')
            lines.append('    let count = args.createInfoCount as usize;')
            lines.append('    let mut guest_ids = Vec::with_capacity(count);')
            lines.append('    for i in 0..count {')
            lines.append('        let gid = unsafe { *args.pPipelines.add(i) };')
            lines.append('        if !host.object_table().reserve_check(gid) { host.set_fatal(); return; }')
            lines.append('        guest_ids.push(gid);')
            lines.append('    }')
            lines.append(f'    unsafe {{ vn_replace_{c_cmd}_args_handle(args, lookup); }}')
            lines.append('    let mut host_handles = vec![0u64; count];')
            if hop:
                lines.append(f'    args.ret = unsafe {{ f(args.device, args.{hop}, args.pipelineCache, args.createInfoCount, args.pCreateInfos, core::ptr::null(), host_handles.as_mut_ptr()) }};')
            else:
                lines.append('    args.ret = unsafe { f(args.device, args.pipelineCache, args.createInfoCount, args.pCreateInfos, core::ptr::null(), host_handles.as_mut_ptr()) };')
            lines.append('    if args.ret < VK_SUCCESS {')
            lines.append('        for i in 0..count { unsafe { *args.pPipelines.add(i) = 0; } }')
            lines.append('        return;')
            lines.append('    }')
            lines.append('    for i in 0..count {')
            lines.append('        if host_handles[i] == 0 {')
            lines.append('            unsafe { *args.pPipelines.add(i) = 0; }')
            lines.append('        } else if !host.alloc_simple_object(VK_OBJECT_TYPE_PIPELINE, guest_ids[i], host_handles[i], dev_id) {')
            lines.append('            host.set_fatal();')
            lines.append('            return;')
            lines.append('        }')
            lines.append('    }')
            lines.append('}')

        lines.append('pub fn pass_vkDestroyPipeline(host: &impl PassthroughHost, lookup: &dyn HandleLookup, args: &mut Cmd_vkDestroyPipeline) {')
        lines.append('    let dev_id = args.device as usize as u64;')
        lines.append('    let Some((_, vk)) = host.dev_procs_for_device_id(dev_id) else { host.set_fatal(); return; };')
        lines.append('    let Some(f) = vk.DestroyPipeline else { host.set_fatal(); return; };')
        lines.append('    let obj_id = args.pipeline;')
        lines.append('    if obj_id == 0 { return; }')
        lines.append('    if !host.object_table().has_type(obj_id, VK_OBJECT_TYPE_PIPELINE) { return; }')
        lines.append('    unsafe { vn_replace_vkDestroyPipeline_args_handle(args, lookup); }')
        lines.append('    unsafe { f(args.device, args.pipeline, core::ptr::null()); }')
        lines.append('    let _ = host.destroy_simple_object(VK_OBJECT_TYPE_PIPELINE, obj_id);')
        lines.append('}')
        lines.append('')
        return '\n'.join(lines)

    def emit_mod(self) -> str:
        return '\n'.join([
            '// Generated by gen_venus.py — do not edit manually.',
            'pub mod info;',
            'pub mod passthrough;',
            'pub mod vk_sys;',
            'pub mod wire_commands;',
            'pub mod wire_structs;',
            '',
        ])

    def emit_abi_layouts(self) -> str:
        VkType = self.vkxml.VkType
        lines = [
            '// Generated by gen_venus.py — do not edit manually.',
            '#![allow(dead_code, non_snake_case)]',
            '',
            'use venus_renderer::generated::vk_sys::*;',
            '',
            'pub struct StructLayout {',
            '    pub name: &\'static str,',
            '    pub size: usize,',
            '    pub align: usize,',
            '    pub fields: &\'static [(&\'static str, usize)],',
            '}',
            '',
            'pub const VK_SYS_STRUCT_LAYOUTS: &[StructLayout] = &[',
        ]

        def emit_struct_entry(name: str, field_names: list[tuple[str, str]]):
            lines.append('    StructLayout {')
            lines.append(f'        name: "{name}",')
            lines.append(f'        size: core::mem::size_of::<{name}>(),')
            lines.append(f'        align: core::mem::align_of::<{name}>(),')
            lines.append('        fields: &[')
            for c_name, r_name in field_names:
                lines.append(f'            ("{c_name}", core::mem::offset_of!({name}, {r_name})),')
            lines.append('        ],')
            lines.append('    },')

        emit_struct_entry('VkBaseInStructure', [('sType', 'sType'), ('pNext', 'pNext')])
        emit_struct_entry('VkBaseOutStructure', [('sType', 'sType'), ('pNext', 'pNext')])
        for ty in self.sys_types:
            if ty.category not in (VkType.STRUCT, VkType.UNION):
                continue
            if ty.name in ('VkBaseInStructure', 'VkBaseOutStructure'):
                continue
            c_vars = getattr(ty, 'c_variables', ty.variables)
            if ty.attrs.get('bitfield_u32'):
                field_names = []
            else:
                field_names = [
                    (v.name, rs_ident(v.name))
                    for v in c_vars
                    if not (v.ty.decor and v.ty.decor.bit_size)
                ]
            emit_struct_entry(ty.name, field_names)
        lines.append('];')
        lines.append('')
        lines.append('pub const VK_SYS_HANDLE_SIZES: &[(&\'static str, usize, usize)] = &[')
        for ty in self.supported_types[VkType.HANDLE]:
            lines.append(
                f'    ("{ty.name}", core::mem::size_of::<{ty.name}>(), core::mem::align_of::<{ty.name}>()),'
            )
        for scalar in (
            'VkResult',
            'VkStructureType',
            'VkFormat',
            'VkBool32',
            'VkFlags',
            'VkFlags64',
            'VkDeviceSize',
        ):
            lines.append(
                f'    ("{scalar}", core::mem::size_of::<{scalar}>(), core::mem::align_of::<{scalar}>()),'
            )
        lines.append('];')
        lines.append('')
        return '\n'.join(lines)

    # ------------------------------------------------------------------
    # Mesa guest C protocol header generator (100% wire-exact with Rust)
    # ------------------------------------------------------------------

    def _c_len_expr(self, parent_ty, expr: str, prefix: str) -> str:
        s = expr.strip()
        if s.isdigit():
            return s
        if '][' in s:
            parts = [p.strip() for p in s.split('][')]
            return f'({" * ".join(parts)})'
        vars_found = parent_ty.find_variables(s)
        if not vars_found:
            return s
        vref = f'{prefix}{s}'
        if vars_found[-1].ty.is_pointer():
            return f'({vref} ? *{vref} : 0)'
        return vref

    def _c_type_codec_name(self, ty_base) -> str:
        VkType = self.vkxml.VkType
        if ty_base.category == VkType.BITMASK:
            return ty_base.typedef.name if ty_base.typedef else 'VkFlags'
        return ty_base.name

    def _c_emit_var(self, mode: str, parent_ty, var, prefix: str, validity: int, indent: str) -> list[str]:
        """Emit C sizeof/encode/decode for one struct member or command param.
        mode in ('sizeof', 'encode', 'decode').
        """
        VkType = self.vkxml.VkType
        lines = []
        vref = f'{prefix}{var.name}'

        if not self.is_serializable(var):
            assert var.maybe_null()
            if mode == 'sizeof':
                lines.append(f'{indent}size += vn_sizeof_simple_pointer({vref});')
                lines.append(f'{indent}if ({vref}) assert(false);')
            elif mode == 'encode':
                lines.append(f'{indent}if (vn_encode_simple_pointer(enc, {vref})) assert(false);')
            elif mode == 'decode':
                lines.append(f'{indent}if (vn_decode_simple_pointer(dec)) assert(false);')
            return lines

        loop_exprs = []
        if 'wa_require_static_len' not in var.attrs and 'len_exprs' in var.attrs:
            for e in var.attrs['len_exprs']:
                loop_exprs.append(('dyn', e))
        elif var.ty.is_static_array():
            loop_exprs.append(('static', var.ty.static_array_size()))

        unrolled_expr = None
        if loop_exprs and var.ty.base.category in (VkType.DEFAULT, VkType.BASETYPE, VkType.ENUM):
            unrolled_expr = loop_exprs.pop()

        base = var.ty.base
        cname = 'blob' if var.is_blob() else self._c_type_codec_name(base)

        def emit_leaf(ptr_expr: str, count_expr: str | None, pad: str) -> list[str]:
            if validity == 1:
                return []
            if unrolled_expr is not None:
                if base.category == VkType.ENUM:
                    if mode == 'sizeof':
                        return [f'{pad}size += vn_sizeof_int32_t_array((const int32_t *)({ptr_expr}), {count_expr});']
                    if mode == 'encode':
                        return [f'{pad}vn_encode_int32_t_array(enc, (const int32_t *)({ptr_expr}), {count_expr});']
                    return [f'{pad}vn_decode_int32_t_array(dec, (int32_t *)({ptr_expr}), {count_expr});']
                if mode == 'sizeof':
                    return [f'{pad}size += vn_sizeof_{cname}_array(({ptr_expr}), {count_expr});']
                if mode == 'encode':
                    return [f'{pad}vn_encode_{cname}_array(enc, ({ptr_expr}), {count_expr});']
                return [f'{pad}vn_decode_{cname}_array(dec, ({ptr_expr}), {count_expr});']
            sfx = '_partial' if (validity == 2 and base.category == VkType.STRUCT) else ''
            if mode == 'sizeof':
                return [f'{pad}size += vn_sizeof_{cname}{sfx}({ptr_expr});']
            if mode == 'encode':
                return [f'{pad}vn_encode_{cname}{sfx}(enc, {ptr_expr});']
            return [f'{pad}vn_decode_{cname}(dec, {ptr_expr});']

        # Dynamic array pointer
        if var.is_dynamic_array():
            assert len(loop_exprs) <= 1
            _, expr0 = loop_exprs[0] if loop_exprs else unrolled_expr
            c_cnt = self._c_len_expr(parent_ty, expr0, prefix)
            if mode == 'decode':
                lines.append(f'{indent}if (vn_peek_array_size(dec)) {{')
                ind = indent + '    '
                if loop_exprs:
                    lines.append(f'{ind}const uint32_t iter_count = vn_decode_array_size(dec, {c_cnt});')
                    lines.append(f'{ind}for (uint32_t i = 0; i < iter_count; i++) {{')
                    lines.extend(emit_leaf(f'&({vref})[i]', None, ind + '    '))
                    lines.append(f'{ind}}}')
                else:
                    lines.append(f'{ind}const uint32_t array_size = vn_decode_array_size(dec, {c_cnt});')
                    lines.extend(emit_leaf(vref, 'array_size', ind))
                lines.append(f'{indent}}} else {{')
                lines.append(f'{ind}vn_decode_array_size_unchecked(dec);')
                lines.append(f'{indent}}}')
            else:
                lines.append(f'{indent}if ({vref}) {{')
                ind = indent + '    '
                if mode == 'sizeof':
                    lines.append(f'{ind}size += vn_sizeof_array_size({c_cnt});')
                else:
                    lines.append(f'{ind}vn_encode_array_size(enc, {c_cnt});')
                if loop_exprs:
                    lines.append(f'{ind}for (uint32_t i = 0; i < ({c_cnt}); i++) {{')
                    lines.extend(emit_leaf(f'&({vref})[i]', None, ind + '    '))
                    lines.append(f'{ind}}}')
                else:
                    lines.extend(emit_leaf(vref, c_cnt, ind))
                lines.append(f'{indent}}} else {{')
                if mode == 'sizeof':
                    lines.append(f'{ind}size += vn_sizeof_array_size(0);')
                else:
                    lines.append(f'{ind}vn_encode_array_size(enc, 0);')
                lines.append(f'{indent}}}')
            return lines

        # Single pointer
        if var.ty.is_pointer():
            if mode == 'sizeof':
                lines.append(f'{indent}size += vn_sizeof_simple_pointer({vref});')
                lines.append(f'{indent}if ({vref}) {{')
                lines.extend(emit_leaf(vref, None, indent + '    '))
                lines.append(f'{indent}}}')
            elif mode == 'encode':
                lines.append(f'{indent}if (vn_encode_simple_pointer(enc, {vref})) {{')
                lines.extend(emit_leaf(vref, None, indent + '    '))
                lines.append(f'{indent}}}')
            else:
                lines.append(f'{indent}if (vn_decode_simple_pointer(dec)) {{')
                lines.extend(emit_leaf(vref, None, indent + '    '))
                lines.append(f'{indent}}}')
            return lines

        # Static 1D or 2D array
        if loop_exprs or unrolled_expr is not None:
            if validity == 1:
                return lines
            _, dim = unrolled_expr if unrolled_expr is not None else loop_exprs[0]
            c_cnt = self._c_len_expr(parent_ty, dim, prefix)
            is_2d = '][' in dim
            ptr_cast = f'({("const " if mode != "decode" else "")}{base.name} *)({vref})' if is_2d else vref
            if mode == 'sizeof':
                lines.append(f'{indent}size += vn_sizeof_array_size({c_cnt});')
            elif mode == 'encode':
                lines.append(f'{indent}vn_encode_array_size(enc, {c_cnt});')
            else:
                lines.append(f'{indent}const uint32_t array_size_{var.name} = vn_decode_array_size(dec, {c_cnt});')
            if unrolled_expr is not None:
                cnt_arg = f'array_size_{var.name}' if mode == 'decode' else c_cnt
                lines.extend(emit_leaf(ptr_cast, cnt_arg, indent))
            else:
                cnt_arg = f'array_size_{var.name}' if mode == 'decode' else c_cnt
                lines.append(f'{indent}for (uint32_t i = 0; i < ({cnt_arg}); i++) {{')
                lines.extend(emit_leaf(f'&({vref})[i]', None, indent + '    '))
                lines.append(f'{indent}}}')
            return lines

        # Plain scalar / handle / struct
        if validity == 1:
            return lines
        lines.extend(emit_leaf(f'&({vref})', None, indent))
        return lines

    def _collect_video_types(self):
        VkType = self.vkxml.VkType
        video_exts = [e for e in self.reg.extensions if e.name in VVV_VIDEO_EXTENSIONS]
        video_cmds = []
        seed_types = []
        for ext in video_exts:
            for ty in ext.types:
                seed_types.append(ty)
                if ty.category == VkType.COMMAND and ty not in video_cmds:
                    video_cmds.append(ty)

        # Collect dependency-ordered types strictly owned by video extensions or StdVideo*
        existing_core = {
            'VkExtent2D', 'VkOffset2D', 'VkComponentMapping',
            'VkExtensionProperties', 'VkMemoryRequirements',
            'VkStructureType', 'VkFormat', 'VkImageType', 'VkImageTiling',
            'VkResult', 'VkBool32', 'VkFlags', 'VkFlags64', 'VkDeviceSize',
            'VkPhysicalDevice', 'VkDevice', 'VkCommandBuffer', 'VkBuffer',
            'VkDeviceMemory', 'VkImageView', 'VkQueryPool',
            'VkAllocationCallbacks',
        }
        ordered = []
        visited = set()

        def visit(ty):
            b = ty.base
            if b in visited or b.category in (VkType.INCLUDE, VkType.DEFINE, VkType.DEFAULT, VkType.FUNCPOINTER):
                return
            if b.name in existing_core:
                return
            visited.add(b)
            if b.category == VkType.COMMAND:
                for v in b.variables:
                    visit(v.ty)
            elif b.category in (VkType.STRUCT, VkType.UNION):
                for v in b.variables:
                    if not v.is_p_next():
                        visit(v.ty)
                # Visit chained pNext structs so their _self helpers are declared before parent _pnext
                next_tys, _ = self.get_chain(b)
                for nt in next_tys:
                    visit(nt)
            ordered.append(b)

        for s in seed_types:
            visit(s)
        for s in self.std_video_types:
            visit(s)

        handles = [t for t in ordered if t.category == VkType.HANDLE]
        enums = [t for t in ordered if t.category == VkType.ENUM]
        structs = [t for t in ordered if t.category == VkType.STRUCT]
        return handles, enums, structs, video_cmds

    def emit_mesa_video_structs_header(self) -> str:
        handles, enums, structs, _ = self._collect_video_types()
        lines = [
            '/* Generated by vvv/crates/venus-renderer/gen/gen_venus.py — do not edit manually. */',
            '#ifndef VN_PROTOCOL_DRIVER_VIDEO_STRUCTS_H',
            '#define VN_PROTOCOL_DRIVER_VIDEO_STRUCTS_H',
            '',
            '#include "vn_protocol_driver_handles.h"',
            '',
            '/* Additional primitive wire helpers required by StdVideo* structs */',
            'static inline size_t vn_sizeof_int8_t(const int8_t *val) { assert(sizeof(*val) == 1); return 4; }',
            'static inline void vn_encode_int8_t(struct vn_cs_encoder *enc, const int8_t *val) { vn_encode(enc, 4, val, sizeof(*val)); }',
            'static inline void vn_decode_int8_t(struct vn_cs_decoder *dec, int8_t *val) { vn_decode(dec, 4, val, sizeof(*val)); }',
            'static inline size_t vn_sizeof_int8_t_array(const int8_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; return (sz + 3) & ~(size_t)3; }',
            'static inline void vn_encode_int8_t_array(struct vn_cs_encoder *enc, const int8_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; vn_encode(enc, (sz + 3) & ~(size_t)3, val, sz); }',
            'static inline void vn_decode_int8_t_array(struct vn_cs_decoder *dec, int8_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; vn_decode(dec, (sz + 3) & ~(size_t)3, val, sz); }',
            '',
            'static inline size_t vn_sizeof_int16_t(const int16_t *val) { assert(sizeof(*val) == 2); return 4; }',
            'static inline void vn_encode_int16_t(struct vn_cs_encoder *enc, const int16_t *val) { vn_encode(enc, 4, val, sizeof(*val)); }',
            'static inline void vn_decode_int16_t(struct vn_cs_decoder *dec, int16_t *val) { vn_decode(dec, 4, val, sizeof(*val)); }',
            'static inline size_t vn_sizeof_int16_t_array(const int16_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; return (sz + 3) & ~(size_t)3; }',
            'static inline void vn_encode_int16_t_array(struct vn_cs_encoder *enc, const int16_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; vn_encode(enc, (sz + 3) & ~(size_t)3, val, sz); }',
            'static inline void vn_decode_int16_t_array(struct vn_cs_decoder *dec, int16_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; vn_decode(dec, (sz + 3) & ~(size_t)3, val, sz); }',
            '',
            'static inline size_t vn_sizeof_uint16_t_array(const uint16_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; return (sz + 3) & ~(size_t)3; }',
            'static inline void vn_encode_uint16_t_array(struct vn_cs_encoder *enc, const uint16_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; vn_encode(enc, (sz + 3) & ~(size_t)3, val, sz); }',
            'static inline void vn_decode_uint16_t_array(struct vn_cs_decoder *dec, uint16_t *val, uint32_t count) { const size_t sz = sizeof(*val) * count; vn_decode(dec, (sz + 3) & ~(size_t)3, val, sz); }',
            '',
        ]

        # Video Handles
        for h in handles:
            ot = h.attrs['c_objtype']
            lines.append(f'/* handle {h.name} */')
            lines.append(f'static inline size_t vn_sizeof_{h.name}(const {h.name} *val) {{ return sizeof(uint64_t); }}')
            lines.append(f'static inline void vn_encode_{h.name}(struct vn_cs_encoder *enc, const {h.name} *val) {{')
            lines.append(f'    const uint64_t id = vn_cs_handle_load_id((const void **)val, {ot});')
            lines.append('    vn_encode_uint64_t(enc, &id);')
            lines.append('}')
            lines.append(f'static inline void vn_decode_{h.name}(struct vn_cs_decoder *dec, {h.name} *val) {{')
            lines.append('    uint64_t id;')
            lines.append('    vn_decode_uint64_t(dec, &id);')
            lines.append(f'    vn_cs_handle_store_id((void **)val, id, {ot});')
            lines.append('}')
            lines.append('')

        # Video & StdVideo Enums (all 32-bit int32_t on wire)
        for e in enums:
            lines.append(f'static inline size_t vn_sizeof_{e.name}(const {e.name} *val) {{ return vn_sizeof_int32_t((const int32_t *)val); }}')
            lines.append(f'static inline void vn_encode_{e.name}(struct vn_cs_encoder *enc, const {e.name} *val) {{ vn_encode_int32_t(enc, (const int32_t *)val); }}')
            lines.append(f'static inline void vn_decode_{e.name}(struct vn_cs_decoder *dec, {e.name} *val) {{ vn_decode_int32_t(dec, (int32_t *)val); }}')
        lines.append('')

        # Forward declarations for any chained structs
        for st in structs:
            if st.s_type:
                need_full_enc = not ('need_partial' in st.attrs and 'need_decode' not in st.attrs)
                lines.append(f'static inline size_t vn_sizeof_{st.name}_self(const {st.name} *val);')
                if need_full_enc:
                    lines.append(f'static inline void vn_encode_{st.name}_self(struct vn_cs_encoder *enc, const {st.name} *val);')
                if 'need_partial' in st.attrs:
                    lines.append(f'static inline size_t vn_sizeof_{st.name}_self_partial(const {st.name} *val);')
                    lines.append(f'static inline void vn_encode_{st.name}_self_partial(struct vn_cs_encoder *enc, const {st.name} *val);')
                    lines.append(f'static inline void vn_decode_{st.name}_self(struct vn_cs_decoder *dec, {st.name} *val);')
        lines.append('')

        # Struct codecs
        for st in structs:
            lines.append(f'/* struct {st.name} */')
            if st.attrs.get('bitfield_u32'):
                lines.append(f'static inline size_t vn_sizeof_{st.name}(const {st.name} *val) {{ return sizeof(uint32_t); }}')
                lines.append(f'static inline void vn_encode_{st.name}(struct vn_cs_encoder *enc, const {st.name} *val) {{')
                lines.append('    uint32_t raw = 0;')
                lines.append('    memcpy(&raw, val, sizeof(raw));')
                lines.append('    vn_encode_uint32_t(enc, &raw);')
                lines.append('}')
                lines.append(f'static inline void vn_decode_{st.name}(struct vn_cs_decoder *dec, {st.name} *val) {{')
                lines.append('    uint32_t raw = 0;')
                lines.append('    vn_decode_uint32_t(dec, &raw);')
                lines.append('    memcpy(val, &raw, sizeof(raw));')
                lines.append('}')
                lines.append('')
                continue

            if not st.s_type:
                # Plain struct (e.g. StdVideo*)
                lines.append(f'static inline size_t vn_sizeof_{st.name}(const {st.name} *val) {{')
                lines.append('    size_t size = 0;')
                for v in st.variables:
                    lines.extend(self._c_emit_var('sizeof', st, v, 'val->', 0, '    '))
                lines.append('    return size;')
                lines.append('}')
                lines.append(f'static inline void vn_encode_{st.name}(struct vn_cs_encoder *enc, const {st.name} *val) {{')
                for v in st.variables:
                    lines.extend(self._c_emit_var('encode', st, v, 'val->', 0, '    '))
                lines.append('}')
                # Quality-level replies include inline QP structs without sType.
                if 'need_partial' in st.attrs:
                    lines.append(f'static inline size_t vn_sizeof_{st.name}_partial(const {st.name} *val) {{')
                    lines.append('    size_t size = 0;')
                    for v in st.variables:
                        vm = self._get_variable_validity(st, v, False)
                        lines.extend(self._c_emit_var('sizeof', st, v, 'val->', vm, '    '))
                    lines.append('    return size;')
                    lines.append('}')
                    lines.append(f'static inline void vn_encode_{st.name}_partial(struct vn_cs_encoder *enc, const {st.name} *val) {{')
                    for v in st.variables:
                        vm = self._get_variable_validity(st, v, False)
                        lines.extend(self._c_emit_var('encode', st, v, 'val->', vm, '    '))
                    lines.append('}')
                    lines.append(f'static inline void vn_decode_{st.name}(struct vn_cs_decoder *dec, {st.name} *val) {{')
                    for v in st.variables:
                        lines.extend(self._c_emit_var('decode', st, v, 'val->', 0, '    '))
                    lines.append('}')
                lines.append('')
                continue

            # Chained Vulkan struct (sType + pNext + fields)
            next_types, _ = self.get_chain(st)
            # sizeof/encode full
            lines.append(f'static inline size_t vn_sizeof_{st.name}_pnext(const void *val) {{')
            if next_types:
                lines.append('    const VkBaseInStructure *pnext = (const VkBaseInStructure *)val;')
                lines.append('    size_t size = 0;')
                lines.append('    while (pnext) {')
                lines.append('        switch ((int32_t)pnext->sType) {')
                for nt in next_types:
                    lines.append(f'        case {nt.s_type}:')
                    lines.append('            size += vn_sizeof_simple_pointer(pnext);')
                    lines.append('            size += vn_sizeof_VkStructureType(&pnext->sType);')
                    lines.append(f'            size += vn_sizeof_{st.name}_pnext(((const {nt.name} *)pnext)->pNext);')
                    lines.append(f'            size += vn_sizeof_{nt.name}_self((const {nt.name} *)pnext);')
                    lines.append('            return size;')
                lines.append('        default: break;')
                lines.append('        }')
                lines.append('        pnext = pnext->pNext;')
                lines.append('    }')
                lines.append('    return vn_sizeof_simple_pointer(NULL);')
            else:
                lines.append('    return vn_sizeof_simple_pointer(NULL);')
            lines.append('}')

            lines.append(f'static inline size_t vn_sizeof_{st.name}_self(const {st.name} *val) {{')
            lines.append('    size_t size = 0;')
            for v in st.variables[2:]:
                lines.extend(self._c_emit_var('sizeof', st, v, 'val->', 0, '    '))
            lines.append('    return size;')
            lines.append('}')

            lines.append(f'static inline size_t vn_sizeof_{st.name}(const {st.name} *val) {{')
            lines.append('    size_t size = 0;')
            lines.append('    size += vn_sizeof_VkStructureType(&val->sType);')
            lines.append(f'    size += vn_sizeof_{st.name}_pnext(val->pNext);')
            lines.append(f'    size += vn_sizeof_{st.name}_self(val);')
            lines.append('    return size;')
            lines.append('}')

            need_full_enc = not ('need_partial' in st.attrs and 'need_decode' not in st.attrs)
            if need_full_enc:
                lines.append(f'static inline void vn_encode_{st.name}_pnext(struct vn_cs_encoder *enc, const void *val) {{')
                if next_types:
                    lines.append('    const VkBaseInStructure *pnext = (const VkBaseInStructure *)val;')
                    lines.append('    while (pnext) {')
                    lines.append('        switch ((int32_t)pnext->sType) {')
                    for nt in next_types:
                        lines.append(f'        case {nt.s_type}:')
                        lines.append('            vn_encode_simple_pointer(enc, pnext);')
                        lines.append('            vn_encode_VkStructureType(enc, &pnext->sType);')
                        lines.append(f'            vn_encode_{st.name}_pnext(enc, ((const {nt.name} *)pnext)->pNext);')
                        lines.append(f'            vn_encode_{nt.name}_self(enc, (const {nt.name} *)pnext);')
                        lines.append('            return;')
                    lines.append('        default: break;')
                    lines.append('        }')
                    lines.append('        pnext = pnext->pNext;')
                    lines.append('    }')
                    lines.append('    vn_encode_simple_pointer(enc, NULL);')
                else:
                    lines.append('    vn_encode_simple_pointer(enc, NULL);')
                lines.append('}')

                lines.append(f'static inline void vn_encode_{st.name}_self(struct vn_cs_encoder *enc, const {st.name} *val) {{')
                for v in st.variables[2:]:
                    lines.extend(self._c_emit_var('encode', st, v, 'val->', 0, '    '))
                lines.append('}')

                lines.append(f'static inline void vn_encode_{st.name}(struct vn_cs_encoder *enc, const {st.name} *val) {{')
                lines.append(f'    assert(val->sType == {st.s_type});')
                lines.append(f'    vn_encode_VkStructureType(enc, &(VkStructureType){{ {st.s_type} }});')
                lines.append(f'    vn_encode_{st.name}_pnext(enc, val->pNext);')
                lines.append(f'    vn_encode_{st.name}_self(enc, val);')
                lines.append('}')

            # Partial & decode for output structs
            if 'need_partial' in st.attrs:
                lines.append(f'static inline size_t vn_sizeof_{st.name}_pnext_partial(const void *val) {{')
                if next_types:
                    lines.append('    const VkBaseInStructure *pnext = (const VkBaseInStructure *)val;')
                    lines.append('    size_t size = 0;')
                    lines.append('    while (pnext) {')
                    lines.append('        switch ((int32_t)pnext->sType) {')
                    for nt in next_types:
                        lines.append(f'        case {nt.s_type}:')
                        lines.append('            size += vn_sizeof_simple_pointer(pnext);')
                        lines.append('            size += vn_sizeof_VkStructureType(&pnext->sType);')
                        lines.append(f'            size += vn_sizeof_{st.name}_pnext_partial(((const {nt.name} *)pnext)->pNext);')
                        lines.append(f'            size += vn_sizeof_{nt.name}_self_partial((const {nt.name} *)pnext);')
                        lines.append('            return size;')
                    lines.append('        default: break;')
                    lines.append('        }')
                    lines.append('        pnext = pnext->pNext;')
                    lines.append('    }')
                    lines.append('    return vn_sizeof_simple_pointer(NULL);')
                else:
                    lines.append('    return vn_sizeof_simple_pointer(NULL);')
                lines.append('}')

                lines.append(f'static inline size_t vn_sizeof_{st.name}_self_partial(const {st.name} *val) {{')
                lines.append('    size_t size = 0;')
                for v in st.variables[2:]:
                    vm = self._get_variable_validity(st, v, False)
                    lines.extend(self._c_emit_var('sizeof', st, v, 'val->', vm, '    '))
                lines.append('    return size;')
                lines.append('}')

                lines.append(f'static inline size_t vn_sizeof_{st.name}_partial(const {st.name} *val) {{')
                lines.append('    size_t size = 0;')
                lines.append('    size += vn_sizeof_VkStructureType(&val->sType);')
                lines.append(f'    size += vn_sizeof_{st.name}_pnext_partial(val->pNext);')
                lines.append(f'    size += vn_sizeof_{st.name}_self_partial(val);')
                lines.append('    return size;')
                lines.append('}')

                lines.append(f'static inline void vn_encode_{st.name}_pnext_partial(struct vn_cs_encoder *enc, const void *val) {{')
                if next_types:
                    lines.append('    const VkBaseInStructure *pnext = (const VkBaseInStructure *)val;')
                    lines.append('    while (pnext) {')
                    lines.append('        switch ((int32_t)pnext->sType) {')
                    for nt in next_types:
                        lines.append(f'        case {nt.s_type}:')
                        lines.append('            vn_encode_simple_pointer(enc, pnext);')
                        lines.append('            vn_encode_VkStructureType(enc, &pnext->sType);')
                        lines.append(f'            vn_encode_{st.name}_pnext_partial(enc, ((const {nt.name} *)pnext)->pNext);')
                        lines.append(f'            vn_encode_{nt.name}_self_partial(enc, (const {nt.name} *)pnext);')
                        lines.append('            return;')
                    lines.append('        default: break;')
                    lines.append('        }')
                    lines.append('        pnext = pnext->pNext;')
                    lines.append('    }')
                    lines.append('    vn_encode_simple_pointer(enc, NULL);')
                else:
                    lines.append('    vn_encode_simple_pointer(enc, NULL);')
                lines.append('}')

                lines.append(f'static inline void vn_encode_{st.name}_self_partial(struct vn_cs_encoder *enc, const {st.name} *val) {{')
                for v in st.variables[2:]:
                    vm = self._get_variable_validity(st, v, False)
                    lines.extend(self._c_emit_var('encode', st, v, 'val->', vm, '    '))
                lines.append('}')

                lines.append(f'static inline void vn_encode_{st.name}_partial(struct vn_cs_encoder *enc, const {st.name} *val) {{')
                lines.append(f'    assert(val->sType == {st.s_type});')
                lines.append(f'    vn_encode_VkStructureType(enc, &(VkStructureType){{ {st.s_type} }});')
                lines.append(f'    vn_encode_{st.name}_pnext_partial(enc, val->pNext);')
                lines.append(f'    vn_encode_{st.name}_self_partial(enc, val);')
                lines.append('}')

                # decode reply
                lines.append(f'static inline void vn_decode_{st.name}_pnext(struct vn_cs_decoder *dec, const void *val) {{')
                if next_types:
                    lines.append('    VkBaseOutStructure *pnext = (VkBaseOutStructure *)val;')
                    lines.append('    VkStructureType stype;')
                    lines.append('    if (!vn_decode_simple_pointer(dec)) return;')
                    lines.append('    vn_decode_VkStructureType(dec, &stype);')
                    lines.append('    while (true) {')
                    lines.append('        assert(pnext);')
                    lines.append('        if (pnext->sType == stype) break;')
                    lines.append('        pnext = pnext->pNext;')
                    lines.append('    }')
                    lines.append('    switch ((int32_t)pnext->sType) {')
                    for nt in next_types:
                        lines.append(f'    case {nt.s_type}:')
                        lines.append(f'        vn_decode_{st.name}_pnext(dec, (({nt.name} *)pnext)->pNext);')
                        lines.append(f'        vn_decode_{nt.name}_self(dec, ({nt.name} *)pnext);')
                        lines.append('        break;')
                    lines.append('    default: assert(false); break;')
                    lines.append('    }')
                else:
                    lines.append('    if (vn_decode_simple_pointer(dec)) assert(false);')
                lines.append('}')

                lines.append(f'static inline void vn_decode_{st.name}_self(struct vn_cs_decoder *dec, {st.name} *val) {{')
                for v in st.variables[2:]:
                    lines.extend(self._c_emit_var('decode', st, v, 'val->', 0, '    '))
                lines.append('}')

                lines.append(f'static inline void vn_decode_{st.name}(struct vn_cs_decoder *dec, {st.name} *val) {{')
                lines.append('    VkStructureType stype;')
                lines.append('    vn_decode_VkStructureType(dec, &stype);')
                lines.append(f'    assert(stype == {st.s_type});')
                lines.append('    assert(val->sType == stype);')
                lines.append(f'    vn_decode_{st.name}_pnext(dec, val->pNext);')
                lines.append(f'    vn_decode_{st.name}_self(dec, val);')
                lines.append('}')
            lines.append('')

        lines.append('#endif /* VN_PROTOCOL_DRIVER_VIDEO_STRUCTS_H */')
        lines.append('')
        return '\n'.join(lines)

    def emit_mesa_video_commands_header(self) -> str:
        _, _, _, video_cmds = self._collect_video_types()
        lines = [
            '/* Generated by vvv/crates/venus-renderer/gen/gen_venus.py — do not edit manually. */',
            '#ifndef VN_PROTOCOL_DRIVER_VIDEO_H',
            '#define VN_PROTOCOL_DRIVER_VIDEO_H',
            '',
            '#include "vn_ring.h"',
            '#include "vn_protocol_driver_structs.h"',
            '',
        ]

        for cmd in video_cmds:
            params_c = cmd.c_func_params()
            args_c = cmd.c_func_args()
            ret_c = cmd.c_func_ret()
            ctype = cmd.attrs['c_type']

            # sizeof request
            lines.append(f'static inline size_t vn_sizeof_{cmd.name}({params_c}) {{')
            lines.append(f'    const VkCommandTypeEXT cmd_type = {ctype};')
            lines.append('    const VkFlags cmd_flags = 0;')
            lines.append('    size_t size = vn_sizeof_VkCommandTypeEXT(&cmd_type) + vn_sizeof_VkFlags(&cmd_flags);')
            for v in cmd.variables:
                vm = self._get_variable_validity(cmd, v, 'var_in' in v.attrs)
                lines.extend(self._c_emit_var('sizeof', cmd, v, '', vm, '    '))
            lines.append('    return size;')
            lines.append('}')

            # encode request
            lines.append(f'static inline void vn_encode_{cmd.name}(struct vn_cs_encoder *enc, VkCommandFlagsEXT cmd_flags, {params_c}) {{')
            lines.append(f'    const VkCommandTypeEXT cmd_type = {ctype};')
            lines.append('    vn_encode_VkCommandTypeEXT(enc, &cmd_type);')
            lines.append('    vn_encode_VkFlags(enc, &cmd_flags);')
            for v in cmd.variables:
                vm = self._get_variable_validity(cmd, v, 'var_in' in v.attrs)
                lines.extend(self._c_emit_var('encode', cmd, v, '', vm, '    '))
            lines.append('}')

            # sizeof reply
            lines.append(f'static inline size_t vn_sizeof_{cmd.name}_reply({params_c}) {{')
            lines.append(f'    const VkCommandTypeEXT cmd_type = {ctype};')
            lines.append('    size_t size = vn_sizeof_VkCommandTypeEXT(&cmd_type);')
            if cmd.ret:
                lines.append(f'    {ret_c} ret;')
                lines.append(f'    size += vn_sizeof_{ret_c}(&ret);')
            for v in cmd.variables:
                if 'var_out' in v.attrs:
                    lines.extend(self._c_emit_var('sizeof', cmd, v, '', 0, '    '))
            lines.append('    return size;')
            lines.append('}')

            # decode reply
            lines.append(f'static inline {ret_c} vn_decode_{cmd.name}_reply(struct vn_cs_decoder *dec, {params_c}) {{')
            lines.append('    VkCommandTypeEXT command_type;')
            lines.append('    vn_decode_VkCommandTypeEXT(dec, &command_type);')
            lines.append(f'    assert(command_type == {ctype});')
            if cmd.ret:
                lines.append(f'    {ret_c} ret;')
                lines.append(f'    vn_decode_{ret_c}(dec, &ret);')
            for v in cmd.variables:
                if 'var_out' in v.attrs:
                    lines.extend(self._c_emit_var('decode', cmd, v, '', 0, '    '))
            if cmd.ret:
                lines.append('    return ret;')
            lines.append('}')

            if not cmd.name.startswith('vkCmd'):
                # vn_submit_*
                lines.append(f'static inline void vn_submit_{cmd.name}(struct vn_ring *vn_ring, VkCommandFlagsEXT cmd_flags, {params_c}, struct vn_ring_submit_command *submit) {{')
                lines.append('    uint8_t local_cmd_data[VN_SUBMIT_LOCAL_CMD_SIZE];')
                lines.append('    void *cmd_data = local_cmd_data;')
                lines.append(f'    size_t cmd_size = vn_sizeof_{cmd.name}({args_c});')
                lines.append('    if (cmd_size > sizeof(local_cmd_data)) {')
                lines.append('        cmd_data = malloc(cmd_size);')
                lines.append('        if (!cmd_data) cmd_size = 0;')
                lines.append('    }')
                lines.append(f'    const size_t reply_size = (cmd_flags & VK_COMMAND_GENERATE_REPLY_BIT_EXT) ? vn_sizeof_{cmd.name}_reply({args_c}) : 0;')
                lines.append('    struct vn_cs_encoder *enc = vn_ring_submit_command_init(vn_ring, submit, cmd_data, cmd_size, reply_size);')
                lines.append('    if (cmd_size) {')
                lines.append(f'        vn_encode_{cmd.name}(enc, cmd_flags, {args_c});')
                lines.append('        vn_ring_submit_command(vn_ring, submit);')
                lines.append('        if (cmd_data != local_cmd_data) free(cmd_data);')
                lines.append('    }')
                lines.append('}')

                # vn_call_*
                lines.append(f'static inline {ret_c} vn_call_{cmd.name}(struct vn_ring *vn_ring, {params_c}) {{')
                lines.append('    VN_TRACE_FUNC();')
                lines.append('    struct vn_ring_submit_command submit;')
                lines.append(f'    vn_submit_{cmd.name}(vn_ring, VK_COMMAND_GENERATE_REPLY_BIT_EXT, {args_c}, &submit);')
                lines.append('    struct vn_cs_decoder *dec = vn_ring_get_command_reply(vn_ring, &submit);')
                lines.append('    if (dec) {')
                if cmd.ret:
                    lines.append(f'        const {ret_c} ret = vn_decode_{cmd.name}_reply(dec, {args_c});')
                    lines.append('        vn_ring_free_command_reply(vn_ring, &submit);')
                    lines.append('        return ret;')
                else:
                    lines.append(f'        vn_decode_{cmd.name}_reply(dec, {args_c});')
                    lines.append('        vn_ring_free_command_reply(vn_ring, &submit);')
                lines.append('    }')
                if cmd.ret:
                    lines.append('    return VK_ERROR_OUT_OF_HOST_MEMORY;')
                lines.append('}')

                # vn_async_*
                lines.append(f'static inline void vn_async_{cmd.name}(struct vn_ring *vn_ring, {params_c}) {{')
                lines.append('    struct vn_ring_submit_command submit;')
                lines.append(f'    vn_submit_{cmd.name}(vn_ring, 0, {args_c}, &submit);')
                lines.append('}')
            lines.append('')

        lines.append('#endif /* VN_PROTOCOL_DRIVER_VIDEO_H */')
        lines.append('')
        return '\n'.join(lines)


def deps_split(s: str, delimiter: str) -> list[str]:
    parts, cur, depth = [], [], 0
    for ch in s:
        if ch == '(':
            depth += 1
        elif ch == ')':
            depth -= 1
        if ch == delimiter and depth == 0:
            parts.append(''.join(cur).strip())
            cur = []
        else:
            cur.append(ch)
    if cur:
        parts.append(''.join(cur).strip())
    return parts


EXTRA_WIRE_ROOTS = (
    # Hand-written context/unit tests and integration tests/wire.rs
    'vn_encode_VkCommandStreamDescriptionMESA',
    'vn_encode_VkClearColorValue',
    'vn_encode_VkClearValue',
    'vn_encode_VkDrmFormatModifierPropertiesListEXT',
    'vn_encode_VkExtensionProperties',
    'vn_encode_VkHostAddressRangeEXT',
    'vn_encode_VkInstanceCreateInfo',
    'vn_encode_VkPhysicalDeviceProperties2',
    'vn_encode_VkVideoDecodeInfoKHR',
    'vn_encode_VkVideoSessionParametersCreateInfoKHR',
    'vn_decode_VkClearColorValue_temp',
    'vn_decode_VkClearValue_temp',
    'vn_decode_VkDrmFormatModifierPropertiesListEXT_temp',
    'vn_decode_VkExtensionProperties_temp',
    'vn_decode_VkHostAddressRangeEXT_temp',
    'vn_decode_VkInstanceCreateInfo_temp',
    'vn_decode_VkPhysicalDeviceGroupProperties_partial_temp',
    'vn_decode_VkPhysicalDeviceMemoryProperties_partial_temp',
    'vn_decode_VkPhysicalDeviceProperties2_temp',
    'vn_decode_VkVideoDecodeInfoKHR_temp',
    'vn_decode_VkVideoSessionParametersCreateInfoKHR_temp',
    'vn_replace_VkVideoDecodeInfoKHR_handle',
)

_FN_START_RE = re.compile(r'^(?:#\[inline\]\s*)?pub\s+unsafe\s+fn\s+(vn_(?:encode|decode|replace)_[A-Za-z0-9_]+)\b')
_VN_REF_RE = re.compile(r'\b(vn_(?:encode|decode|replace)_[A-Za-z0-9_]+)\b')


def prune_wire_structs(wire_structs: str, root_sources: list[str]) -> str:
    """Drop unreachable vn_encode_*/vn_decode_*/vn_replace_* functions from wire_structs.rs."""
    lines = wire_structs.splitlines(keepends=True)
    header_end = 0
    blocks: list[tuple[str, list[str]]] = []
    i = 0
    while i < len(lines):
        m = _FN_START_RE.match(lines[i])
        if not m:
            if not blocks:
                header_end = i + 1
            i += 1
            continue
        name = m.group(1)
        start = i
        depth = 0
        seen_brace = False
        while i < len(lines):
            for ch in lines[i]:
                if ch == '{':
                    depth += 1
                    seen_brace = True
                elif ch == '}':
                    depth -= 1
            i += 1
            if seen_brace and depth == 0:
                break
        while i < len(lines) and lines[i].strip() == '':
            i += 1
        blocks.append((name, lines[start:i]))

    defs = {name: ''.join(body) for name, body in blocks}
    reachable: set[str] = set(EXTRA_WIRE_ROOTS)
    for src in root_sources:
        reachable.update(_VN_REF_RE.findall(src))

    queue = [n for n in reachable if n in defs]
    visited = set(queue)
    while queue:
        cur = queue.pop()
        for ref in _VN_REF_RE.findall(defs[cur]):
            if ref in defs and ref not in visited:
                visited.add(ref)
                queue.append(ref)

    out = list(lines[:header_end])
    for name, body in blocks:
        if name in visited:
            out.extend(body)
    return ''.join(out)


def main():
    parser = argparse.ArgumentParser()
    root = Path(__file__).resolve().parents[3]
    parser.add_argument(
        '--venus-protocol-dir',
        type=Path,
        default=root / 'vendor/venus-protocol',
    )
    parser.add_argument(
        '--out-dir',
        type=Path,
        default=root / 'crates/venus-renderer/src/generated',
    )
    parser.add_argument(
        '--abi-out',
        type=Path,
        default=root / 'crates/venus-renderer/tests/common/abi_layouts.rs',
    )
    parser.add_argument(
        '--check',
        action='store_true',
        help='Verify generated files match disk without writing',
    )
    parser.add_argument(
        '--emit-mesa-video-dir',
        type=Path,
        default=None,
        help='Optional directory to emit Mesa C video protocol headers into',
    )
    args = parser.parse_args()

    sys.path.insert(0, str(args.venus_protocol_dir))
    import vkxml
    PatchVkXml.install(vkxml)

    gen = VenusGen(vkxml, args.venus_protocol_dir / 'xmls')

    if args.emit_mesa_video_dir is not None:
        args.emit_mesa_video_dir.mkdir(parents=True, exist_ok=True)
        structs_hdr = args.emit_mesa_video_dir / 'vn_protocol_driver_video_structs.h'
        cmds_hdr = args.emit_mesa_video_dir / 'vn_protocol_driver_video.h'
        structs_hdr.write_text(gen.emit_mesa_video_structs_header(), encoding='utf-8')
        cmds_hdr.write_text(gen.emit_mesa_video_commands_header(), encoding='utf-8')
        print(f'Emitted Mesa video protocol headers into {args.emit_mesa_video_dir}.')
        return

    wire_commands = gen.emit_wire_commands()
    passthrough = gen.emit_passthrough()
    wire_structs = prune_wire_structs(gen.emit_wire_structs(), [wire_commands, passthrough])

    outputs = {
        args.out_dir / 'mod.rs': gen.emit_mod(),
        args.out_dir / 'vk_sys.rs': gen.emit_vk_sys(),
        args.out_dir / 'info.rs': gen.emit_info(),
        args.out_dir / 'wire_structs.rs': wire_structs,
        args.out_dir / 'wire_commands.rs': wire_commands,
        args.out_dir / 'passthrough.rs': passthrough,
        args.abi_out: gen.emit_abi_layouts(),
    }

    if args.check:
        drifted = []
        for path, expected in outputs.items():
            if not path.is_file():
                drifted.append((path, '<missing>'))
                continue
            actual = path.read_text(encoding='utf-8')
            if actual != expected:
                diff_lines = list(difflib.unified_diff(
                    actual.splitlines(keepends=True),
                    expected.splitlines(keepends=True),
                    fromfile=str(path),
                    tofile=f'{path} (expected)',
                    n=2,
                ))
                drifted.append((path, ''.join(diff_lines[:40])))
        if drifted:
            for path, snippet in drifted:
                print(f'DRIFT: {path}\n{snippet}', file=sys.stderr)
            sys.exit(1)
        print(f'Verified {len(outputs)} generated Venus files match {args.venus_protocol_dir}.')
        return

    args.out_dir.mkdir(parents=True, exist_ok=True)
    args.abi_out.parent.mkdir(parents=True, exist_ok=True)
    for path, content in outputs.items():
        path.write_text(content, encoding='utf-8')

    VkType = vkxml.VkType
    serial_cmds = [c for c in gen.supported_types[VkType.COMMAND] if gen.is_serializable(c)]
    skipped_cmds = [c for c in gen.supported_types[VkType.COMMAND] if not gen.is_serializable(c)]
    serial_structs = gen._wire_struct_union_types()
    partial_structs = [t for t in serial_structs if 'need_partial' in t.attrs and t.might_contain_handle()]
    print(
        f'Generated Venus Rust modules in {args.out_dir} (+ {args.abi_out}):\n'
        f'  extensions={len(gen.extensions)} (max={gen.max_ext_number})\n'
        f'  handles={len(gen.supported_types[VkType.HANDLE])}\n'
        f'  commands={len(gen.supported_types[VkType.COMMAND])} (serializable={len(serial_cmds)}, skipped={len(skipped_cmds)})\n'
        f'  structs+unions={len(serial_structs)} (partial={len(partial_structs)})'
    )


if __name__ == '__main__':
    main()
