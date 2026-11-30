#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan_core.h>

#define CHECK(call) do { \
    VkResult result = (call); \
    if (result != VK_SUCCESS) { \
        fprintf(stderr, "%s returned %d\n", #call, result); \
        return 1; \
    } \
} while (0)

enum { LOCAL_SIZE = 32, GROUPS = 4, WORDS = LOCAL_SIZE * GROUPS };

static int read_shader(uint32_t *shader, size_t capacity, size_t *size)
{
    FILE *file = fopen("/smoke.spv", "rb");
    if (!file) {
        perror("/smoke.spv");
        return 1;
    }
    *size = fread(shader, 1, capacity, file);
    int failed = ferror(file) || !feof(file) || *size == 0 || *size % sizeof(*shader);
    fclose(file);
    return failed;
}

int main(void)
{
    VkInstance instance;
    CHECK(vkCreateInstance(&(VkInstanceCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &(VkApplicationInfo) {
            .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_1,
        },
    }, NULL, &instance));
    uint32_t count = 0;
    CHECK(vkEnumeratePhysicalDevices(instance, &count, NULL));
    if (count != 1) {
        fprintf(stderr, "Expected one Venus physical device, got %u\n", count);
        return 1;
    }
    VkPhysicalDevice physical;
    CHECK(vkEnumeratePhysicalDevices(instance, &count, &physical));
    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(physical, &props);
    printf("Guest Vulkan device: %s\n", props.deviceName);
    if (!strstr(props.deviceName, "Venus") || !strstr(props.deviceName, "llvmpipe"))
        return 1;

    printf("VVV_VK_DEVICE %08x %08x %08x\n",
           props.apiVersion, props.driverVersion, props.deviceType);
    CHECK(vkEnumerateDeviceExtensionProperties(physical, NULL, &count, NULL));
    VkExtensionProperties *extensions = calloc(count, sizeof(*extensions));
    if (!extensions)
        return 1;
    CHECK(vkEnumerateDeviceExtensionProperties(physical, NULL, &count, extensions));
    for (uint32_t index = 0; index < count; index++)
        printf("VVV_VK_EXTENSION %s %u\n", extensions[index].extensionName,
               extensions[index].specVersion);
    free(extensions);

    vkGetPhysicalDeviceQueueFamilyProperties(physical, &count, NULL);
    VkQueueFamilyProperties *families = calloc(count, sizeof(*families));
    if (!families)
        return 1;
    vkGetPhysicalDeviceQueueFamilyProperties(physical, &count, families);
    uint32_t family = 0;
    while (family < count && !(families[family].queueFlags & VK_QUEUE_COMPUTE_BIT))
        family++;
    free(families);
    if (family == count)
        return 1;

    VkDevice device;
    const float priority = 1.0f;
    CHECK(vkCreateDevice(physical, &(VkDeviceCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &(VkDeviceQueueCreateInfo) {
            .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            .queueFamilyIndex = family, .queueCount = 1, .pQueuePriorities = &priority,
        },
    }, NULL, &device));
    VkQueue queue;
    vkGetDeviceQueue(device, family, 0, &queue);

    VkBuffer buffer;
    CHECK(vkCreateBuffer(device, &(VkBufferCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
        .size = WORDS * sizeof(uint32_t), .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT,
    }, NULL, &buffer));
    VkMemoryRequirements requirements;
    VkPhysicalDeviceMemoryProperties memory_props;
    vkGetBufferMemoryRequirements(device, buffer, &requirements);
    vkGetPhysicalDeviceMemoryProperties(physical, &memory_props);
    uint32_t type = 0;
    const VkMemoryPropertyFlags host_visible = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT;
    while (type < memory_props.memoryTypeCount &&
           (!(requirements.memoryTypeBits & (UINT32_C(1) << type)) ||
            !(memory_props.memoryTypes[type].propertyFlags & host_visible)))
        type++;
    if (type == memory_props.memoryTypeCount) {
        fprintf(stderr, "No compatible host-visible memory for readback\n");
        return 1;
    }

    VkDeviceMemory memory;
    CHECK(vkAllocateMemory(device, &(VkMemoryAllocateInfo) {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = requirements.size, .memoryTypeIndex = type,
    }, NULL, &memory));
    CHECK(vkBindBufferMemory(device, buffer, memory, 0));
    void *mapped;
    CHECK(vkMapMemory(device, memory, 0, VK_WHOLE_SIZE, 0, &mapped));

    VkDescriptorSetLayout set_layout;
    CHECK(vkCreateDescriptorSetLayout(device, &(VkDescriptorSetLayoutCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, .bindingCount = 1,
        .pBindings = &(VkDescriptorSetLayoutBinding) {
            .binding = 0, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
            .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT,
        },
    }, NULL, &set_layout));
    VkPipelineLayout layout;
    CHECK(vkCreatePipelineLayout(device, &(VkPipelineLayoutCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1, .pSetLayouts = &set_layout,
    }, NULL, &layout));

    VkShaderModule module;
    uint32_t shader[2048];
    size_t shader_size;
    if (read_shader(shader, sizeof(shader), &shader_size))
        return 1;
    CHECK(vkCreateShaderModule(device, &(VkShaderModuleCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = shader_size, .pCode = shader,
    }, NULL, &module));
    VkPipeline pipeline;
    CHECK(vkCreateComputePipelines(device, VK_NULL_HANDLE, 1, &(VkComputePipelineCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO, .layout = layout,
        .stage = {
            .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
            .stage = VK_SHADER_STAGE_COMPUTE_BIT, .module = module, .pName = "main",
        },
    }, NULL, &pipeline));

    VkDescriptorPool descriptors;
    CHECK(vkCreateDescriptorPool(device, &(VkDescriptorPoolCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = 1,
        .poolSizeCount = 1, .pPoolSizes = &(VkDescriptorPoolSize) {
            .type = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .descriptorCount = 1,
        },
    }, NULL, &descriptors));
    VkDescriptorSet set;
    CHECK(vkAllocateDescriptorSets(device, &(VkDescriptorSetAllocateInfo) {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        .descriptorPool = descriptors, .descriptorSetCount = 1, .pSetLayouts = &set_layout,
    }, &set));
    vkUpdateDescriptorSets(device, 1, &(VkWriteDescriptorSet) {
        .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = set,
        .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
        .pBufferInfo = &(VkDescriptorBufferInfo) { .buffer = buffer, .range = VK_WHOLE_SIZE },
    }, 0, NULL);

    VkCommandPool commands;
    CHECK(vkCreateCommandPool(device, &(VkCommandPoolCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .queueFamilyIndex = family,
    }, NULL, &commands));
    VkCommandBuffer command;
    CHECK(vkAllocateCommandBuffers(device, &(VkCommandBufferAllocateInfo) {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = commands,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1,
    }, &command));
    CHECK(vkBeginCommandBuffer(command, &(VkCommandBufferBeginInfo) {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
    }));
    vkCmdBindPipeline(command, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
    vkCmdBindDescriptorSets(command, VK_PIPELINE_BIND_POINT_COMPUTE, layout, 0, 1, &set, 0, NULL);
    vkCmdDispatch(command, GROUPS, 1, 1);
    vkCmdPipelineBarrier(command, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_PIPELINE_STAGE_HOST_BIT,
                         0, 1, &(VkMemoryBarrier) {
                             .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
                             .srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
                             .dstAccessMask = VK_ACCESS_HOST_READ_BIT,
                         }, 0, NULL, 0, NULL);
    CHECK(vkEndCommandBuffer(command));

    VkFence fence;
    CHECK(vkCreateFence(device, &(VkFenceCreateInfo) {
        .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
    }, NULL, &fence));
    CHECK(vkQueueSubmit(queue, 1, &(VkSubmitInfo) {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .commandBufferCount = 1, .pCommandBuffers = &command,
    }, fence));
    CHECK(vkWaitForFences(device, 1, &fence, VK_TRUE, UINT64_C(15000000000)));
    CHECK(vkInvalidateMappedMemoryRanges(device, 1, &(VkMappedMemoryRange) {
        .sType = VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE, .memory = memory, .size = VK_WHOLE_SIZE,
    }));
    const uint32_t *words = mapped;
    int failed = 0;
    for (uint32_t index = 0; index < WORDS; index++) {
        uint32_t expected = 17 * index + 23;
        if (words[index] != expected) {
            fprintf(stderr, "Readback word %u: got %u, expected %u\n", index, words[index], expected);
            failed = 1;
            break;
        }
    }

    vkDestroyFence(device, fence, NULL);
    vkDestroyCommandPool(device, commands, NULL);
    vkDestroyDescriptorPool(device, descriptors, NULL);
    vkDestroyPipeline(device, pipeline, NULL);
    vkDestroyShaderModule(device, module, NULL);
    vkDestroyPipelineLayout(device, layout, NULL);
    vkDestroyDescriptorSetLayout(device, set_layout, NULL);
    vkUnmapMemory(device, memory);
    vkDestroyBuffer(device, buffer, NULL);
    vkFreeMemory(device, memory, NULL);
    vkDestroyDevice(device, NULL);
    vkDestroyInstance(instance, NULL);
    if (!failed)
        printf("Verified all %u compute output words and Vulkan teardown\n", WORDS);
    return failed;
}
