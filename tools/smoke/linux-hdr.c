// Fullscreen 1280x720 HDR10 pattern for the live_linux_hdr_hevc test.
// Use a Wayland session on the Venus test guest. See docs/linux-hdr.md.
#define VK_USE_PLATFORM_WAYLAND_KHR
#include <wayland-client.h>
#include <vulkan/vulkan.h>
#include "xdg-shell.h"
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#define VK(x)                                                                                      \
    do {                                                                                           \
        VkResult result = (x);                                                                     \
        if (result != VK_SUCCESS) {                                                                \
            fprintf(stderr, "line %d " #x " = %d\n", __LINE__, result);                            \
            exit(1);                                                                               \
        }                                                                                          \
    } while (0)
static struct wl_compositor *compositor;
static struct xdg_wm_base *shell;
static void add(void *p, struct wl_registry *reg, uint32_t id, const char *n, uint32_t v) {
    if (!strcmp(n, "wl_compositor"))
        compositor = wl_registry_bind(reg, id, &wl_compositor_interface, 4);
    if (!strcmp(n, "xdg_wm_base"))
        shell = wl_registry_bind(reg, id, &xdg_wm_base_interface, 1);
}
static void skip(void *p, struct wl_registry *reg, uint32_t id) {}
static void ping(void *p, struct xdg_wm_base *s, uint32_t i) { xdg_wm_base_pong(s, i); }
static int configured;
static void ack(void *p, struct xdg_surface *s, uint32_t i) {
    xdg_surface_ack_configure(s, i);
    configured = 1;
}
static void configure(void *data, struct xdg_toplevel *t, int32_t w, int32_t h,
                      struct wl_array *a) {}
static void done(void *p, struct xdg_toplevel *t) { exit(0); }
int main(void) {
    struct wl_display *wl = wl_display_connect(NULL);
    if (!wl) {
        fprintf(stderr, "Run in a Wayland session\n");
        return 2;
    }
    struct wl_registry *registry = wl_display_get_registry(wl);
    const struct wl_registry_listener listeners = {add, skip};
    wl_registry_add_listener(registry, &listeners, NULL);
    wl_display_roundtrip(wl);
    if (!compositor || !shell) {
        fprintf(stderr, "Missing Wayland compositor or xdg shell\n");
        return 2;
    }
    const struct xdg_wm_base_listener pings = {ping};
    xdg_wm_base_add_listener(shell, &pings, NULL);
    struct wl_surface *surface = wl_compositor_create_surface(compositor);
    struct xdg_surface *xdg_surface = xdg_wm_base_get_xdg_surface(shell, surface);
    const struct xdg_surface_listener acks = {ack};
    xdg_surface_add_listener(xdg_surface, &acks, NULL);
    struct xdg_toplevel *toplevel = xdg_surface_get_toplevel(xdg_surface);
    const struct xdg_toplevel_listener cfg = {configure, done};
    xdg_toplevel_add_listener(toplevel, &cfg, NULL);
    xdg_toplevel_set_fullscreen(toplevel, NULL);
    wl_surface_commit(surface);
    while (!configured) {
        if (wl_display_dispatch(wl) < 0)
            return 2;
    }

    const char *extensions[] = {"VK_KHR_surface", "VK_KHR_wayland_surface",
                                "VK_EXT_swapchain_colorspace"};
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
                             .apiVersion = VK_API_VERSION_1_3};
    VkInstanceCreateInfo instance_info = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
                                          .pApplicationInfo = &app,
                                          .enabledExtensionCount = 3,
                                          .ppEnabledExtensionNames = extensions};
    VkInstance instance;
    VK(vkCreateInstance(&instance_info, NULL, &instance));
    VkWaylandSurfaceCreateInfoKHR surface_info = {
        .sType = VK_STRUCTURE_TYPE_WAYLAND_SURFACE_CREATE_INFO_KHR,
        .display = wl,
        .surface = surface};
    VkSurfaceKHR vk_surface;
    VK(vkCreateWaylandSurfaceKHR(instance, &surface_info, NULL, &vk_surface));
    uint32_t count = 8;
    VkPhysicalDevice gpus[8], gpu = 0;
    VK(vkEnumeratePhysicalDevices(instance, &count, gpus));
    for (uint32_t j = 0; j < count; j++) {
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(gpus[j], &p);
        if (strstr(p.deviceName, "Venus"))
            gpu = gpus[j];
        fprintf(stderr, "GPU %s\n", p.deviceName);
    }
    if (!gpu) {
        fprintf(stderr, "No Venus device\n");
        return 3;
    }
    VkBool32 present;
    VK(vkGetPhysicalDeviceSurfaceSupportKHR(gpu, 0, vk_surface, &present));
    if (!present)
        return 3;
    VkSurfaceFormatKHR formats[512];
    count = 512;
    VK(vkGetPhysicalDeviceSurfaceFormatsKHR(gpu, vk_surface, &count, formats));
    VkFormat format = VK_FORMAT_UNDEFINED;
    for (uint32_t j = 0; j < count; j++)
        if (formats[j].colorSpace == VK_COLOR_SPACE_HDR10_ST2084_EXT &&
            (formats[j].format == VK_FORMAT_A2R10G10B10_UNORM_PACK32 ||
             formats[j].format == VK_FORMAT_A2B10G10R10_UNORM_PACK32))
            format = formats[j].format;
    fprintf(stderr, "HDR10 format %d, %d available\n", format, count);
    if (format == VK_FORMAT_UNDEFINED)
        return 4;

    // Venus exposes a universal queue at index zero.
    float priority = 1;
    VkDeviceQueueCreateInfo queue_info = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                                          .queueCount = 1,
                                          .pQueuePriorities = &priority};
    VkPhysicalDeviceDynamicRenderingFeatures rendering = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES,
        .dynamicRendering = 1};
    const char *device_extensions[] = {"VK_KHR_swapchain", "VK_EXT_hdr_metadata"};
    VkDeviceCreateInfo device_info = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
                                      .pNext = &rendering,
                                      .queueCreateInfoCount = 1,
                                      .pQueueCreateInfos = &queue_info,
                                      .enabledExtensionCount = 2,
                                      .ppEnabledExtensionNames = device_extensions};
    VkDevice device;
    VK(vkCreateDevice(gpu, &device_info, NULL, &device));
    VkQueue queue;
    vkGetDeviceQueue(device, 0, 0, &queue);

    VkSwapchainCreateInfoKHR swapchain_info = {.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR,
                                               .surface = vk_surface,
                                               .minImageCount = 4,
                                               .imageFormat = format,
                                               .imageColorSpace = VK_COLOR_SPACE_HDR10_ST2084_EXT,
                                               .imageExtent = {1280, 720},
                                               .imageArrayLayers = 1,
                                               .imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT,
                                               .preTransform =
                                                   VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR,
                                               .compositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR,
                                               .presentMode = VK_PRESENT_MODE_FIFO_KHR,
                                               .clipped = 1};
    VkSwapchainKHR swapchain;
    VK(vkCreateSwapchainKHR(device, &swapchain_info, NULL, &swapchain));
    VkImage images[16];
    count = 16;
    VK(vkGetSwapchainImagesKHR(device, swapchain, &count, images));
    VkFenceCreateInfo fence_info = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkFence fence;
    VK(vkCreateFence(device, &fence_info, NULL, &fence));
    uint32_t index;
    VK(vkAcquireNextImageKHR(device, swapchain, UINT64_MAX, 0, fence, &index));
    VK(vkWaitForFences(device, 1, &fence, 1, UINT64_MAX));

    // Declare the mastering range so KWin applies a consistent tone curve.
    VkHdrMetadataEXT meta = {.sType = VK_STRUCTURE_TYPE_HDR_METADATA_EXT,
                             .displayPrimaryRed = {.68f, .32f},
                             .displayPrimaryGreen = {.265f, .69f},
                             .displayPrimaryBlue = {.15f, .06f},
                             .whitePoint = {.3127f, .329f},
                             .minLuminance = .0002f,
                             .maxLuminance = 1000.f,
                             .maxContentLightLevel = 1000.f,
                             .maxFrameAverageLightLevel = 490.f};
    PFN_vkSetHdrMetadataEXT set_hdr =
        (PFN_vkSetHdrMetadataEXT)vkGetDeviceProcAddr(device, "vkSetHdrMetadataEXT");
    if (!set_hdr)
        return 5;
    set_hdr(device, 1, &swapchain, &meta);

    VkImageViewCreateInfo view_info = {.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                                       .image = images[index],
                                       .viewType = VK_IMAGE_VIEW_TYPE_2D,
                                       .format = format,
                                       .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    VkImageView view;
    VK(vkCreateImageView(device, &view_info, NULL, &view));

    VkCommandPoolCreateInfo pool_info = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    VkCommandPool pool;
    VK(vkCreateCommandPool(device, &pool_info, NULL, &pool));
    VkCommandBufferAllocateInfo allocation = {.sType =
                                                  VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                                              .commandPool = pool,
                                              .commandBufferCount = 1};
    VkCommandBuffer cmd;
    VK(vkAllocateCommandBuffers(device, &allocation, &cmd));
    VkCommandBufferBeginInfo begin = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    VK(vkBeginCommandBuffer(cmd, &begin));
    VkImageMemoryBarrier barrier = {.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                                    .image = images[index],
                                    .newLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                                    .subresourceRange = view_info.subresourceRange,
                                    .dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT};
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                         VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, 0, 0, NULL, 0, NULL, 1,
                         &barrier);
    VkRenderingAttachmentInfo attachment = {.sType = VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                                            .imageView = view,
                                            .imageLayout = barrier.newLayout,
                                            .loadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
                                            .storeOp = VK_ATTACHMENT_STORE_OP_STORE};
    VkRenderingInfo render_info = {.sType = VK_STRUCTURE_TYPE_RENDERING_INFO,
                                   .renderArea = {{0, 0}, {1280, 720}},
                                   .layerCount = 1,
                                   .colorAttachmentCount = 1,
                                   .pColorAttachments = &attachment};
    vkCmdBeginRendering(cmd, &render_info);
    // ST 2084 full-range values for 0, 100, 200, 500 and 1000 nits.
    const int codes[] = {0, 520, 592, 692, 769};
    for (int j = 0; j < 5; j++) {
        float v = codes[j] / 1023.f;
        VkClearAttachment clear = {.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                                   .clearValue.color.float32 = {v, v, v, 1}};
        VkClearRect rect = {.rect = {{256 * j, 0}, {256, 720}}, .layerCount = 1};
        vkCmdClearAttachments(cmd, 1, &clear, 1, &rect);
    }
    vkCmdEndRendering(cmd);
    barrier.srcAccessMask = barrier.dstAccessMask;
    barrier.dstAccessMask = 0;
    barrier.oldLayout = barrier.newLayout;
    barrier.newLayout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                         VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, NULL, 0, NULL, 1, &barrier);
    VK(vkEndCommandBuffer(cmd));
    VkSubmitInfo submit = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cmd};
    VK(vkQueueSubmit(queue, 1, &submit, 0));
    VK(vkQueueWaitIdle(queue));

    VkPresentInfoKHR presentation = {.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
                                     .swapchainCount = 1,
                                     .pSwapchains = &swapchain,
                                     .pImageIndices = &index};
    VK(vkQueuePresentKHR(queue, &presentation));
    wl_display_flush(wl);
    fprintf(stderr, "Displayed 0/100/200/500/1000\n");
    // Leave this surface visible until the test completes or the user closes it.
    while (wl_display_dispatch(wl) != -1) {
    }
}
