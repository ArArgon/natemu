// venus-test: a headless Vulkan check in steps, one VENUS- line each, so that a failure names where it happened. It uses the
// first device of whichever driver VK_DRIVER_FILES names. The last line is VENUS-PASS (exit 0) or VENUS-FAIL <why> (exit 1).
// VENUS-SKIP is a step whose feature is not offered.
//   venus-test [NAME]    NAME: what the device's name must start with
#include <drm/virtgpu_drm.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/sync_file.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>
#include <vulkan/vulkan.h>

#include "address.comp.h"
#include "pattern.comp.h"
#include "triangle.frag.h"
#include "triangle.vert.h"

enum { WORDS = 65536, FILL = 0x5eedc0de, STALE = 0xcd, SIDE = 256, WAIT_SECONDS = 60, FENCE_SECONDS = 20 };
static const uint32_t SEED = 0x1234567u;
static const uint8_t BACK[4] = {0, 51, 102, 255}, FRONT[4] = {255, 153, 51, 255};

static const char *step = "start";
static struct timespec began;

static double seconds(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)(t.tv_sec - began.tv_sec) + (double)(t.tv_nsec - began.tv_nsec) / 1e9;
}

__attribute__((format(printf, 1, 2), noreturn)) static void fail(const char *why, ...) {
    va_list args;
    va_start(args, why);
    printf("VENUS-FAIL %s: ", step);
    vprintf(why, args);
    printf("\n");
    exit(1);
}

#define ok(...) report("OK", __VA_ARGS__)
#define skip(...) report("SKIP", "not offered: " __VA_ARGS__)
__attribute__((format(printf, 2, 3))) static void report(const char *kind, const char *what, ...) {
    va_list args;
    va_start(args, what);
    printf("VENUS-%s %s t=%.3fs ", kind, step, seconds());
    vprintf(what, args);
    printf("\n");
}

static void crashed(int sig) {       // only async-signal-safe calls
    char line[128] = "VENUS-FAIL ";
    strncat(line, step, 60);
    strcat(line, ": signal ");
    char digits[3] = {(char)('0' + sig / 10), (char)('0' + sig % 10), 0};
    strcat(line, digits);
    strcat(line, "\n");
    if (write(1, line, strlen(line)) < 0) _exit(2);
    _exit(1);
}

static void check(VkResult r, const char *call) {
    if (r != VK_SUCCESS) fail("%s returned %d", call, r);
}
#define VK(call, ...) check(call(__VA_ARGS__), #call)

static VkInstance instance;
static VkPhysicalDevice gpu;
static VkDevice dev;
static VkQueue queue;
static VkCommandPool pool;
static uint32_t family;
static uint32_t api;             // the device's version, and what it offers of the features below (all off before 1.2 or 1.3)
static VkPhysicalDeviceVulkan12Features has12 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES};
static VkPhysicalDeviceVulkan13Features has13 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES};
static uint32_t fence_fd;        // 1: the device has VK_KHR_external_fence_fd

static uint32_t memory_type(uint32_t allowed, VkMemoryPropertyFlags want) {
    VkPhysicalDeviceMemoryProperties m;
    vkGetPhysicalDeviceMemoryProperties(gpu, &m);
    for (uint32_t i = 0; i < m.memoryTypeCount; i++)
        if ((allowed >> i & 1) && (m.memoryTypes[i].propertyFlags & want) == want) return i;
    fail("no memory type with flags 0x%x among 0x%x", want, allowed);
}

typedef struct { VkBuffer buffer; VkDeviceMemory memory; void *map; VkDeviceSize size; } Buffer;

// A host-visible, coherent buffer, mapped and filled with STALE bytes: what is read back was written by the device.
static Buffer new_buffer(VkDeviceSize size, VkBufferUsageFlags usage) {
    Buffer b = {.size = size};
    VK(vkCreateBuffer, dev, &(VkBufferCreateInfo){.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = size, .usage = usage}, NULL, &b.buffer);
    VkMemoryRequirements need;
    vkGetBufferMemoryRequirements(dev, b.buffer, &need);
    const VkMemoryAllocateFlagsInfo address = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO, .flags = VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT};
    VK(vkAllocateMemory, dev, &(VkMemoryAllocateInfo){.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = need.size,
        .pNext = usage & VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT ? &address : NULL,
        .memoryTypeIndex = memory_type(need.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)}, NULL, &b.memory);
    VK(vkBindBufferMemory, dev, b.buffer, b.memory, 0);
    VK(vkMapMemory, dev, b.memory, 0, VK_WHOLE_SIZE, 0, &b.map);
    memset(b.map, STALE, size);
    return b;
}

static void free_buffer(Buffer b) {
    vkUnmapMemory(dev, b.memory);
    vkDestroyBuffer(dev, b.buffer, NULL);
    vkFreeMemory(dev, b.memory, NULL);
}

static VkCommandBuffer begin(void) {
    VkCommandBuffer c;
    VK(vkAllocateCommandBuffers, dev, &(VkCommandBufferAllocateInfo){.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = pool, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1}, &c);
    VK(vkBeginCommandBuffer, c, &(VkCommandBufferBeginInfo){.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT});
    return c;
}

