/*
 * The only code that touches libavformat/libavcodec structures (decision
 * `video/vaapi-decode`). It is compiled against the headers of the FFmpeg major
 * whose libraries it loads, so field layouts always match them; Rust sees only
 * the fixed structs below and the WlrHwShim table at the end. It runs in the
 * hardware decode helper process, never in the process that renders.
 *
 * Ownership: one WlrHwDecoder owns its format/codec contexts, the decode device
 * and every published frame until wlr_hw_release (or wlr_hw_close). A published
 * frame is fully decoded: av_hwframe_map waits for the VA surface
 * (vaSyncSurface), export_vulkan for the timeline semaphore of the image.
 */
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/pixfmt.h>
#include <libavutil/log.h>
#include <libavutil/mem.h>
#include <libavutil/version.h>
/*
 * FFmpeg 9 is the first major whose Vulkan decoder outputs DMA-BUF images.
 * build.rs sets WLR_VULKAN_HEADERS when the Vulkan headers are there.
 */
#if LIBAVCODEC_VERSION_MAJOR >= 63 && defined(WLR_VULKAN_HEADERS)
#include <libavutil/hwcontext_vulkan.h>
#define WLR_VULKAN 1
#endif

#define WLR_HW_MAX_FRAMES 16
#define WLR_HW_MAX_MODIFIERS 32
#define WLR_HW_MAX_EXTENSIONS 512
/* Reference pictures of any codec (16), the frames lent out and some in work. */
#define WLR_HW_MAX_IMAGES (16 + WLR_HW_MAX_FRAMES + 8)
/* A decode that has not finished by then never will (GPU hang). */
#define WLR_HW_DECODE_NS 1000000000
#define WLR_HW_MAX_OBJECTS 4
/* DRM fourcc codes (drm_fourcc.h), without a libdrm build dependency. */
#define WLR_FOURCC(a, b, c, d) \
    ((uint32_t)(a) | ((uint32_t)(b) << 8) | ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))

/* Frame formats shared with ffi.rs (`FORMAT_NV12`, `FORMAT_P010`, read by `HeldFrame::format`). */
enum {
    WLR_HW_NV12 = 0,
    WLR_HW_P010 = 1,
};

/* Decode interfaces shared with ffi.rs (`Backend`). */
enum {
    WLR_HW_VAAPI = 0,
    WLR_HW_VULKAN = 1,
};

/* Result codes shared with ffi.rs. */
enum {
    WLR_HW_OK = 0,
    WLR_HW_EOF = 1,
    WLR_HW_AGAIN = 2,
    WLR_HW_ERR_INPUT = -1,
    WLR_HW_ERR_DEVICE = -2,
    WLR_HW_ERR_CODEC = -3,
    WLR_HW_ERR_DECODE = -4,
    WLR_HW_ERR_MAP = -5,
    WLR_HW_ERR_LAYOUT = -6,
    WLR_HW_ERR_LIMIT = -7,
    WLR_HW_ERR_ALLOC = -8,
};

typedef struct {
    int32_t width, height;
    int32_t timebase_num, timebase_den;
} WlrHwInfo;

typedef struct {
    uint64_t id;
    int64_t pts;      /* stream timebase, before loop offset */
    int64_t duration; /* stream timebase */
    int32_t width, height;
    uint64_t modifier;
    int32_t nb_objects;
    int32_t fds[WLR_HW_MAX_OBJECTS]; /* borrowed: valid until the next call */
    uint32_t format;                /* WLR_HW_NV12 | WLR_HW_P010 */
    int32_t plane_object[2];
    uint32_t plane_offset[2];
    uint32_t plane_pitch[2];
} WlrHwFrame;

/*
 * FFmpeg comes from the system and is loaded at run time (decision
 * `video/vaapi-ffmpeg-runtime-load`), so one helper serves distributions with
 * different FFmpeg majors. Struct layouts and SONAMEs are fixed within a major:
 * build.rs compiles this file once per supported major against its headers,
 * and each copy loads only the libraries of that major.
 */
#define WLR_AVUTIL_FUNCTIONS(X) \
    X(avutil, av_buffer_ref) \
    X(avutil, av_buffer_unref) \
    X(avutil, av_dict_free) \
    X(avutil, av_dict_set) \
    X(avutil, av_frame_alloc) \
    X(avutil, av_frame_free) \
    X(avutil, av_frame_move_ref) \
    X(avutil, av_frame_unref) \
    X(avutil, av_free) \
    X(avutil, av_hwdevice_ctx_create) \
    X(avutil, av_hwdevice_ctx_alloc) \
    X(avutil, av_hwdevice_ctx_init) \
    X(avutil, av_hwframe_ctx_init) \
    X(avutil, av_hwframe_map) \
    X(avutil, av_hwframe_transfer_data) \
    X(avutil, av_log_set_level) \
    X(avutil, av_mallocz) \
    X(avutil, av_max_alloc)
#define WLR_AVCODEC_FUNCTIONS(X) \
    X(avcodec, av_codec_is_decoder) \
    X(avcodec, av_codec_iterate) \
    X(avcodec, av_packet_alloc) \
    X(avcodec, av_packet_free) \
    X(avcodec, av_packet_unref) \
    X(avcodec, avcodec_alloc_context3) \
    X(avcodec, avcodec_flush_buffers) \
    X(avcodec, avcodec_free_context) \
    X(avcodec, avcodec_get_hw_config) \
    X(avcodec, avcodec_get_hw_frames_parameters) \
    X(avcodec, avcodec_open2) \
    X(avcodec, avcodec_parameters_to_context) \
    X(avcodec, avcodec_receive_frame) \
    X(avcodec, avcodec_send_packet)
