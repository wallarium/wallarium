/*
 * The only code that touches libavformat/libavcodec structures (decision
 * `video/vaapi-decode`). It is compiled against the installed FFmpeg headers,
 * so field layouts always match the libraries it links; Rust sees only the
 * fixed structs below. It runs in the hardware decode helper process, never in
 * the process that renders.
 *
 * Ownership: one WlrHwDecoder owns its format/codec contexts, the VAAPI device
 * and every mapped frame until wlr_hw_release (or wlr_hw_close). Frames are
 * mapped to DRM PRIME after av_hwframe_map, which waits for the VA surface
 * (vaSyncSurface): a published frame is fully decoded.
 */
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

#define WLR_HW_MAX_FRAMES 16
#define WLR_HW_MAX_OBJECTS 4
/* DRM fourcc codes (drm_fourcc.h), without a libdrm build dependency. */
#define WLR_FOURCC(a, b, c, d) \
    ((uint32_t)(a) | ((uint32_t)(b) << 8) | ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))

/* Frame formats shared with hw/ffi.rs (`FORMAT_NV12`, `FORMAT_P010`, read by `HeldFrame::format`). */
enum {
    WLR_HW_NV12 = 0,
    WLR_HW_P010 = 1,
};

/* Result codes shared with hw/ffi.rs. */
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
    while ((codec = av_codec_iterate(&iterator))) {
        if (codec->id != id || !av_codec_is_decoder(codec)) continue;
        for (int i = 0;; i++) {
            const AVCodecHWConfig *config = avcodec_get_hw_config(codec, i);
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
        av_frame_free(&self->held[i].drm);
        av_frame_free(&self->held[i].hw);
        self->held[i].id = 0;
    }
}

void wlr_hw_close(WlrHwDecoder *self) {
    if (!self) return;
    release_all(self);
    av_frame_free(&self->frame);
    av_packet_free(&self->packet);
    avcodec_free_context(&self->codec);
    avformat_close_input(&self->format);
    av_buffer_unref(&self->device);
    av_free(self);
}

/*
 * Opens `path` (the helper's own stdin path) with the same bounds as the CLI
 * decoder: protocol `file` only, `format_whitelist`, probe sizes, max pixels.
 * `extra_frames` VA surfaces beyond the codec's own references back the frames
 * the renderer may still hold.
 */