// Makes the writes of `stage` visible to the host, and ends the command buffer.
static void end(VkCommandBuffer c, VkPipelineStageFlags stage, VkAccessFlags access) {
    vkCmdPipelineBarrier(c, stage, VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &(VkMemoryBarrier){.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
        .srcAccessMask = access, .dstAccessMask = VK_ACCESS_HOST_READ_BIT}, 0, NULL, 0, NULL);
    VK(vkEndCommandBuffer, c);
}

// end(), submits, and waits for the fence.
static void finish(VkCommandBuffer c, VkPipelineStageFlags stage, VkAccessFlags access) {
    end(c, stage, access);
    VkFence fence;
    VK(vkCreateFence, dev, &(VkFenceCreateInfo){.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO}, NULL, &fence);
    VK(vkQueueSubmit, queue, 1, &(VkSubmitInfo){.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &c}, fence);
    VK(vkWaitForFences, dev, 1, &fence, VK_TRUE, WAIT_SECONDS * 1000000000ull);
    vkDestroyFence(dev, fence, NULL);
    vkFreeCommandBuffers(dev, pool, 1, &c);
}

static VkShaderModule shader(const uint32_t *code, size_t size) {
    VkShaderModule m;
    VK(vkCreateShaderModule, dev, &(VkShaderModuleCreateInfo){.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, .codeSize = size, .pCode = code}, NULL, &m);
    return m;
}

static uint32_t pattern(uint32_t i) {        // pattern.comp
    uint32_t x = i * 2654435761u + SEED;
    x ^= x >> 15;
    x *= 2246822519u;
    return x ^ (x >> 13);
}

static uint32_t constant(uint32_t i) { (void)i; return (uint32_t)FILL; }

static void compare(const uint32_t *got, uint32_t (*want)(uint32_t)) {
    uint32_t bad = 0, first = 0;
    for (uint32_t i = 0; i < WORDS; i++)
        if (got[i] != want(i) && !bad++) first = i;
    if (bad) fail("%u of %u words wrong, the first at %u: 0x%08x, expected 0x%08x", bad, WORDS, first, got[first], want(first));
}

static uint32_t checksum(const void *data, size_t size) {      // FNV-1a
    uint32_t h = 2166136261u;
    for (size_t i = 0; i < size; i++) h = (h ^ ((const uint8_t *)data)[i]) * 16777619u;
    return h;
}