#define WLR_AVFORMAT_FUNCTIONS(X) \
    X(avformat, av_read_frame) \
    X(avformat, avformat_close_input) \
    X(avformat, avformat_find_stream_info) \
    X(avformat, avformat_open_input) \
    X(avformat, avformat_seek_file)

#define WLR_STRING_(value) #value
#define WLR_STRING(value) WLR_STRING_(value)
#define WLR_AVUTIL "libavutil.so." WLR_STRING(LIBAVUTIL_VERSION_MAJOR)
/* tools/package.py finds the supported majors of a built helper by this string. */
#define WLR_AVCODEC "libavcodec.so." WLR_STRING(LIBAVCODEC_VERSION_MAJOR)
#define WLR_AVFORMAT "libavformat.so." WLR_STRING(LIBAVFORMAT_VERSION_MAJOR)

/* Every FFmpeg call goes through this table, filled once by load_ffmpeg. */
static struct {
#define WLR_FIELD(library, name) __typeof__(&name) name;
    WLR_AVUTIL_FUNCTIONS(WLR_FIELD)
    WLR_AVCODEC_FUNCTIONS(WLR_FIELD)
    WLR_AVFORMAT_FUNCTIONS(WLR_FIELD)
#undef WLR_FIELD
} ff;

/*
 * Loads this major's libraries by SONAME from the system search path. Returns
 * NULL, or why they are unusable (valid until the next dl* call). Loaded
 * libraries stay until the process ends.
 */
