// Thin C layer over libavcodec so Rust never depends on FFmpeg struct layouts.
#include <libavcodec/avcodec.h>
#include <libavutil/frame.h>
#include <libavutil/pixdesc.h>
#include <string.h>

typedef struct ffd {
    AVCodecContext *c;
    AVPacket *pkt;
    AVFrame *frm;
} ffd;

typedef struct ffd_frame {
    const uint8_t *data[3];
    int linesize[3];
    int width, height;
    int format;      // AVPixelFormat
    int full_range;  // AVCOL_RANGE_JPEG
    int matrix, primaries, transfer;
    int64_t pts;
    int key;
    int decode_error;
    void *av;        // AVFrame*, only for ffd_frame_take
} ffd_frame;

enum { FFD_LOW_DELAY = 1, FFD_FAST = 2, FFD_FRAME_THREADS = 4 };

ffd *ffd_open(int hevc, int threads, int flags, const uint8_t *extra, int extra_len) {
    const AVCodec *codec = avcodec_find_decoder(hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);
    if (!codec) return NULL;
    ffd *d = av_mallocz(sizeof(ffd));
    if (!d) return NULL;
    d->c = avcodec_alloc_context3(codec);
    d->pkt = av_packet_alloc();
    d->frm = av_frame_alloc();
    if (!d->c || !d->pkt || !d->frm) goto fail;
    if (flags & FFD_LOW_DELAY) d->c->flags |= AV_CODEC_FLAG_LOW_DELAY;
    if (flags & FFD_FAST) d->c->flags2 |= AV_CODEC_FLAG2_FAST;
    // frame threads add (threads - 1) frames of delay, so slices only unless asked
    d->c->thread_type = (flags & FFD_FRAME_THREADS) ? FF_THREAD_FRAME : FF_THREAD_SLICE;
    d->c->thread_count = threads;
    if (extra && extra_len > 0) {
        d->c->extradata = av_mallocz(extra_len + AV_INPUT_BUFFER_PADDING_SIZE);
        if (!d->c->extradata) goto fail;
        memcpy(d->c->extradata, extra, extra_len);
        d->c->extradata_size = extra_len;
    }
    if (avcodec_open2(d->c, codec, NULL) < 0) goto fail;
    return d;
fail:
    avcodec_free_context(&d->c);
    av_packet_free(&d->pkt);
    av_frame_free(&d->frm);
    av_free(d);
    return NULL;
}

// Borrowed bytes: libavcodec takes one padded copy itself (non-refcounted packet).
int ffd_send(ffd *d, const uint8_t *data, int size, int64_t pts) {
    if (!data) return avcodec_send_packet(d->c, NULL);
    d->pkt->data = (uint8_t *)data;
    d->pkt->size = size;
    d->pkt->pts = pts;
    int r = avcodec_send_packet(d->c, d->pkt);
    d->pkt->data = NULL;
    d->pkt->size = 0;
    return r;
}

static void fill(const AVFrame *f, ffd_frame *o) {
    for (int i = 0; i < 3; i++) { o->data[i] = f->data[i]; o->linesize[i] = f->linesize[i]; }
    o->width = f->width;
    o->height = f->height;
    o->format = f->format;
    o->full_range = f->color_range == AVCOL_RANGE_JPEG;
    o->matrix = f->colorspace;
    o->primaries = f->color_primaries;
    o->transfer = f->color_trc;
    o->pts = f->pts;
    o->key = (f->flags & AV_FRAME_FLAG_KEY) != 0;
    o->decode_error = f->decode_error_flags != 0 || (f->flags & AV_FRAME_FLAG_CORRUPT) != 0;
    o->av = NULL;
}

// 0: frame in *o (valid until the next receive), 1: needs input, 2: end of stream, <0: error
int ffd_receive(ffd *d, ffd_frame *o) {
    av_frame_unref(d->frm);
    int r = avcodec_receive_frame(d->c, d->frm);
    if (r == AVERROR(EAGAIN)) return 1;
    if (r == AVERROR_EOF) return 2;
    if (r < 0) return r;
    fill(d->frm, o);
    return 0;
}

// Moves the last received frame out (refcounted, no pixel copy); release with ffd_frame_free.
int ffd_frame_take(ffd *d, ffd_frame *o) {
    AVFrame *f = av_frame_alloc();
    if (!f) return AVERROR(ENOMEM);
    av_frame_move_ref(f, d->frm);
    fill(f, o);
    o->av = f;
    return 0;
}

void ffd_frame_free(void *av) {
    AVFrame *f = av;
    av_frame_free(&f);
}

void ffd_flush(ffd *d) { avcodec_flush_buffers(d->c); }

int ffd_delay(ffd *d) { return d->c->has_b_frames; }

void ffd_close(ffd *d) {
    if (!d) return;
    avcodec_free_context(&d->c);
    av_packet_free(&d->pkt);
    av_frame_free(&d->frm);
    av_free(d);
}

unsigned ffd_version(void) { return avcodec_version(); }