static void open_device(const char *name) {
    step = "instance";
    uint32_t loader = 0;
    VK(vkEnumerateInstanceVersion, &loader);
    // Venus reports no more than the version asked for here.
    const uint32_t ask = loader < VK_API_VERSION_1_3 ? loader : VK_API_VERSION_1_3;
    VkResult r = vkCreateInstance(&(VkInstanceCreateInfo){.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &(VkApplicationInfo){.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .pApplicationName = "venus-test",
                                                 .apiVersion = ask}}, NULL, &instance);
    if (r == VK_ERROR_INCOMPATIBLE_DRIVER || r == VK_ERROR_INITIALIZATION_FAILED) fail("no device (vkCreateInstance returned %d)", r);
    check(r, "vkCreateInstance");
    ok("loader=%u.%u.%u asked=%u.%u", VK_API_VERSION_MAJOR(loader), VK_API_VERSION_MINOR(loader), VK_API_VERSION_PATCH(loader),
       VK_API_VERSION_MAJOR(ask), VK_API_VERSION_MINOR(ask));

    step = "devices";
    VkPhysicalDevice found[8];
    uint32_t count = 8;
    r = vkEnumeratePhysicalDevices(instance, &count, found);
    if (r == VK_SUCCESS || r == VK_INCOMPLETE) printf("VENUS-DEVICES count=%u\n", count);
    // A driver that refuses the device says nothing: the instance is made and has no devices.
    if (r == VK_ERROR_INITIALIZATION_FAILED || (r == VK_SUCCESS && !count)) fail("no device (vkEnumeratePhysicalDevices returned %d)", r);
    if (r != VK_INCOMPLETE) check(r, "vkEnumeratePhysicalDevices");
    for (uint32_t i = 0; i < count; i++) {
        VkPhysicalDeviceDriverProperties driver = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES};
        VkPhysicalDeviceProperties2 p = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &driver};
        VkPhysicalDeviceProperties *d = &p.properties;
        vkGetPhysicalDeviceProperties(found[i], d);
        // driverProperties is core in 1.2; a 1.1 device would leave the names empty.
        if (d->apiVersion >= VK_API_VERSION_1_1) vkGetPhysicalDeviceProperties2(found[i], &p);
        printf("VENUS-DEVICE %u name=\"%s\" type=%d vendor=0x%x api=%u.%u.%u driver=\"%s\" info=\"%s\"\n", i, d->deviceName, d->deviceType,
               d->vendorID, VK_API_VERSION_MAJOR(d->apiVersion), VK_API_VERSION_MINOR(d->apiVersion), VK_API_VERSION_PATCH(d->apiVersion),
               driver.driverName, driver.driverInfo);
    }
    gpu = found[0];
    VkPhysicalDeviceProperties first;
    vkGetPhysicalDeviceProperties(gpu, &first);
    if (strncmp(first.deviceName, name, strlen(name))) fail("the device is \"%s\", not a \"%s\"", first.deviceName, name);
    api = first.apiVersion < ask ? first.apiVersion : ask;
    ok("count=%u, using 0", count);

    step = "features";
    VkPhysicalDeviceVulkan12Features f12 = has12;
    VkPhysicalDeviceVulkan13Features f13 = has13;
    f12.pNext = api >= VK_API_VERSION_1_3 ? &f13 : NULL;
    if (api >= VK_API_VERSION_1_2)
        vkGetPhysicalDeviceFeatures2(gpu, &(VkPhysicalDeviceFeatures2){.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &f12});
    has12.timelineSemaphore = f12.timelineSemaphore;
    has12.bufferDeviceAddress = f12.bufferDeviceAddress;
    has13.dynamicRendering = f13.dynamicRendering;
    has13.synchronization2 = f13.synchronization2;
    ok("usable=%u.%u timelineSemaphore=%u bufferDeviceAddress=%u dynamicRendering=%u synchronization2=%u", VK_API_VERSION_MAJOR(api),
       VK_API_VERSION_MINOR(api), has12.timelineSemaphore, has12.bufferDeviceAddress, has13.dynamicRendering, has13.synchronization2);

    step = "device";
    VkQueueFamilyProperties families[16];
    count = 16;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu, &count, families);
    const VkQueueFlags both = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT;
    for (family = 0; family < count && (families[family].queueFlags & both) != both; family++) {}
    if (family == count) fail("none of %u queue families does graphics and compute", count);
    VK(vkEnumerateDeviceExtensionProperties, gpu, NULL, &count, NULL);
    VkExtensionProperties *extensions = calloc(count + 1, sizeof *extensions);
    VK(vkEnumerateDeviceExtensionProperties, gpu, NULL, &count, extensions);
    for (uint32_t i = 0; i < count; i++) fence_fd |= !strcmp(extensions[i].extensionName, VK_KHR_EXTERNAL_FENCE_FD_EXTENSION_NAME);
    free(extensions);
    has12.pNext = api >= VK_API_VERSION_1_3 ? &has13 : NULL;
    VK(vkCreateDevice, gpu, &(VkDeviceCreateInfo){.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .pNext = api >= VK_API_VERSION_1_2 ? &has12 : NULL, .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &(VkDeviceQueueCreateInfo){.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = family,
                                                        .queueCount = 1, .pQueuePriorities = (float[]){1}},
        .enabledExtensionCount = fence_fd, .ppEnabledExtensionNames = (const char *[]){VK_KHR_EXTERNAL_FENCE_FD_EXTENSION_NAME}}, NULL, &dev);
    vkGetDeviceQueue(dev, family, 0, &queue);
    VK(vkCreateCommandPool, dev, &(VkCommandPoolCreateInfo){.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .queueFamilyIndex = family}, NULL, &pool);
    ok("queue_family=%u", family);
}

static void test_fill(void) {
    step = "map";
    Buffer b = new_buffer(WORDS * 4, VK_BUFFER_USAGE_TRANSFER_DST_BIT);
    if (((volatile uint8_t *)b.map)[WORDS * 4 - 1] != STALE) fail("a mapped byte does not hold what was written to it");
    ok("%u bytes", WORDS * 4);

    step = "fill";
    VkCommandBuffer c = begin();
    vkCmdFillBuffer(c, b.buffer, 0, VK_WHOLE_SIZE, (uint32_t)FILL);
    finish(c, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_ACCESS_TRANSFER_WRITE_BIT);
    compare(b.map, constant);
    ok("%u words", WORDS);
    free_buffer(b);
}