static const char *load_ffmpeg(void) {
    void *avutil = NULL, *avcodec = NULL, *avformat = NULL;
    if (!(avutil = dlopen(WLR_AVUTIL, RTLD_NOW | RTLD_LOCAL)) ||
        !(avcodec = dlopen(WLR_AVCODEC, RTLD_NOW | RTLD_LOCAL)) ||
        !(avformat = dlopen(WLR_AVFORMAT, RTLD_NOW | RTLD_LOCAL)))
        return dlerror();
/* POSIX defines the object-to-function pointer conversion of dlsym results. */
#define WLR_RESOLVE(library, name) \
    if (!(*(void **)&ff.name = dlsym(library, #name))) return dlerror();
    WLR_AVUTIL_FUNCTIONS(WLR_RESOLVE)
    WLR_AVCODEC_FUNCTIONS(WLR_RESOLVE)
    WLR_AVFORMAT_FUNCTIONS(WLR_RESOLVE)
#undef WLR_RESOLVE
    return NULL;
}

/* A decoded frame lent to the owner: the surface and its descriptors. */
typedef struct {
    uint64_t id;
    AVFrame *hw;
    AVFrame *drm; /* VA-API: the DRM PRIME mapping, owns its descriptors */
} Held;

#ifdef WLR_VULKAN
/*
 * An image of a decoder's pool with its memory exported once: every export
 * makes a new DMA-BUF, which the owner would have to import again. The
 * reference on the pool's context keeps the image, so its handle stays unique.
 */
typedef struct {
    AVBufferRef *frames;
    VkImage image;
    int fd;
    uint64_t modifier;
    uint32_t offset[2], pitch[2];
} ExportedImage;
#endif

/* What selects one decode interface inside FFmpeg. */
typedef struct {
    enum AVHWDeviceType device;
    enum AVPixelFormat pixels;
} Backend;

typedef struct WlrHwDecoder {
    AVFormatContext *format;
    AVCodecContext *codec;
    AVBufferRef *device;
    AVPacket *packet;
    AVFrame *frame;
    Backend backend;
    int stream;
    int draining;
    int offered;
#ifdef WLR_VULKAN
    /* Referenced by the frames context as long as the codec may allocate images. */
    uint64_t modifiers[WLR_HW_MAX_MODIFIERS];
    VkImageDrmFormatModifierListCreateInfoEXT modifier_list;
    ExportedImage exported[WLR_HW_MAX_IMAGES];
    int exported_count;
    PFN_vkWaitSemaphores wait_semaphores;
    PFN_vkGetMemoryFdKHR get_memory_fd;
    PFN_vkGetImageSubresourceLayout get_layout;
    PFN_vkGetImageDrmFormatModifierPropertiesEXT get_modifier;
#endif
    uint64_t next_id;
    Held held[WLR_HW_MAX_FRAMES];
} WlrHwDecoder;

#ifdef WLR_VULKAN
/*
 * The DRM modifiers with which the decoder may write (and reference) exportable
 * `info` images: the ones the display process can import as separate planes.
 */
static uint32_t list_modifiers(const AVVulkanDeviceContext *device, const VkVideoProfileListInfoKHR *profiles,
                               VkPhysicalDeviceImageFormatInfo2 info, uint64_t out[WLR_HW_MAX_MODIFIERS]) {
#define WLR_VK(name) \
    PFN_vk##name name = (PFN_vk##name)device->get_proc_addr(device->inst, "vk" #name); \
    if (!name) return 0
    WLR_VK(GetPhysicalDeviceFormatProperties2);
    WLR_VK(GetPhysicalDeviceImageFormatProperties2);
#undef WLR_VK
    VkDrmFormatModifierPropertiesEXT known[WLR_HW_MAX_MODIFIERS];
    VkDrmFormatModifierPropertiesListEXT list = {
        .sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
        .drmFormatModifierCount = WLR_HW_MAX_MODIFIERS,
        .pDrmFormatModifierProperties = known,
    };
    VkFormatProperties2 properties = {.sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2, .pNext = &list};
    GetPhysicalDeviceFormatProperties2(device->phys_dev, info.format, &properties);
    uint32_t count = 0;
    for (uint32_t i = 0; i < list.drmFormatModifierCount; i++) {
        /* More memory planes than Y and CbCr: auxiliary data the owner cannot import. */
        if (known[i].drmFormatModifierPlaneCount != 2) continue;
        VkVideoProfileListInfoKHR profile = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR,
            .profileCount = profiles->profileCount,
            .pProfiles = profiles->pProfiles,
        };
        VkPhysicalDeviceExternalImageFormatInfo external = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO,
            .pNext = &profile,
            .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        VkPhysicalDeviceImageDrmFormatModifierInfoEXT modifier = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
            .pNext = &external,
            .drmFormatModifier = known[i].drmFormatModifier,
            .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        };
        info.pNext = &modifier;
        VkExternalImageFormatProperties exported = {.sType = VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES};
        VkImageFormatProperties2 image = {.sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2, .pNext = &exported};
        if (GetPhysicalDeviceImageFormatProperties2(device->phys_dev, &info, &image) == VK_SUCCESS &&
            (exported.externalMemoryProperties.externalMemoryFeatures & VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT))
            out[count++] = known[i].drmFormatModifier;
    }
    return count;
}

/* The entry points export_vulkan needs; 0 when the driver lacks one. */
static int load_export(WlrHwDecoder *self, const AVVulkanDeviceContext *device) {
    PFN_vkGetDeviceProcAddr load =
        (PFN_vkGetDeviceProcAddr)device->get_proc_addr(device->inst, "vkGetDeviceProcAddr");
    if (!load) return 0;
    self->wait_semaphores = (PFN_vkWaitSemaphores)load(device->act_dev, "vkWaitSemaphores");
    self->get_memory_fd = (PFN_vkGetMemoryFdKHR)load(device->act_dev, "vkGetMemoryFdKHR");
    self->get_layout = (PFN_vkGetImageSubresourceLayout)load(device->act_dev, "vkGetImageSubresourceLayout");
    self->get_modifier = (PFN_vkGetImageDrmFormatModifierPropertiesEXT)load(
        device->act_dev, "vkGetImageDrmFormatModifierPropertiesEXT");
    return self->wait_semaphores && self->get_memory_fd && self->get_layout && self->get_modifier;
}

static void forget_images(WlrHwDecoder *self) {
    while (self->exported_count) {
        ExportedImage *entry = &self->exported[--self->exported_count];
        close(entry->fd);
        ff.av_buffer_unref(&entry->frames);
    }
}

/* Makes the codec decode straight into DMA-BUF images; 0 when it cannot. */
static int prepare_vulkan_frames(WlrHwDecoder *self, AVCodecContext *codec) {
    AVBufferRef *ref = NULL;
    if (ff.avcodec_get_hw_frames_parameters(codec, codec->hw_device_ctx, AV_PIX_FMT_VULKAN, &ref) < 0) return 0;
    AVHWFramesContext *frames = (AVHWFramesContext *)ref->data;
    AVVulkanFramesContext *images = frames->hwctx;
    const VkVideoProfileListInfoKHR *profiles = images->create_pnext;
    images->usage = VK_IMAGE_USAGE_SAMPLED_BIT |
        (images->usage & (VK_IMAGE_USAGE_VIDEO_DECODE_DST_BIT_KHR | VK_IMAGE_USAGE_VIDEO_DECODE_DPB_BIT_KHR));
    VkPhysicalDeviceImageFormatInfo2 info = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
        .format = images->format[0],
        .type = VK_IMAGE_TYPE_2D,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = images->usage,
        .flags = images->img_flags,
    };
    uint32_t count = !load_export(self, frames->device_ctx->hwctx) ? 0 : list_modifiers(frames->device_ctx->hwctx, profiles, info, self->modifiers);
    self->modifier_list = (VkImageDrmFormatModifierListCreateInfoEXT){
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
        .pNext = profiles,
        .drmFormatModifierCount = count,
        .pDrmFormatModifiers = self->modifiers,
    };
    images->tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    images->create_pnext = &self->modifier_list;
    if (!count || ff.av_hwframe_ctx_init(ref) < 0) {
        ff.av_buffer_unref(&ref);
        return 0;
    }
    ff.av_buffer_unref(&codec->hw_frames_ctx);
    codec->hw_frames_ctx = ref;
    return 1;
}
#endif

static enum AVPixelFormat pick_hardware(AVCodecContext *codec, const enum AVPixelFormat *formats) {
    WlrHwDecoder *self = codec->opaque;
    /* FFmpeg asks again, without the format, when its hardware setup failed. */
    self->offered = 0;
    for (; *formats != AV_PIX_FMT_NONE; formats++) {
        if (*formats != self->backend.pixels) continue;
#ifdef WLR_VULKAN
        if (*formats == AV_PIX_FMT_VULKAN && !prepare_vulkan_frames(self, codec)) break;
#endif
        self->offered = 1;
        return *formats;
    }
    /* No software fallback inside the helper: the owner decodes on the CPU path. */
    return AV_PIX_FMT_NONE;
}

/*
 * The first registered decoder of `id` that decodes through a device context of
 * `type`. The default decoder of a codec need not be one (AV1: libdav1d before
 * the native decoder), so asking avcodec_find_decoder would refuse codecs the
 * driver offers.
 */
static const AVCodec *hardware_decoder(enum AVCodecID id, enum AVHWDeviceType type) {
    void *iterator = NULL;
    const AVCodec *codec;
    while ((codec = ff.av_codec_iterate(&iterator))) {
        if (codec->id != id || !ff.av_codec_is_decoder(codec)) continue;
        for (int i = 0;; i++) {
            const AVCodecHWConfig *config = ff.avcodec_get_hw_config(codec, i);
            if (!config) break;
            if (config->device_type == type && (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX))
                return codec;
        }
    }
    return NULL;
}

