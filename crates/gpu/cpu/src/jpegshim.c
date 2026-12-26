// TurboJPEG 3 behind a few calls, so Rust carries no enum values from turbojpeg.h.
#include <turbojpeg.h>
#include <stddef.h>

// our pixel order: 0 BGRA, 1 RGBA, 2 RGB, 3 BGR
static int pf(int f) {
    switch (f) {
    case 0: return TJPF_BGRA;
    case 1: return TJPF_RGBA;
    case 2: return TJPF_RGB;
    default: return TJPF_BGR;
    }
}

// 0 4:2:0, 1 4:2:2, 2 4:4:4
static int ss(int s) { return s == 1 ? TJSAMP_422 : s == 2 ? TJSAMP_444 : TJSAMP_420; }

void *jpg_new(int decompress) { return tj3Init(decompress ? TJINIT_DECOMPRESS : TJINIT_COMPRESS); }
void jpg_destroy(void *h) { tj3Destroy(h); }
const char *jpg_error(void *h) { return tj3GetErrorStr(h); }
void jpg_free(unsigned char *b) { tj3Free(b); }

static int params(void *h, int quality, int sub) {
    if (tj3Set(h, TJPARAM_QUALITY, quality) < 0) return -1;
    return tj3Set(h, TJPARAM_SUBSAMP, ss(sub));
}

int jpg_encode(void *h, const unsigned char *px, int w, int pitch, int ht, int fmt, int quality,
               int sub, unsigned char **out, size_t *size) {
    if (params(h, quality, sub) < 0) return -1;
    return tj3Compress8(h, px, w, pitch, ht, pf(fmt), out, size);
}

// I420 planes straight to JPEG 4:2:0 (no RGB round trip; the JPEG keeps the video's YCbCr).
// TurboJPEG assumes full-range BT.601 YCbCr, as JFIF does.
int jpg_encode_i420(void *h, const unsigned char *y, const unsigned char *u, const unsigned char *v,
                    int sy, int su, int sv, int w, int ht, int quality, unsigned char **out,
                    size_t *size) {
    const unsigned char *planes[3] = {y, u, v};
    int strides[3] = {sy, su, sv};
    if (params(h, quality, 0) < 0) return -1;
    return tj3CompressFromYUVPlanes8(h, planes, w, strides, ht, out, size);
}

int jpg_header(void *h, const unsigned char *b, size_t n, int *w, int *ht) {
    if (tj3DecompressHeader(h, b, n) < 0) return -1;
    *w = tj3Get(h, TJPARAM_JPEGWIDTH);
    *ht = tj3Get(h, TJPARAM_JPEGHEIGHT);
    return 0;
}

// after jpg_header on the same handle
int jpg_decode(void *h, const unsigned char *b, size_t n, unsigned char *dst, int pitch, int fmt) {
    return tj3Decompress8(h, b, n, dst, pitch, pf(fmt));
}