static void test_compute(void) {
    step = "compute-pipeline";
    Buffer b = new_buffer(WORDS * 4, VK_BUFFER_USAGE_STORAGE_BUFFER_BIT);
    VkDescriptorSetLayout set_layout;
    VK(vkCreateDescriptorSetLayout, dev, &(VkDescriptorSetLayoutCreateInfo){.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 1, .pBindings = &(VkDescriptorSetLayoutBinding){.descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
                                                                      .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT}}, NULL, &set_layout);
    VkPipelineLayout layout;
    VK(vkCreatePipelineLayout, dev, &(VkPipelineLayoutCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, .setLayoutCount = 1,
        .pSetLayouts = &set_layout, .pushConstantRangeCount = 1,
        .pPushConstantRanges = &(VkPushConstantRange){.stageFlags = VK_SHADER_STAGE_COMPUTE_BIT, .size = 4}}, NULL, &layout);
    VkShaderModule module = shader(pattern_comp, sizeof pattern_comp);
    VkPipeline pipeline;
    VK(vkCreateComputePipelines, dev, VK_NULL_HANDLE, 1, &(VkComputePipelineCreateInfo){.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .layout = layout, .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_COMPUTE_BIT,
                                    .module = module, .pName = "main"}}, NULL, &pipeline);
    VkDescriptorPool sets;
    VK(vkCreateDescriptorPool, dev, &(VkDescriptorPoolCreateInfo){.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = 1,
        .poolSizeCount = 1, .pPoolSizes = &(VkDescriptorPoolSize){VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1}}, NULL, &sets);
    VkDescriptorSet set;
    VK(vkAllocateDescriptorSets, dev, &(VkDescriptorSetAllocateInfo){.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        .descriptorPool = sets, .descriptorSetCount = 1, .pSetLayouts = &set_layout}, &set);
    vkUpdateDescriptorSets(dev, 1, &(VkWriteDescriptorSet){.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = set, .descriptorCount = 1,
        .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .pBufferInfo = &(VkDescriptorBufferInfo){b.buffer, 0, VK_WHOLE_SIZE}}, 0, NULL);
    ok("created");

    step = "compute";
    VkCommandBuffer c = begin();
    vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
    vkCmdBindDescriptorSets(c, VK_PIPELINE_BIND_POINT_COMPUTE, layout, 0, 1, &set, 0, NULL);
    vkCmdPushConstants(c, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, 4, &SEED);
    vkCmdDispatch(c, WORDS / 64, 1, 1);
    finish(c, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_SHADER_WRITE_BIT);
    compare(b.map, pattern);
    ok("%u words checksum=%08x", WORDS, checksum(b.map, WORDS * 4));
    vkDestroyDescriptorPool(dev, sets, NULL);
    vkDestroyPipeline(dev, pipeline, NULL);
    vkDestroyShaderModule(dev, module, NULL);
    vkDestroyPipelineLayout(dev, layout, NULL);
    vkDestroyDescriptorSetLayout(dev, set_layout, NULL);
    free_buffer(b);
}

// Whether the centre of pixel (x, y) is inside triangle.vert's triangle. In half pixels the centre is (2x+1, 2y+1); the
// sides run from (128,32) two rows down per column, and the bottom is y = 224. No centre lies on an edge.
static int covered(int x, int y) {
    int cx = 2 * x + 1, cy = 2 * y + 1, dx = abs(cx - 256);
    return cy < 448 && 2 * dx < cy - 64;
}