#ifdef WLR_VULKAN
/* The extensions decoding into DMA-BUF images needs; the codecs are optional. */
static const char *const vulkan_required[] = {
    VK_KHR_VIDEO_QUEUE_EXTENSION_NAME,
    VK_KHR_VIDEO_DECODE_QUEUE_EXTENSION_NAME,
    VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
    VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
    VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME,
};
static const char *const vulkan_codecs[] = {
    VK_KHR_VIDEO_DECODE_H264_EXTENSION_NAME,
    VK_KHR_VIDEO_DECODE_H265_EXTENSION_NAME,
#ifdef VK_KHR_video_decode_av1
    VK_KHR_VIDEO_DECODE_AV1_EXTENSION_NAME,
#endif
};
#define WLR_COUNT(array) (sizeof(array) / sizeof *(array))

/* What the Vulkan device context of FFmpeg refers to, freed with that context. */
typedef struct {
    VkInstance instance;
    VkDevice device;
    PFN_vkDestroyInstance destroy_instance;
    PFN_vkDestroyDevice destroy_device;
    const char *extensions[WLR_COUNT(vulkan_required) + WLR_COUNT(vulkan_codecs)];
    VkPhysicalDeviceVulkan11Features features11;
    VkPhysicalDeviceVulkan12Features features12;
    VkPhysicalDeviceVulkan13Features features13;
} VulkanDevice;

static void close_vulkan(AVHWDeviceContext *context) {
    VulkanDevice *self = context->user_opaque;
    if (self->device) self->destroy_device(self->device, NULL);
    if (self->instance) self->destroy_instance(self->instance, NULL);
    ff.av_free(self);
}

static int has_extension(const VkExtensionProperties *known, uint32_t count, const char *name) {
    for (uint32_t i = 0; i < count; i++)
        if (!strcmp(known[i].extensionName, name)) return 1;
    return 0;
}

/*
 * Fills `context` with a device of `render_node` that only decodes. FFmpeg's own
 * device enables every extension it knows; on NVIDIA that starts CUDA (optical
 * flow) and encoders, which costs memory and start time. Returns 0 when the node
 * has no Vulkan driver that decodes into DMA-BUF images.
 */
static int fill_vulkan(AVHWDeviceContext *context, const char *render_node) {
    AVVulkanDeviceContext *out = context->hwctx;
    VulkanDevice *self = context->user_opaque;
    struct stat node;
    void *loader = dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!loader || stat(render_node, &node) < 0) return 0;
    PFN_vkGetInstanceProcAddr load;
    if (!(*(void **)&load = dlsym(loader, "vkGetInstanceProcAddr"))) return 0;
#define WLR_VK(instance, name) \
    PFN_vk##name name = (PFN_vk##name)load(instance, "vk" #name); \
    if (!name) return 0
    WLR_VK(NULL, CreateInstance);
    VkApplicationInfo application = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .apiVersion = VK_API_VERSION_1_3,
    };
    VkInstanceCreateInfo instance = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &application,
    };
    if (CreateInstance(&instance, NULL, &self->instance) != VK_SUCCESS) return 0;
    if (!(self->destroy_instance = (PFN_vkDestroyInstance)load(self->instance, "vkDestroyInstance"))) return 0;
    WLR_VK(self->instance, EnumeratePhysicalDevices);
    WLR_VK(self->instance, EnumerateDeviceExtensionProperties);
    WLR_VK(self->instance, GetPhysicalDeviceProperties2);
    WLR_VK(self->instance, GetPhysicalDeviceQueueFamilyProperties);
    WLR_VK(self->instance, CreateDevice);
