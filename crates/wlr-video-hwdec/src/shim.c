/*
 * The only code that touches libavformat/libavcodec structures (decision
 * `video/vaapi-decode`). It is compiled against the headers of the FFmpeg major
 * whose libraries it loads, so field layouts always match them; Rust sees only
 * the fixed structs below and the WlrHwShim table at the end. It runs in the
 * hardware decode helper process, never in the process that renders.
 *
 * Ownership: one WlrHwDecoder owns its format/codec contexts, the VAAPI device
 * and every mapped frame until wlr_hw_release (or wlr_hw_close). Frames are
 * mapped to DRM PRIME after av_hwframe_map, which waits for the VA surface
 * (vaSyncSurface): a published frame is fully decoded.
 */
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <stdint.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/pixfmt.h>
#include <libavutil/log.h>
#include <libavutil/mem.h>
#include <libavutil/version.h>

#define WLR_HW_MAX_FRAMES 16
#define WLR_HW_MAX_OBJECTS 4
/* DRM fourcc codes (drm_fourcc.h), without a libdrm build dependency. */
#define WLR_FOURCC(a, b, c, d) \
    ((uint32_t)(a) | ((uint32_t)(b) << 8) | ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))

/* Frame formats shared with ffi.rs (`FORMAT_NV12`, `FORMAT_P010`, read by `HeldFrame::format`). */
enum {
    WLR_HW_NV12 = 0,
    WLR_HW_P010 = 1,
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
    int32_t fds[WLR_HW_MAX_OBJECTS]; /* borrowed: valid until release */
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

typedef struct {
    uint64_t id;
    AVFrame *hw;
    AVFrame *drm;
} Held;

typedef struct WlrHwDecoder {
    AVFormatContext *format;
    AVCodecContext *codec;
    AVBufferRef *device;
    AVPacket *packet;
    AVFrame *frame;
    int stream;
    int draining;
    int offered_vaapi;
    uint64_t next_id;
    Held held[WLR_HW_MAX_FRAMES];
} WlrHwDecoder;

static enum AVPixelFormat pick_vaapi(AVCodecContext *codec, const enum AVPixelFormat *formats) {
    WlrHwDecoder *self = codec->opaque;
    for (; *formats != AV_PIX_FMT_NONE; formats++) {
        if (*formats == AV_PIX_FMT_VAAPI) {
            self->offered_vaapi = 1;
            return AV_PIX_FMT_VAAPI;
        }
    }
    /* No software fallback inside the helper: the owner decodes on the CPU path. */
    return AV_PIX_FMT_NONE;
}

/*
 * The first registered decoder of `id` that decodes through a VA-API device
 * context. The default decoder of a codec need not be one (AV1: libdav1d before
 * the native decoder), so asking avcodec_find_decoder would refuse codecs the
 * driver offers.
 */
static const AVCodec *vaapi_decoder(enum AVCodecID id) {
    void *iterator = NULL;
    const AVCodec *codec;
    while ((codec = ff.av_codec_iterate(&iterator))) {
        if (codec->id != id || !ff.av_codec_is_decoder(codec)) continue;
        for (int i = 0;; i++) {
            const AVCodecHWConfig *config = ff.avcodec_get_hw_config(codec, i);
            if (!config) break;
            if (config->device_type == AV_HWDEVICE_TYPE_VAAPI &&
                (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX))
                return codec;
        }
    }
    return NULL;
}

static void release_all(WlrHwDecoder *self) {
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++) {
        ff.av_frame_free(&self->held[i].drm);
        ff.av_frame_free(&self->held[i].hw);
        self->held[i].id = 0;
    }
}