// The triangle drawn in a render pass, or with dynamic rendering (no render pass or framebuffer): the same picture.
static void test_triangle(int dynamic) {
    if (dynamic) {
        step = "dynamic-rendering";
        if (!has13.dynamicRendering) { skip("dynamicRendering (Vulkan 1.3)"); return; }
    }
    step = dynamic ? "dynamic-image" : "image";
    const VkFormat format = VK_FORMAT_R8G8B8A8_UNORM;
    VkImage image;
    VK(vkCreateImage, dev, &(VkImageCreateInfo){.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .imageType = VK_IMAGE_TYPE_2D, .format = format,
        .extent = {SIDE, SIDE, 1}, .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT, .tiling = VK_IMAGE_TILING_OPTIMAL,
        .usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT}, NULL, &image);
    VkMemoryRequirements need;
    vkGetImageMemoryRequirements(dev, image, &need);
    VkDeviceMemory memory;
    VK(vkAllocateMemory, dev, &(VkMemoryAllocateInfo){.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = need.size,
        .memoryTypeIndex = memory_type(need.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)}, NULL, &memory);
    VK(vkBindImageMemory, dev, image, memory, 0);
    VkImageView view;
    VK(vkCreateImageView, dev, &(VkImageViewCreateInfo){.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = image,
        .viewType = VK_IMAGE_VIEW_TYPE_2D, .format = format, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}}, NULL, &view);
    ok("%dx%d optimal", SIDE, SIDE);

    step = dynamic ? "dynamic-pipeline" : "graphics-pipeline";
    VkRenderPass pass = VK_NULL_HANDLE;
    if (!dynamic) VK(vkCreateRenderPass, dev, &(VkRenderPassCreateInfo){.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO, .attachmentCount = 1,
        .pAttachments = &(VkAttachmentDescription){.format = format, .samples = VK_SAMPLE_COUNT_1_BIT, .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
            .storeOp = VK_ATTACHMENT_STORE_OP_STORE, .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE, .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE,
            .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED, .finalLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL},
        .subpassCount = 1, .pSubpasses = &(VkSubpassDescription){.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS, .colorAttachmentCount = 1,
            .pColorAttachments = &(VkAttachmentReference){0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL}},
        .dependencyCount = 1, .pDependencies = &(VkSubpassDependency){.srcSubpass = 0, .dstSubpass = VK_SUBPASS_EXTERNAL,
            .srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, .dstStageMask = VK_PIPELINE_STAGE_TRANSFER_BIT,
            .srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT, .dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT}}, NULL, &pass);
    VkFramebuffer target = VK_NULL_HANDLE;
    if (!dynamic) VK(vkCreateFramebuffer, dev, &(VkFramebufferCreateInfo){.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO, .renderPass = pass,
        .attachmentCount = 1, .pAttachments = &view, .width = SIDE, .height = SIDE, .layers = 1}, NULL, &target);
    VkPipelineLayout layout;
    VK(vkCreatePipelineLayout, dev, &(VkPipelineLayoutCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO}, NULL, &layout);
    VkShaderModule vert = shader(triangle_vert, sizeof triangle_vert), frag = shader(triangle_frag, sizeof triangle_frag);
    VkPipelineShaderStageCreateInfo stages[2] = {
        {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_VERTEX_BIT, .module = vert, .pName = "main"},
        {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_FRAGMENT_BIT, .module = frag, .pName = "main"}};
    VkPipeline pipeline;
    VK(vkCreateGraphicsPipelines, dev, VK_NULL_HANDLE, 1, &(VkGraphicsPipelineCreateInfo){.sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
        .pNext = dynamic ? &(VkPipelineRenderingCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO, .colorAttachmentCount = 1,
                                                            .pColorAttachmentFormats = &format} : NULL,
        .stageCount = 2, .pStages = stages,
        .pVertexInputState = &(VkPipelineVertexInputStateCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO},
        .pInputAssemblyState = &(VkPipelineInputAssemblyStateCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
            .topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST},
        .pViewportState = &(VkPipelineViewportStateCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO, .viewportCount = 1,
            .pViewports = &(VkViewport){0, 0, SIDE, SIDE, 0, 1}, .scissorCount = 1, .pScissors = &(VkRect2D){{0, 0}, {SIDE, SIDE}}},
        .pRasterizationState = &(VkPipelineRasterizationStateCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
            .polygonMode = VK_POLYGON_MODE_FILL, .cullMode = VK_CULL_MODE_NONE, .lineWidth = 1},
        .pMultisampleState = &(VkPipelineMultisampleStateCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
            .rasterizationSamples = VK_SAMPLE_COUNT_1_BIT},
        .pColorBlendState = &(VkPipelineColorBlendStateCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
            .attachmentCount = 1, .pAttachments = &(VkPipelineColorBlendAttachmentState){.colorWriteMask = 0xf}},
        .layout = layout, .renderPass = pass}, NULL, &pipeline);
    ok("created");

    step = dynamic ? "dynamic-rendering" : "triangle";
    Buffer b = new_buffer(SIDE * SIDE * 4, VK_BUFFER_USAGE_TRANSFER_DST_BIT);
    VkCommandBuffer c = begin();
    VkClearValue clear = {.color = {.float32 = {0.0f, 0.2f, 0.4f, 1.0f}}};       // BACK
    VkImageMemoryBarrier move = {.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .image = image, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED, .newLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        .dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT};
    if (dynamic) {
        vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, 0, 0, NULL, 0, NULL, 1, &move);
        vkCmdBeginRendering(c, &(VkRenderingInfo){.sType = VK_STRUCTURE_TYPE_RENDERING_INFO, .renderArea = {{0, 0}, {SIDE, SIDE}}, .layerCount = 1,
            .colorAttachmentCount = 1, .pColorAttachments = &(VkRenderingAttachmentInfo){.sType = VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                .imageView = view, .imageLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
                .storeOp = VK_ATTACHMENT_STORE_OP_STORE, .clearValue = clear}});
    } else vkCmdBeginRenderPass(c, &(VkRenderPassBeginInfo){.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO, .renderPass = pass, .framebuffer = target,
        .renderArea = {{0, 0}, {SIDE, SIDE}}, .clearValueCount = 1, .pClearValues = &clear}, VK_SUBPASS_CONTENTS_INLINE);
    vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_GRAPHICS, pipeline);
    vkCmdDraw(c, 3, 1, 0, 0);
    if (dynamic) {
        vkCmdEndRendering(c);
        move.oldLayout = move.newLayout;
        move.newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
        move.srcAccessMask = move.dstAccessMask;
        move.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
        vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, NULL, 0, NULL, 1, &move);
    } else vkCmdEndRenderPass(c);
    vkCmdCopyImageToBuffer(c, image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, b.buffer, 1, &(VkBufferImageCopy){
        .imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, .imageExtent = {SIDE, SIDE, 1}});
    finish(c, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_ACCESS_TRANSFER_WRITE_BIT);
    if (!dynamic) ok("drawn");

    // Points well away from every edge first: a wrong colour, a flip or a missing draw shows here by name.
    if (!dynamic) step = "triangle-points";
    const uint8_t *got = b.map;
    static const struct { int x, y; const uint8_t *want; } points[] = {
        {128, 160, FRONT}, {128, 64, FRONT}, {64, 212, FRONT}, {192, 212, FRONT}, {128, 212, FRONT},
        {0, 0, BACK}, {255, 0, BACK}, {0, 255, BACK}, {255, 255, BACK}, {128, 16, BACK}, {128, 240, BACK}, {48, 64, BACK}, {208, 64, BACK}};
    const int count = sizeof points / sizeof *points;
    for (int i = 0; i < count; i++) {
        const uint8_t *p = got + (points[i].y * SIDE + points[i].x) * 4, *w = points[i].want;
        if (memcmp(p, w, 4)) fail("pixel (%d,%d) is %d,%d,%d,%d, expected %d,%d,%d,%d", points[i].x, points[i].y, p[0], p[1], p[2], p[3], w[0], w[1], w[2], w[3]);
    }
    if (!dynamic) ok("%d points", count);

    if (!dynamic) step = "triangle-image";
    static uint8_t want[SIDE * SIDE * 4];
    int inside = 0, bad = 0, first = 0;
    for (int i = 0; i < SIDE * SIDE; i++) {
        int in = covered(i % SIDE, i / SIDE);
        inside += in;
        memcpy(want + i * 4, in ? FRONT : BACK, 4);
        if (memcmp(got + i * 4, want + i * 4, 4) && !bad++) first = i;
    }
    uint32_t sum = checksum(got, sizeof want), expected = checksum(want, sizeof want);
    if (bad) fail("%d of %d pixels wrong, the first at (%d,%d); checksum=%08x, expected %08x", bad, SIDE * SIDE, first % SIDE, first / SIDE, sum, expected);
    ok("%d pixels, %d inside, checksum=%08x", SIDE * SIDE, inside, sum);
    free_buffer(b);
}