#undef WLR_VK
    VkPhysicalDevice devices[16];
    uint32_t count = WLR_COUNT(devices);
    if (EnumeratePhysicalDevices(self->instance, &count, devices) < 0) return 0;
    VkPhysicalDevice physical = VK_NULL_HANDLE;
    for (uint32_t i = 0; i < count && !physical; i++) {
        VkPhysicalDeviceDrmPropertiesEXT drm = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT};
        VkPhysicalDeviceProperties2 properties = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
            .pNext = &drm,
        };
        GetPhysicalDeviceProperties2(devices[i], &properties);
        if (drm.hasRender && drm.renderMajor == major(node.st_rdev) && drm.renderMinor == minor(node.st_rdev) &&
            properties.properties.apiVersion >= VK_API_VERSION_1_3)
            physical = devices[i];
    }
    if (!physical) return 0;

    VkExtensionProperties *known = ff.av_mallocz(WLR_HW_MAX_EXTENSIONS * sizeof *known);
    if (!known) return 0;
    uint32_t known_count = WLR_HW_MAX_EXTENSIONS, enabled = 0;
    int complete = EnumerateDeviceExtensionProperties(physical, NULL, &known_count, known) >= 0;
    for (size_t i = 0; i < WLR_COUNT(vulkan_required); i++) {
        complete &= has_extension(known, known_count, vulkan_required[i]);
        self->extensions[enabled++] = vulkan_required[i];
    }
    for (size_t i = 0; i < WLR_COUNT(vulkan_codecs); i++)
        if (has_extension(known, known_count, vulkan_codecs[i])) self->extensions[enabled++] = vulkan_codecs[i];
    ff.av_free(known);
    if (!complete) return 0;

    /* FFmpeg transitions new images on a compute queue; one beside graphics is enough. */
    VkQueueFamilyProperties families[32];
    uint32_t family_count = WLR_COUNT(families);
    GetPhysicalDeviceQueueFamilyProperties(physical, &family_count, families);
    int decode = -1, compute = -1;
    for (int i = 0; i < (int)family_count; i++) {
        VkQueueFlags flags = families[i].queueFlags;
        if (decode < 0 && (flags & VK_QUEUE_VIDEO_DECODE_BIT_KHR)) decode = i;
        if ((flags & VK_QUEUE_COMPUTE_BIT) &&
            (compute < 0 || (families[compute].queueFlags & ~flags & VK_QUEUE_GRAPHICS_BIT)))
            compute = i;
    }
    if (decode < 0 || compute < 0) return 0;
    const float priority = 1;
    const int used[] = {decode, compute};
    VkDeviceQueueCreateInfo queues[2];
    for (int i = 0; i < 2; i++) {
        queues[i] = (VkDeviceQueueCreateInfo){
            .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            .queueFamilyIndex = (uint32_t)used[i],
            .queueCount = 1,
            .pQueuePriorities = &priority,
        };
        out->qf[i] = (AVVulkanDeviceQueueFamily){
            .idx = used[i],
            .num = 1,
            .flags = (VkQueueFlagBits)families[used[i]].queueFlags,
        };
    }
    out->nb_qf = decode == compute ? 1 : 2;

    /* Vulkan 1.3 guarantees these features. */
    self->features13 = (VkPhysicalDeviceVulkan13Features){
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
        .synchronization2 = VK_TRUE,
    };
    self->features12 = (VkPhysicalDeviceVulkan12Features){
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
        .pNext = &self->features13,
        .timelineSemaphore = VK_TRUE,
    };
    self->features11 = (VkPhysicalDeviceVulkan11Features){
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES,
        .pNext = &self->features12,
        .samplerYcbcrConversion = VK_TRUE,
    };
    out->device_features = (VkPhysicalDeviceFeatures2){
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
        .pNext = &self->features11,
    };
    VkDeviceCreateInfo device = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .pNext = &out->device_features,
        .queueCreateInfoCount = (uint32_t)out->nb_qf,
        .pQueueCreateInfos = queues,
        .enabledExtensionCount = enabled,
        .ppEnabledExtensionNames = self->extensions,
    };
    self->destroy_device = (PFN_vkDestroyDevice)load(self->instance, "vkDestroyDevice");
    if (!self->destroy_device || CreateDevice(physical, &device, NULL, &self->device) != VK_SUCCESS) return 0;
    out->get_proc_addr = load;
    out->inst = self->instance;
    out->phys_dev = physical;
    out->act_dev = self->device;
    out->enabled_dev_extensions = self->extensions;
    out->nb_enabled_dev_extensions = (int)enabled;
    return 1;
}

static int open_vulkan(AVBufferRef **out, const char *render_node) {
    AVBufferRef *ref = ff.av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_VULKAN);
    if (!ref) return 0;
    AVHWDeviceContext *context = (AVHWDeviceContext *)ref->data;
    context->user_opaque = ff.av_mallocz(sizeof(VulkanDevice));
    if (context->user_opaque) {
        context->free = close_vulkan;
        if (fill_vulkan(context, render_node) && ff.av_hwdevice_ctx_init(ref) >= 0) {
            *out = ref;
            return 1;
        }
    }
    ff.av_buffer_unref(&ref);
    return 0;
}
#endif

static int open_device(WlrHwDecoder *self, const char *render_node) {
#ifdef WLR_VULKAN
    if (self->backend.device == AV_HWDEVICE_TYPE_VULKAN) return open_vulkan(&self->device, render_node);
#endif
    return ff.av_hwdevice_ctx_create(&self->device, self->backend.device, render_node, NULL, 0) >= 0;
}

static void release(Held *slot) {
    ff.av_frame_free(&slot->drm);
    ff.av_frame_free(&slot->hw);
    slot->id = 0;
}

static void wlr_hw_close(WlrHwDecoder *self) {
    if (!self) return;
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++) release(&self->held[i]);
#ifdef WLR_VULKAN
    forget_images(self);
#endif
    ff.av_frame_free(&self->frame);
    ff.av_packet_free(&self->packet);
    ff.avcodec_free_context(&self->codec);
    ff.avformat_close_input(&self->format);
    ff.av_buffer_unref(&self->device);
    ff.av_free(self);
}

/*
 * Opens `path` (the helper's own stdin path) with the same bounds as the CLI
 * decoder: protocol `file` only, `format_whitelist`, probe sizes, max pixels.
 * `extra_frames` surfaces beyond the codec's own references back the frames
 * the renderer may still hold.
 */