static void wlr_hw_close(WlrHwDecoder *self) {
    if (!self) return;
    release_all(self);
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
 * `extra_frames` VA surfaces beyond the codec's own references back the frames
 * the renderer may still hold.
 */
static int wlr_hw_open(const char *path, const char *formats, const char *render_node,
                       int32_t extra_frames, WlrHwDecoder **out, WlrHwInfo *info) {
    *out = NULL;
    if (extra_frames < 0 || extra_frames > WLR_HW_MAX_FRAMES) return WLR_HW_ERR_LIMIT;
    /* stderr carries framecrc lines only: library logging would corrupt it. */
    ff.av_log_set_level(AV_LOG_QUIET);
    ff.av_max_alloc(64 << 20);
    WlrHwDecoder *self = ff.av_mallocz(sizeof *self);
    if (!self) return WLR_HW_ERR_ALLOC;
    self->next_id = 1;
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
    const AVCodec *decoder = vaapi_decoder(stream->codecpar->codec_id);
    if (!decoder) goto codec;
    for (unsigned i = 0; i < self->format->nb_streams; i++)
        if (self->format->streams[i] != stream) self->format->streams[i]->discard = AVDISCARD_ALL;
    if (ff.av_hwdevice_ctx_create(&self->device, AV_HWDEVICE_TYPE_VAAPI, render_node, NULL, 0) < 0) {
        wlr_hw_close(self);
        return WLR_HW_ERR_DEVICE;
    }
    self->codec = ff.avcodec_alloc_context3(decoder);
    if (!self->codec) goto alloc;
    if (ff.avcodec_parameters_to_context(self->codec, stream->codecpar) < 0) goto codec;
    self->codec->opaque = self;
    self->codec->get_format = pick_vaapi;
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

static int publish(WlrHwDecoder *self, WlrHwFrame *out) {
    AVFrame *frame = self->frame;
    if (frame->format != AV_PIX_FMT_VAAPI) {
        ff.av_frame_unref(frame);
        /* The codec chose a software format: VAAPI does not support this profile. */
        return self->offered_vaapi ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
    }
    Held *slot = free_slot(self);
    if (!slot) {
        ff.av_frame_unref(frame);
        return WLR_HW_ERR_LIMIT;
    }
    AVFrame *drm = ff.av_frame_alloc();
    AVFrame *hw = ff.av_frame_alloc();
    if (!drm || !hw) {
        ff.av_frame_free(&drm);
        ff.av_frame_free(&hw);
        ff.av_frame_unref(frame);
        return WLR_HW_ERR_ALLOC;
    }
    ff.av_frame_move_ref(hw, frame);
    drm->format = AV_PIX_FMT_DRM_PRIME;
    if (ff.av_hwframe_map(drm, hw, AV_HWFRAME_MAP_READ) < 0) {
        ff.av_frame_free(&drm);
        ff.av_frame_free(&hw);
        return WLR_HW_ERR_MAP;
    }
    const AVDRMFrameDescriptor *desc = (const AVDRMFrameDescriptor *)drm->data[0];
    memset(out, 0, sizeof *out);
    int planes = 0;
    for (int l = 0; l < desc->nb_layers; l++)
        for (int p = 0; p < desc->layers[l].nb_planes; p++) {
            if (planes < 2) {
                out->plane_object[planes] = desc->layers[l].planes[p].object_index;
                out->plane_offset[planes] = (uint32_t)desc->layers[l].planes[p].offset;
                out->plane_pitch[planes] = (uint32_t)desc->layers[l].planes[p].pitch;
                if (desc->layers[l].planes[p].offset < 0 || desc->layers[l].planes[p].offset > UINT32_MAX ||
                    desc->layers[l].planes[p].pitch <= 0 || desc->layers[l].planes[p].pitch > UINT32_MAX)
                    planes = 99;
            }
            planes++;
        }
    int same_modifier = 1;
    for (int i = 1; i < desc->nb_objects; i++)
        same_modifier &= desc->objects[i].format_modifier == desc->objects[0].format_modifier;
    /* A VAAPI frame always carries its frames context; its sw_format names the samples. */
    const AVHWFramesContext *frames = (const AVHWFramesContext *)hw->hw_frames_ctx->data;
    int format = planes == 2 ? layout_format(desc, frames->sw_format) : -1;
    if (format < 0 || desc->nb_objects < 1 || desc->nb_objects > WLR_HW_MAX_OBJECTS || !same_modifier) {
        ff.av_frame_free(&drm);
        ff.av_frame_free(&hw);
        return WLR_HW_ERR_LAYOUT;
    }
    out->format = (uint32_t)format;
    out->nb_objects = desc->nb_objects;
    out->modifier = desc->objects[0].format_modifier;
    for (int i = 0; i < desc->nb_objects; i++) out->fds[i] = desc->objects[i].fd;
    out->width = hw->width;
    out->height = hw->height;
    out->pts = hw->best_effort_timestamp != AV_NOPTS_VALUE ? hw->best_effort_timestamp : hw->pts;
    out->duration = hw->duration;
    out->id = self->next_id++;
    slot->id = out->id;
    slot->hw = hw;
    slot->drm = drm;
    return WLR_HW_OK;
}

/* Next decoded frame, WLR_HW_EOF at the end of the input, or an error. */
static int wlr_hw_next(WlrHwDecoder *self, WlrHwFrame *out) {
    for (;;) {
        int rc = ff.avcodec_receive_frame(self->codec, self->frame);
        if (rc == 0) return publish(self, out);
        if (rc == AVERROR_EOF) return WLR_HW_EOF;
        if (rc != AVERROR(EAGAIN)) return self->offered_vaapi ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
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
            if (rc < 0) return self->offered_vaapi ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
        } else {
            ff.av_packet_unref(self->packet);
        }
    }
}

/* Returns 1 when `id` was held, 0 for an unknown id. */
static int wlr_hw_release(WlrHwDecoder *self, uint64_t id) {
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++)
        if (id && self->held[i].id == id) {
            ff.av_frame_free(&self->held[i].drm);
            ff.av_frame_free(&self->held[i].hw);
            self->held[i].id = 0;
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
    int (*open)(const char *path, const char *formats, const char *render_node, int32_t extra_frames,
                WlrHwDecoder **out, WlrHwInfo *info);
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