// A timeline semaphore: signalled and waited for by the host, then by the GPU, which is given its work before the value it
// waits for is there.
static void test_timeline(void) {
    step = "timeline-host";
    if (!has12.timelineSemaphore) { skip("timelineSemaphore (Vulkan 1.2)"); return; }
    VkSemaphore s;
    VK(vkCreateSemaphore, dev, &(VkSemaphoreCreateInfo){.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
        .pNext = &(VkSemaphoreTypeCreateInfo){.sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO, .semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE,
                                             .initialValue = 1}}, NULL, &s);
    uint64_t value = 0;
    VK(vkGetSemaphoreCounterValue, dev, s, &value);
    if (value != 1) fail("the counter starts at %llu, not 1", (unsigned long long)value);
    const uint64_t five = 5, ten = 10, eleven = 11;
    VkSemaphoreWaitInfo wait = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO, .semaphoreCount = 1, .pSemaphores = &s, .pValues = &five};
    VkResult r = vkWaitSemaphores(dev, &wait, 1000000);
    if (r != VK_TIMEOUT) fail("a wait for a value not yet signalled returned %d, not VK_TIMEOUT", r);
    VK(vkSignalSemaphore, dev, &(VkSemaphoreSignalInfo){.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SIGNAL_INFO, .semaphore = s, .value = five});
    VK(vkWaitSemaphores, dev, &wait, WAIT_SECONDS * 1000000000ull);
    VK(vkGetSemaphoreCounterValue, dev, s, &value);
    if (value != 5) fail("the counter is %llu after a signal of 5", (unsigned long long)value);
    ok("signalled and waited");

    step = "timeline-gpu";
    Buffer b = new_buffer(WORDS * 4, VK_BUFFER_USAGE_TRANSFER_DST_BIT);
    VkCommandBuffer c = begin();
    vkCmdFillBuffer(c, b.buffer, 0, VK_WHOLE_SIZE, (uint32_t)FILL);
    end(c, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_ACCESS_TRANSFER_WRITE_BIT);
    VK(vkQueueSubmit, queue, 1, &(VkSubmitInfo){.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &c,
        .pNext = &(VkTimelineSemaphoreSubmitInfo){.sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO, .waitSemaphoreValueCount = 1,
            .pWaitSemaphoreValues = &ten, .signalSemaphoreValueCount = 1, .pSignalSemaphoreValues = &eleven},
        .waitSemaphoreCount = 1, .pWaitSemaphores = &s, .pWaitDstStageMask = &(VkPipelineStageFlags){VK_PIPELINE_STAGE_TRANSFER_BIT},
        .signalSemaphoreCount = 1, .pSignalSemaphores = &s}, VK_NULL_HANDLE);
    wait.pValues = &eleven;
    r = vkWaitSemaphores(dev, &wait, 50000000);
    if (r != VK_TIMEOUT) fail("the GPU did not wait for the host's signal: %d", r);
    if (*(uint32_t *)b.map != 0x01010101u * STALE) fail("the GPU wrote before the host's signal");
    VK(vkSignalSemaphore, dev, &(VkSemaphoreSignalInfo){.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SIGNAL_INFO, .semaphore = s, .value = ten});
    VK(vkWaitSemaphores, dev, &wait, WAIT_SECONDS * 1000000000ull);
    compare(b.map, constant);
    ok("waited for the host's 10, signalled 11");
    VK(vkDeviceWaitIdle, dev);
    vkFreeCommandBuffers(dev, pool, 1, &c);
    vkDestroySemaphore(dev, s, NULL);
    free_buffer(b);
}