static int wlr_hw_open(const char *path, const char *formats, const char *render_node,
                       int32_t interface, int32_t extra_frames, WlrHwDecoder **out, WlrHwInfo *info) {
    *out = NULL;
    Backend backend = {AV_HWDEVICE_TYPE_VAAPI, AV_PIX_FMT_VAAPI};
    if (interface == WLR_HW_VULKAN) {
#ifdef WLR_VULKAN
        backend = (Backend){AV_HWDEVICE_TYPE_VULKAN, AV_PIX_FMT_VULKAN};
#else
        return WLR_HW_ERR_DEVICE;
#endif
    }
    if (extra_frames < 0 || extra_frames > WLR_HW_MAX_FRAMES) return WLR_HW_ERR_LIMIT;
    /* stderr carries framecrc lines only: library logging would corrupt it. */
    ff.av_log_set_level(AV_LOG_QUIET);
    ff.av_max_alloc(64 << 20);
    WlrHwDecoder *self = ff.av_mallocz(sizeof *self);
    if (!self) return WLR_HW_ERR_ALLOC;
    self->next_id = 1;
    self->backend = backend;
    AVDictionary *options = NULL;
    ff.av_dict_set(&options, "protocol_whitelist", "file", 0);
    ff.av_dict_set(&options, "format_whitelist", formats, 0);
    ff.av_dict_set(&options, "probesize", "8388608", 0);
    ff.av_dict_set(&options, "analyzeduration", "2000000", 0);
    int rc = ff.avformat_open_input(&self->format, path, NULL, &options);
    ff.av_dict_free(&options);
    if (rc < 0) goto input;
    if (ff.avformat_find_stream_info(self->format, NULL) < 0) goto input;
    /* Match ffmpeg/ffprobe v:0, which also counts attached pictures as video. */
    AVStream *stream = NULL;
    for (unsigned i = 0; i < self->format->nb_streams; i++) {
        AVStream *candidate = self->format->streams[i];
        if (candidate->codecpar->codec_type == AVMEDIA_TYPE_VIDEO) {
            stream = candidate;
            self->stream = candidate->index;
            break;
        }
    }
    if (!stream) goto input;
    const AVCodec *decoder = hardware_decoder(stream->codecpar->codec_id, backend.device);
    if (!decoder) goto codec;
    for (unsigned i = 0; i < self->format->nb_streams; i++)
        if (self->format->streams[i] != stream) self->format->streams[i]->discard = AVDISCARD_ALL;
    if (!open_device(self, render_node)) {
        wlr_hw_close(self);
        return WLR_HW_ERR_DEVICE;
    }
    self->codec = ff.avcodec_alloc_context3(decoder);
    if (!self->codec) goto alloc;
    if (ff.avcodec_parameters_to_context(self->codec, stream->codecpar) < 0) goto codec;
    self->codec->opaque = self;
    self->codec->get_format = pick_hardware;
    self->codec->hw_device_ctx = ff.av_buffer_ref(self->device);
    self->codec->extra_hw_frames = extra_frames;
    self->codec->pkt_timebase = stream->time_base;
    self->codec->thread_count = 1;
    AVDictionary *codec_options = NULL;
    ff.av_dict_set(&codec_options, "max_pixels", "8388608", 0);
    rc = ff.avcodec_open2(self->codec, decoder, &codec_options);
    ff.av_dict_free(&codec_options);
    if (rc < 0 || !self->codec->hw_device_ctx) goto codec;
    self->packet = ff.av_packet_alloc();
    self->frame = ff.av_frame_alloc();
    if (!self->packet || !self->frame) goto alloc;
    info->width = stream->codecpar->width;
    info->height = stream->codecpar->height;
    info->timebase_num = stream->time_base.num;
    info->timebase_den = stream->time_base.den;
    *out = self;
    return WLR_HW_OK;
input:
    wlr_hw_close(self);
    return WLR_HW_ERR_INPUT;
codec:
    wlr_hw_close(self);
    return WLR_HW_ERR_CODEC;
alloc:
    wlr_hw_close(self);
    return WLR_HW_ERR_ALLOC;
}

/* Restart demuxing at `pts` (stream timebase, backward to a keyframe). */
static int wlr_hw_seek(WlrHwDecoder *self, int64_t pts) {
    if (ff.avformat_seek_file(self->format, self->stream, INT64_MIN, pts, pts, 0) < 0)
        return WLR_HW_ERR_INPUT;
    ff.avcodec_flush_buffers(self->codec);
    self->draining = 0;
    return WLR_HW_OK;
}

static Held *free_slot(WlrHwDecoder *self) {
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++)
        if (!self->held[i].id) return &self->held[i];
    return NULL;
}

/*
 * The frame format of a DRM PRIME descriptor whose surface holds `sw` samples:
 * one two-plane layer (NV12 / P010) or a luma layer plus an interleaved chroma
 * layer, no auxiliary planes; -1 for anything else. Every accepted chroma label
 * carries Cb in its first sample and Cr in its second: iHD labels the layer
 * GR88 / GR1616, nvidia-vaapi-driver RG88 / RG1616 for the same Cb,Cr bytes,
 * which the VA-API DMA-BUF parity test (wlr-app tests/video_dmabuf.rs) pins
 * against the CPU decoder.
 */
static int layout_format(const AVDRMFrameDescriptor *desc, enum AVPixelFormat sw) {
    uint32_t single, luma, chroma_gr, chroma_rg;
    int format;
    switch (sw) {
    case AV_PIX_FMT_NV12:
        single = WLR_FOURCC('N', 'V', '1', '2');
        luma = WLR_FOURCC('R', '8', ' ', ' ');
        chroma_gr = WLR_FOURCC('G', 'R', '8', '8');
        chroma_rg = WLR_FOURCC('R', 'G', '8', '8');
        format = WLR_HW_NV12;
        break;
    case AV_PIX_FMT_P010:
        single = WLR_FOURCC('P', '0', '1', '0');
        luma = WLR_FOURCC('R', '1', '6', ' ');
        chroma_gr = WLR_FOURCC('G', 'R', '3', '2');
        chroma_rg = WLR_FOURCC('R', 'G', '3', '2');
        format = WLR_HW_P010;
        break;
    default:
        return -1;
    }
    const AVDRMLayerDescriptor *layers = desc->layers;
    if (desc->nb_layers == 1 && layers[0].format == single && layers[0].nb_planes == 2) return format;
    if (desc->nb_layers == 2 && layers[0].nb_planes == 1 && layers[1].nb_planes == 1 &&
        layers[0].format == luma && (layers[1].format == chroma_gr || layers[1].format == chroma_rg))
        return format;
    return -1;
}