int wlr_hw_open(const char *path, const char *formats, const char *render_node,
               int32_t extra_frames, WlrHwDecoder **out, WlrHwInfo *info) {
    *out = NULL;
    if (extra_frames < 0 || extra_frames > WLR_HW_MAX_FRAMES) return WLR_HW_ERR_LIMIT;
    /* stderr carries framecrc lines only: library logging would corrupt it. */
    av_log_set_level(AV_LOG_QUIET);
    av_max_alloc(64 << 20);
    WlrHwDecoder *self = av_mallocz(sizeof *self);
    if (!self) return WLR_HW_ERR_ALLOC;
    self->next_id = 1;
    AVDictionary *options = NULL;
    av_dict_set(&options, "protocol_whitelist", "file", 0);
    av_dict_set(&options, "format_whitelist", formats, 0);
    av_dict_set(&options, "probesize", "8388608", 0);
    av_dict_set(&options, "analyzeduration", "2000000", 0);
    int rc = avformat_open_input(&self->format, path, NULL, &options);
    av_dict_free(&options);
    if (rc < 0) goto input;
    if (avformat_find_stream_info(self->format, NULL) < 0) goto input;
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
    if (av_hwdevice_ctx_create(&self->device, AV_HWDEVICE_TYPE_VAAPI, render_node, NULL, 0) < 0) {
        wlr_hw_close(self);
        return WLR_HW_ERR_DEVICE;
    }
    self->codec = avcodec_alloc_context3(decoder);
    if (!self->codec) goto alloc;
    if (avcodec_parameters_to_context(self->codec, stream->codecpar) < 0) goto codec;
    self->codec->opaque = self;
    self->codec->get_format = pick_vaapi;
    self->codec->hw_device_ctx = av_buffer_ref(self->device);
    self->codec->extra_hw_frames = extra_frames;
    self->codec->pkt_timebase = stream->time_base;
    self->codec->thread_count = 1;
    AVDictionary *codec_options = NULL;
    av_dict_set(&codec_options, "max_pixels", "8388608", 0);
    rc = avcodec_open2(self->codec, decoder, &codec_options);
    av_dict_free(&codec_options);
    if (rc < 0 || !self->codec->hw_device_ctx) goto codec;
    self->packet = av_packet_alloc();
    self->frame = av_frame_alloc();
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
int wlr_hw_seek(WlrHwDecoder *self, int64_t pts) {
    if (avformat_seek_file(self->format, self->stream, INT64_MIN, pts, pts, 0) < 0)
        return WLR_HW_ERR_INPUT;
    avcodec_flush_buffers(self->codec);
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
        av_frame_unref(frame);
        /* The codec chose a software format: VAAPI does not support this profile. */
        return self->offered_vaapi ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
    }
    Held *slot = free_slot(self);
    if (!slot) {
        av_frame_unref(frame);
        return WLR_HW_ERR_LIMIT;
    }
    AVFrame *drm = av_frame_alloc();
    AVFrame *hw = av_frame_alloc();
    if (!drm || !hw) {
        av_frame_free(&drm);
        av_frame_free(&hw);
        av_frame_unref(frame);
        return WLR_HW_ERR_ALLOC;
    }
    av_frame_move_ref(hw, frame);
    drm->format = AV_PIX_FMT_DRM_PRIME;
    if (av_hwframe_map(drm, hw, AV_HWFRAME_MAP_READ) < 0) {
        av_frame_free(&drm);
        av_frame_free(&hw);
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
        av_frame_free(&drm);
        av_frame_free(&hw);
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
int wlr_hw_next(WlrHwDecoder *self, WlrHwFrame *out) {
    for (;;) {
        int rc = avcodec_receive_frame(self->codec, self->frame);
        if (rc == 0) return publish(self, out);
        if (rc == AVERROR_EOF) return WLR_HW_EOF;
        if (rc != AVERROR(EAGAIN)) return self->offered_vaapi ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
        if (self->draining) return WLR_HW_EOF;
        rc = av_read_frame(self->format, self->packet);
        if (rc == AVERROR_EOF) {
            self->draining = 1;
            if (avcodec_send_packet(self->codec, NULL) < 0) return WLR_HW_ERR_DECODE;
            continue;
        }
        if (rc < 0) return WLR_HW_ERR_INPUT;
        if (self->packet->stream_index == self->stream) {
            rc = avcodec_send_packet(self->codec, self->packet);
            av_packet_unref(self->packet);
            /* EAGAIN cannot happen: output was drained (receive returned EAGAIN). */
            if (rc < 0) return self->offered_vaapi ? WLR_HW_ERR_DECODE : WLR_HW_ERR_CODEC;
        } else {
            av_packet_unref(self->packet);
        }
    }
}

/* Returns 1 when `id` was held, 0 for an unknown id. */
int wlr_hw_release(WlrHwDecoder *self, uint64_t id) {
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++)
        if (id && self->held[i].id == id) {
            av_frame_free(&self->held[i].drm);
            av_frame_free(&self->held[i].hw);
            self->held[i].id = 0;
            return 1;
        }
    return 0;
}

int32_t wlr_hw_held(const WlrHwDecoder *self) {
    int32_t held = 0;
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++) held += self->held[i].id != 0;
    return held;
}

/* Used by the VA-API regression test to read a pixel regardless of tiling. */
int wlr_hw_test_read_nv12_sample(const WlrHwDecoder *self, uint64_t id, uint8_t out[3]) {
    for (int i = 0; i < WLR_HW_MAX_FRAMES; i++) {
        const Held *slot = &self->held[i];
        if (!slot->hw || slot->id != id) continue;
        AVFrame *pixels = av_frame_alloc();
        if (!pixels) return WLR_HW_ERR_ALLOC;
        pixels->format = AV_PIX_FMT_NV12;
        int rc = av_hwframe_transfer_data(pixels, slot->hw, 0);
        if (rc >= 0) {
            out[0] = pixels->data[0][0];
            out[1] = pixels->data[1][0];
            out[2] = pixels->data[1][1];
        }
        av_frame_free(&pixels);
        return rc < 0 ? WLR_HW_ERR_MAP : WLR_HW_OK;
    }
    return WLR_HW_ERR_INPUT;
}