static void test_address(void) {
    step = "buffer-address";
    if (!has12.bufferDeviceAddress) { skip("bufferDeviceAddress (Vulkan 1.2)"); return; }
    Buffer b = new_buffer(WORDS * 4, VK_BUFFER_USAGE_STORAGE_BUFFER_BIT | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT);
    const struct { VkDeviceAddress target; uint32_t seed, pad; } push = {
        vkGetBufferDeviceAddress(dev, &(VkBufferDeviceAddressInfo){.sType = VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO, .buffer = b.buffer}), SEED, 0};
    if (!push.target) fail("the buffer's address is 0");
    VkPipelineLayout layout;
    VK(vkCreatePipelineLayout, dev, &(VkPipelineLayoutCreateInfo){.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, .pushConstantRangeCount = 1,
        .pPushConstantRanges = &(VkPushConstantRange){.stageFlags = VK_SHADER_STAGE_COMPUTE_BIT, .size = sizeof push}}, NULL, &layout);
    VkShaderModule module = shader(address_comp, sizeof address_comp);
    VkPipeline pipeline;
    VK(vkCreateComputePipelines, dev, VK_NULL_HANDLE, 1, &(VkComputePipelineCreateInfo){.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .layout = layout, .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_COMPUTE_BIT,
                                    .module = module, .pName = "main"}}, NULL, &pipeline);
    VkCommandBuffer c = begin();
    vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
    vkCmdPushConstants(c, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof push, &push);
    vkCmdDispatch(c, WORDS / 64, 1, 1);
    finish(c, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_SHADER_WRITE_BIT);
    compare(b.map, pattern);
    ok("%u words checksum=%08x", WORDS, checksum(b.map, WORDS * 4));
    vkDestroyPipeline(dev, pipeline, NULL);
    vkDestroyShaderModule(dev, module, NULL);
    vkDestroyPipelineLayout(dev, layout, NULL);
    free_buffer(b);
}

// A fill, a barrier, a copy of what it wrote and a barrier for the host, with vkCmdPipelineBarrier2 and vkQueueSubmit2.
static void test_sync2(void) {
    step = "synchronization2";
    if (!has13.synchronization2) { skip("synchronization2 (Vulkan 1.3)"); return; }
    Buffer from = new_buffer(WORDS * 4, VK_BUFFER_USAGE_TRANSFER_DST_BIT | VK_BUFFER_USAGE_TRANSFER_SRC_BIT);
    Buffer to = new_buffer(WORDS * 4, VK_BUFFER_USAGE_TRANSFER_DST_BIT);
    VkMemoryBarrier2 barrier = {.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER_2, .srcStageMask = VK_PIPELINE_STAGE_2_CLEAR_BIT,
        .srcAccessMask = VK_ACCESS_2_TRANSFER_WRITE_BIT, .dstStageMask = VK_PIPELINE_STAGE_2_COPY_BIT, .dstAccessMask = VK_ACCESS_2_TRANSFER_READ_BIT};
    const VkDependencyInfo dependency = {.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO, .memoryBarrierCount = 1, .pMemoryBarriers = &barrier};
    VkCommandBuffer c = begin();
    vkCmdFillBuffer(c, from.buffer, 0, VK_WHOLE_SIZE, (uint32_t)FILL);
    vkCmdPipelineBarrier2(c, &dependency);
    vkCmdCopyBuffer(c, from.buffer, to.buffer, 1, &(VkBufferCopy){0, 0, WORDS * 4});
    barrier.srcStageMask = VK_PIPELINE_STAGE_2_COPY_BIT;
    barrier.dstStageMask = VK_PIPELINE_STAGE_2_HOST_BIT;
    barrier.dstAccessMask = VK_ACCESS_2_HOST_READ_BIT;
    vkCmdPipelineBarrier2(c, &dependency);
    VK(vkEndCommandBuffer, c);
    VkFence fence;
    VK(vkCreateFence, dev, &(VkFenceCreateInfo){.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO}, NULL, &fence);
    VK(vkQueueSubmit2, queue, 1, &(VkSubmitInfo2){.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2, .commandBufferInfoCount = 1,
        .pCommandBufferInfos = &(VkCommandBufferSubmitInfo){.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO, .commandBuffer = c}}, fence);
    VK(vkWaitForFences, dev, 1, &fence, VK_TRUE, WAIT_SECONDS * 1000000000ull);
    compare(to.map, constant);
    ok("%u words filled and copied", WORDS);
    vkDestroyFence(dev, fence, NULL);
    vkFreeCommandBuffers(dev, pool, 1, &c);
    free_buffer(from);
    free_buffer(to);
}

// Waits in the kernel for a sync file, and closes it.
static void wait_sync_file(int fd) {
    struct pollfd p = {.fd = fd, .events = POLLIN};
    int r = poll(&p, 1, FENCE_SECONDS * 1000);
    if (r < 0) fail("poll: %s", strerror(errno));
    if (!r) fail("the sync file has not signalled after %d s", FENCE_SECONDS);
    struct sync_file_info info = {0};
    if (ioctl(fd, SYNC_IOC_FILE_INFO, &info)) fail("SYNC_IOC_FILE_INFO: %s", strerror(errno));
    if (info.status != 1) fail("the sync file's status is %d", info.status);
    close(fd);
}