/* Maps the VA surface of `slot` to DRM PRIME and describes it in `out`. */
static int export_vaapi(Held *slot, enum AVPixelFormat samples, WlrHwFrame *out) {
    slot->drm = ff.av_frame_alloc();
    if (!slot->drm) return WLR_HW_ERR_ALLOC;
    slot->drm->format = AV_PIX_FMT_DRM_PRIME;
    if (ff.av_hwframe_map(slot->drm, slot->hw, AV_HWFRAME_MAP_READ) < 0) return WLR_HW_ERR_MAP;
    const AVDRMFrameDescriptor *desc = (const AVDRMFrameDescriptor *)slot->drm->data[0];
    int format = layout_format(desc, samples);
    if (format < 0 || desc->nb_objects < 1 || desc->nb_objects > WLR_HW_MAX_OBJECTS) return WLR_HW_ERR_LAYOUT;
    for (int i = 0; i < desc->nb_objects; i++) {
        if (desc->objects[i].format_modifier != desc->objects[0].format_modifier) return WLR_HW_ERR_LAYOUT;
        out->fds[i] = desc->objects[i].fd;
    }
    /* layout_format accepted one layer of two planes or two layers of one. */
    for (int i = 0; i < 2; i++) {
        const AVDRMPlaneDescriptor *plane =
            desc->nb_layers == 1 ? &desc->layers[0].planes[i] : &desc->layers[i].planes[0];
        if (plane->offset < 0 || plane->offset > UINT32_MAX || plane->pitch <= 0 || plane->pitch > UINT32_MAX)
            return WLR_HW_ERR_LAYOUT;
        out->plane_object[i] = plane->object_index;
        out->plane_offset[i] = (uint32_t)plane->offset;
        out->plane_pitch[i] = (uint32_t)plane->pitch;
    }
    out->format = (uint32_t)format;
    out->nb_objects = desc->nb_objects;
    out->modifier = desc->objects[0].format_modifier;
    return WLR_HW_OK;
}

#ifdef WLR_VULKAN
/*
 * The export of `image` of the pool `frames`, made on its first frame; NULL when
 * it is refused. Only one pool is kept: the stream left the previous one.
 */
static const ExportedImage *exported_image(WlrHwDecoder *self, VkDevice device, const AVBufferRef *frames,
                                           const AVVkFrame *image) {
    if (self->exported_count && self->exported[0].frames->data != frames->data) forget_images(self);
    for (int i = 0; i < self->exported_count; i++)
        if (self->exported[i].image == image->img[0]) return &self->exported[i];
    if (self->exported_count == WLR_HW_MAX_IMAGES) return NULL;
    ExportedImage *entry = &self->exported[self->exported_count];
    VkImageDrmFormatModifierPropertiesEXT modifier = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_PROPERTIES_EXT,
    };
    if (self->get_modifier(device, image->img[0], &modifier) != VK_SUCCESS) return NULL;
    entry->image = image->img[0];
    entry->modifier = modifier.drmFormatModifier;
    for (int i = 0; i < 2; i++) {
        VkImageSubresource plane = {
            .aspectMask = i ? VK_IMAGE_ASPECT_MEMORY_PLANE_1_BIT_EXT : VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT,
        };
        VkSubresourceLayout layout;
        self->get_layout(device, image->img[0], &plane, &layout);
        VkDeviceSize offset = (VkDeviceSize)image->offset[0] + layout.offset;
        if (offset > UINT32_MAX || !layout.rowPitch || layout.rowPitch > UINT32_MAX) return NULL;
        entry->offset[i] = (uint32_t)offset;
        entry->pitch[i] = (uint32_t)layout.rowPitch;
    }
    VkMemoryGetFdInfoKHR memory = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
        .memory = image->mem[0],
        .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
    };
    if (!(entry->frames = ff.av_buffer_ref(frames))) return NULL;
    if (self->get_memory_fd(device, &memory, &entry->fd) != VK_SUCCESS) {
        ff.av_buffer_unref(&entry->frames);
        return NULL;
    }
    self->exported_count++;
    return entry;
}

/*
 * Waits for the decode of `slot` and describes its image in `out`. FFmpeg's own
 * DRM mapping submits GPU work for every frame and makes the decoder wait for
 * the reader when it is undone; the owner only reads and the modifiers have no
 * auxiliary data, so the descriptor alone is enough.
 */
static int export_vulkan(WlrHwDecoder *self, Held *slot, enum AVPixelFormat samples, WlrHwFrame *out) {
    AVHWFramesContext *frames = (AVHWFramesContext *)slot->hw->hw_frames_ctx->data;
    AVVulkanFramesContext *images = frames->hwctx;
    VkDevice device = ((AVVulkanDeviceContext *)frames->device_ctx->hwctx)->act_dev;
    AVVkFrame *image = (AVVkFrame *)slot->hw->data[0];
    if (image->img[1] || image->mem[1] || (samples != AV_PIX_FMT_NV12 && samples != AV_PIX_FMT_P010))
        return WLR_HW_ERR_LAYOUT;
    images->lock_frame(frames, image);
    VkSemaphore semaphore = image->sem[0];
    uint64_t decoded = image->sem_value[0];
    images->unlock_frame(frames, image);
    VkSemaphoreWaitInfo wait = {
        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
        .semaphoreCount = 1,
        .pSemaphores = &semaphore,
        .pValues = &decoded,
    };
    if (self->wait_semaphores(device, &wait, WLR_HW_DECODE_NS) != VK_SUCCESS) return WLR_HW_ERR_DECODE;
    const ExportedImage *exported = exported_image(self, device, slot->hw->hw_frames_ctx, image);
    if (!exported) return WLR_HW_ERR_LAYOUT;
    out->format = samples == AV_PIX_FMT_NV12 ? WLR_HW_NV12 : WLR_HW_P010;
    out->nb_objects = 1;
    out->fds[0] = exported->fd;
    out->modifier = exported->modifier;
    for (int i = 0; i < 2; i++) {
        out->plane_offset[i] = exported->offset[i];
        out->plane_pitch[i] = exported->pitch[i];
    }
    return WLR_HW_OK;
}
#endif