// vkWaitForFences only polls memory shared with the renderer, so the steps above need no late reply from the device. Here the
// kernel waits for one, without Mesa: fences on a Venus context's CPU ring, each with an empty command, several at once.
static void test_kernel_fence(void) {
    step = "kernel-fence";
    int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) { skip("/dev/dri/renderD128: %s", strerror(errno)); return; }
    const uint64_t params[] = {VIRTGPU_PARAM_3D_FEATURES, VIRTGPU_PARAM_CONTEXT_INIT};
    for (int i = 0; i < 2; i++) {
        int value = 0;
        if (ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &(struct drm_virtgpu_getparam){.param = params[i], .value = (uintptr_t)&value}) || !value) {
            skip("virtio-gpu parameter %d is 0", (int)params[i]); close(fd); return;
        }
    }
    struct drm_virtgpu_context_set_param set[] = {{VIRTGPU_CONTEXT_PARAM_CAPSET_ID, 4 /* Venus */}, {VIRTGPU_CONTEXT_PARAM_NUM_RINGS, 1}};
    if (ioctl(fd, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &(struct drm_virtgpu_context_init){.num_params = 2, .ctx_set_params = (uintptr_t)set}))
        fail("CONTEXT_INIT: %s", strerror(errno));
    int fences[8];
    const int count = sizeof fences / sizeof *fences;
    for (int i = 0; i < count; i++) {
        struct drm_virtgpu_execbuffer submit = {.flags = VIRTGPU_EXECBUF_RING_IDX | VIRTGPU_EXECBUF_FENCE_FD_OUT, .fence_fd = -1};
        if (ioctl(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &submit)) fail("EXECBUFFER %d: %s", i, strerror(errno));
        fences[i] = submit.fence_fd;
    }
    for (int i = 0; i < count; i++) wait_sync_file(fences[i]);
    close(fd);
    ok("%d fences on ring 0", count);
}

// The same through Vulkan, on the queue's own ring and behind real work: a fence exported as a sync file.
static void test_sync_fd(void) {
    step = "sync-fd";
    if (!fence_fd) { skip("no VK_KHR_external_fence_fd"); return; }
    VkExternalFenceProperties can = {.sType = VK_STRUCTURE_TYPE_EXTERNAL_FENCE_PROPERTIES};
    vkGetPhysicalDeviceExternalFenceProperties(gpu, &(VkPhysicalDeviceExternalFenceInfo){.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_FENCE_INFO,
        .handleType = VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT}, &can);
    if (!(can.externalFenceFeatures & VK_EXTERNAL_FENCE_FEATURE_EXPORTABLE_BIT)) { skip("a fence cannot be exported as a sync file"); return; }
    PFN_vkGetFenceFdKHR get_fence_fd = (PFN_vkGetFenceFdKHR)vkGetDeviceProcAddr(dev, "vkGetFenceFdKHR");
    if (!get_fence_fd) fail("no vkGetFenceFdKHR");
    const VkDeviceSize size = 4 << 20;
    Buffer b = new_buffer(size, VK_BUFFER_USAGE_TRANSFER_DST_BIT);
    VkCommandBuffer c = begin();
    for (int i = 0; i < 64; i++) {
        vkCmdFillBuffer(c, b.buffer, 0, VK_WHOLE_SIZE, (uint32_t)FILL + (uint32_t)i);
        vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_HOST_BIT, 0, 1,
            &(VkMemoryBarrier){.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER, .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
                               .dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_HOST_READ_BIT}, 0, NULL, 0, NULL);
    }
    VK(vkEndCommandBuffer, c);
    VkFence fence;
    VK(vkCreateFence, dev, &(VkFenceCreateInfo){.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
        .pNext = &(VkExportFenceCreateInfo){.sType = VK_STRUCTURE_TYPE_EXPORT_FENCE_CREATE_INFO,
                                           .handleTypes = VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT}}, NULL, &fence);
    VK(vkQueueSubmit, queue, 1, &(VkSubmitInfo){.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &c}, fence);
    int fd = -1;
    VK(get_fence_fd, dev, &(VkFenceGetFdInfoKHR){.sType = VK_STRUCTURE_TYPE_FENCE_GET_FD_INFO_KHR, .fence = fence,
        .handleType = VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT}, &fd);
    const int already = fd < 0;          // -1: signalled before the export, so there was nothing to wait for
    if (!already) wait_sync_file(fd);
    const uint32_t *got = b.map, want = (uint32_t)FILL + 63, last = size / 4 - 1;
    if (got[0] != want || got[last] != want) fail("signalled before the work ended: 0x%08x and 0x%08x, expected 0x%08x", got[0], got[last], want);
    VK(vkDeviceWaitIdle, dev);
    vkDestroyFence(dev, fence, NULL);
    vkFreeCommandBuffers(dev, pool, 1, &c);
    free_buffer(b);
    ok("%s", already ? "exported already signalled (no kernel wait)" : "waited in the kernel");
}

int main(int argc, char **argv) {
    clock_gettime(CLOCK_MONOTONIC, &began);
    setvbuf(stdout, NULL, _IOLBF, 0);
    for (int i = 0; i < 5; i++) signal((int[]){SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT}[i], crashed);
    open_device(argc > 1 ? argv[1] : "");
    test_fill();
    test_compute();
    test_triangle(0);
    test_timeline();
    test_address();
    test_triangle(1);
    test_sync2();
    test_kernel_fence();
    test_sync_fd();
    step = "end";
    VK(vkDeviceWaitIdle, dev);
    vkDestroyCommandPool(dev, pool, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroyInstance(instance, NULL);
    printf("VENUS-PASS\n");
    return 0;
}