static int publish(WlrHwDecoder *self, WlrHwFrame *out) {
    AVFrame *frame = self->frame;
    if (frame->format != self->backend.pixels) {
        ff.av_frame_unref(frame);
        /* The codec chose a software format: the driver does not support this profile. */
        return self->offered ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
    }
    Held *slot = free_slot(self);
    if (!slot) {
        ff.av_frame_unref(frame);
        return WLR_HW_ERR_LIMIT;
    }
    slot->hw = ff.av_frame_alloc();
    if (!slot->hw) {
        ff.av_frame_unref(frame);
        return WLR_HW_ERR_ALLOC;
    }
    ff.av_frame_move_ref(slot->hw, frame);
    memset(out, 0, sizeof *out);
    /* A hardware frame always carries its frames context; its sw_format names the samples. */
    enum AVPixelFormat samples = ((const AVHWFramesContext *)slot->hw->hw_frames_ctx->data)->sw_format;
    int rc;
#ifdef WLR_VULKAN
    if (self->backend.pixels == AV_PIX_FMT_VULKAN) rc = export_vulkan(self, slot, samples, out);
    else
#endif
        rc = export_vaapi(slot, samples, out);
    if (rc != WLR_HW_OK) {
        release(slot);
        return rc;
    }
    const AVFrame *hw = slot->hw;
    out->width = hw->width;
    out->height = hw->height;
    out->pts = hw->best_effort_timestamp != AV_NOPTS_VALUE ? hw->best_effort_timestamp : hw->pts;
    out->duration = hw->duration;
    out->id = slot->id = self->next_id++;
    return WLR_HW_OK;
}

/* Next decoded frame, WLR_HW_EOF at the end of the input, or an error. */
static int wlr_hw_next(WlrHwDecoder *self, WlrHwFrame *out) {
    for (;;) {
        int rc = ff.avcodec_receive_frame(self->codec, self->frame);
        if (rc == 0) return publish(self, out);
        if (rc == AVERROR_EOF) return WLR_HW_EOF;
        if (rc != AVERROR(EAGAIN)) return self->offered ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
        if (self->draining) return WLR_HW_EOF;
        rc = ff.av_read_frame(self->format, self->packet);
        if (rc == AVERROR_EOF) {
            self->draining = 1;
            if (ff.avcodec_send_packet(self->codec, NULL) < 0) return WLR_HW_ERR_DECODE;
            continue;
        }
        if (rc < 0) return WLR_HW_ERR_INPUT;
        if (self->packet->stream_index == self->stream) {
            rc = ff.avcodec_send_packet(self->codec, self->packet);
            ff.av_packet_unref(self->packet);
            /* EAGAIN cannot happen: output was drained (receive returned EAGAIN). */
            if (rc < 0) return self->offered ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
        } else {
            ff.av_packet_unref(self->packet);
        }
    }
}

/* Returns 1 when `id` was held, 0 for an unknown id. */
static int wlr_hw_release(WlrHwDecoder *self, uint64_t id) {
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++)
        if (id && self->held[i].id == id) {
            release(&self->held[i]);
            return 1;
        }
    return 0;
}

static int32_t wlr_hw_held(const WlrHwDecoder *self) {
    int32_t held = 0;
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++) held += self->held[i].id != 0;
    return held;
}

/* Used by the VA-API regression test to read a pixel regardless of tiling. */
static int wlr_hw_test_read_nv12_sample(const WlrHwDecoder *self, uint64_t id, uint8_t out[3]) {
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++) {
        const Held *slot = &self->held[i];
        if (!slot->hw || slot->id != id) continue;
        AVFrame *pixels = ff.av_frame_alloc();
        if (!pixels) return WLR_HW_ERR_ALLOC;
        pixels->format = AV_PIX_FMT_NV12;
        int rc = ff.av_hwframe_transfer_data(pixels, slot->hw, 0);
        if (rc >= 0) {
            out[0] = pixels->data[0][0];
            out[1] = pixels->data[1][0];
            out[2] = pixels->data[1][1];
        }
        ff.av_frame_free(&pixels);
        return rc < 0 ? WLR_HW_ERR_MAP : WLR_HW_OK;
    }
    return WLR_HW_ERR_INPUT;
}

/* The entry points of one FFmpeg major; `struct Shim` in ffi.rs mirrors it. */
typedef struct {
    const char *(*load)(void);
    int (*open)(const char *path, const char *formats, const char *render_node, int32_t interface,
                int32_t extra_frames, WlrHwDecoder **out, WlrHwInfo *info);
    int (*seek)(WlrHwDecoder *self, int64_t pts);
    int (*next)(WlrHwDecoder *self, WlrHwFrame *out);
    int (*release)(WlrHwDecoder *self, uint64_t id);
    int32_t (*held)(const WlrHwDecoder *self);
    void (*close)(WlrHwDecoder *self);
    int (*test_read_nv12_sample)(const WlrHwDecoder *self, uint64_t id, uint8_t out[3]);
} WlrHwShim;

/* build.rs names the only exported symbol of each compiled copy. */
const WlrHwShim WLR_HW_SHIM = {
    .load = load_ffmpeg,
    .open = wlr_hw_open,
    .seek = wlr_hw_seek,
    .next = wlr_hw_next,
    .release = wlr_hw_release,
    .held = wlr_hw_held,
    .close = wlr_hw_close,
    .test_read_nv12_sample = wlr_hw_test_read_nv12_sample,
};
