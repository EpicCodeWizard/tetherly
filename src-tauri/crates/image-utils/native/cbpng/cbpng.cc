// cbpng: any image file to a PNG file, for ClipBridge for Windows. Decodes with the bundled libvips (plus
// libde265 compiled in, since the bundled libheif has no HEVC decoder), encodes with fpnge or libvips.
// Still images only: animated or multi-page sources return CBPNG_SKIP so the caller keeps the original.
#include <windows.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <string>
#include <vector>

#include <vips/vips.h>
#include <libheif/heif.h>
#include <libheif/heif_plugin.h>
#include "decoder_libde265.h"
#include "fpnge.h"

#define CBPNG_API extern "C" __declspec(dllexport)

// libheif defines this for its in-tree plugins but does not export it; the plugin compiled in here needs a copy.
heif_error heif_error_ok = {heif_error_Ok, heif_suberror_Unspecified, "Success"};

enum { CBPNG_OK = 0, CBPNG_NOT_IMAGE = 1, CBPNG_SKIP = 2, CBPNG_ERROR = 3 };
enum { ENC_VIPS = 0, ENC_FPNGE_SSE4 = 1, ENC_FPNGE_AVX2 = 2 };

struct cbpng_result {
  int width, height, bands, bits, pages;
  int encoder;         // ENC_*
  int lossy;           // 1 when colour had to be converted (CMYK, float, >4 bands...)
  int decode_us, encode_us;
  char loader[64];     // libvips loader nickname, e.g. jpegload, heifload, magickload
};

typedef size_t (*fpnge_encode_fn)(size_t, size_t, const void *, size_t, size_t, size_t, void *, const FPNGEOptions *);

static fpnge_encode_fn g_encode = nullptr;
static int g_encoder = ENC_VIPS;
static bool g_ready = false;

static void set_err(char *err, int errlen, const char *msg) {
  if (!err || errlen <= 0) return;
  if (!msg || !*msg) msg = "unknown error";
  strncpy_s(err, errlen, msg, _TRUNCATE);
}

static void vips_err(char *err, int errlen) {
  set_err(err, errlen, vips_error_buffer());
  vips_error_clear();
}

static std::wstring widen(const char *utf8) {
  int n = MultiByteToWideChar(CP_UTF8, 0, utf8, -1, nullptr, 0);
  std::wstring w(n > 0 ? n - 1 : 0, L'\0');
  if (n > 1) MultiByteToWideChar(CP_UTF8, 0, utf8, -1, w.data(), n);
  return w;
}

static int64_t now_us() {
  LARGE_INTEGER f, c;
  QueryPerformanceFrequency(&f);
  QueryPerformanceCounter(&c);
  return c.QuadPart * 1000000 / f.QuadPart;
}

// dir holds fpnge_avx2.dll / fpnge_sse4.dll. force_encoder: -1 auto, else ENC_*. vips_threads: 0 = libvips default.
CBPNG_API int cbpng_init(const wchar_t *dir, int force_encoder, int vips_threads, char *err, int errlen) {
  if (g_ready) return CBPNG_OK;
  // libvips loads its modules from dir\vips-modules-8.18 with a plain LoadLibrary; their dependencies sit in dir
  if (dir) SetDllDirectoryW(dir);
  if (VIPS_INIT("cbpng")) { vips_err(err, errlen); return CBPNG_ERROR; }
  vips_cache_set_max(0);  // no operation cache: memory stays flat over a long run
  if (vips_threads > 0) vips_concurrency_set(vips_threads);

  heif_init(nullptr);
  heif_error he = heif_register_decoder_plugin(get_decoder_plugin_libde265());
  if (he.code != heif_error_Ok) { set_err(err, errlen, he.message); return CBPNG_ERROR; }

  bool avx2 = IsProcessorFeaturePresent(PF_AVX2_INSTRUCTIONS_AVAILABLE) != 0;
  bool sse41 = IsProcessorFeaturePresent(PF_SSE4_1_INSTRUCTIONS_AVAILABLE) != 0;
  int want = force_encoder >= 0 ? force_encoder : (avx2 ? ENC_FPNGE_AVX2 : sse41 ? ENC_FPNGE_SSE4 : ENC_VIPS);
  if (want == ENC_FPNGE_AVX2 && !avx2) want = sse41 ? ENC_FPNGE_SSE4 : ENC_VIPS;
  if (want == ENC_FPNGE_SSE4 && !sse41) want = ENC_VIPS;
  if (want != ENC_VIPS) {
    std::wstring path = std::wstring(dir ? dir : L".") + (want == ENC_FPNGE_AVX2 ? L"\\fpnge_avx2.dll" : L"\\fpnge_sse4.dll");
    HMODULE m = LoadLibraryExW(path.c_str(), nullptr, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32);
    g_encode = m ? (fpnge_encode_fn)GetProcAddress(m, "FPNGEEncode") : nullptr;
    g_encoder = g_encode ? want : ENC_VIPS;
  }
  g_ready = true;
  return CBPNG_OK;
}

CBPNG_API int cbpng_encoder() { return g_encoder; }

// Loaders whose output is never treated as a still picture.
static bool is_skipped_loader(const char *nick) {
  return strstr(nick, "gifload") || strstr(nick, "pdfload") || strstr(nick, "matrixload") || strstr(nick, "csvload") ||
         strstr(nick, "openslideload");
}

static uint32_t adler32(const uint8_t *p, size_t n) {
  uint32_t a = 1, b = 0;
  while (n) {
    size_t k = n < 5552 ? n : 5552;
    n -= k;
    while (k--) { a += *p++; b += a; }
    a %= 65521; b %= 65521;
  }
  return (b << 16) | a;
}

// iCCP as stored (uncompressed) zlib blocks: profiles are a few KB, so real deflate is not worth a zlib dependency.
static std::vector<char> iccp_chunk(const uint8_t *icc, size_t n) {
  std::vector<char> out;
  const char name[] = "ICC Profile";
  out.insert(out.end(), name, name + sizeof(name));  // includes the NUL
  out.push_back(0);                                   // compression method: deflate
  out.push_back(0x78); out.push_back(0x01);           // zlib header, no dictionary
  size_t off = 0;
  do {
    size_t k = n - off > 65535 ? 65535 : n - off;
    bool last = off + k == n;
    out.push_back(last ? 1 : 0);
    out.push_back((char)(k & 0xff)); out.push_back((char)(k >> 8));
    out.push_back((char)(~k & 0xff)); out.push_back((char)((~k >> 8) & 0xff));
    out.insert(out.end(), (const char *)icc + off, (const char *)icc + off + k);
    off += k;
  } while (off < n);
  uint32_t a = adler32(icc, n);
  out.push_back((char)(a >> 24)); out.push_back((char)(a >> 16)); out.push_back((char)(a >> 8)); out.push_back((char)a);
  return out;
}

static bool write_file(const char *path_utf8, const void *data, size_t n) {
  std::wstring w = widen(path_utf8);
  HANDLE h = CreateFileW(w.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
  if (h == INVALID_HANDLE_VALUE) return false;
  const char *p = (const char *)data;
  bool ok = true;
  while (n && ok) {
    DWORD k = n > (1u << 30) ? (1u << 30) : (DWORD)n, wrote = 0;
    ok = WriteFile(h, p, k, &wrote, nullptr) && wrote == k;
    p += k; n -= k;
  }
  CloseHandle(h);
  return ok;
}

static void swap_in(VipsImage **img, VipsImage *out) { g_object_unref(*img); *img = out; }

CBPNG_API int cbpng_convert(const char *in, const char *out, cbpng_result *r, char *err, int errlen) {
  memset(r, 0, sizeof(*r));
  if (!g_ready) { set_err(err, errlen, "not initialised"); return CBPNG_ERROR; }
  int64_t t0 = now_us();

  const char *loader = vips_foreign_find_load(in);
  if (!loader) { vips_error_clear(); set_err(err, errlen, "not an image"); return CBPNG_NOT_IMAGE; }
  const char *nick = vips_nickname_find(g_type_from_name(loader));
  strncpy_s(r->loader, sizeof(r->loader), nick ? nick : loader, _TRUNCATE);
  if (is_skipped_loader(r->loader)) { set_err(err, errlen, "animated or document format"); return CBPNG_SKIP; }

  VipsImage *img = vips_image_new_from_file(in, nullptr);
  if (!img) { vips_err(err, errlen); return CBPNG_NOT_IMAGE; }
  // animations (pages with a delay) keep their format; still collections give their primary or first image
  r->pages = vips_image_get_n_pages(img);
  if (r->pages > 1 && vips_image_get_typeof(img, "delay")) {
    g_object_unref(img);
    set_err(err, errlen, "animated");
    return CBPNG_SKIP;
  }

  VipsImage *t = nullptr;
  if (vips_autorot(img, &t, nullptr)) { g_object_unref(img); vips_err(err, errlen); return CBPNG_ERROR; }
  swap_in(&img, t);

  if (img->Coding != VIPS_CODING_NONE) {
    if (vips_image_decode(img, &t)) { g_object_unref(img); vips_err(err, errlen); return CBPNG_ERROR; }
    swap_in(&img, t);
  }
  // PNG holds 1-4 bands of 8 or 16-bit unsigned grey/RGB. Anything else is converted (lossy by nature).
  VipsInterpretation interp = vips_image_get_interpretation(img);
  bool colour_ok = interp == VIPS_INTERPRETATION_sRGB || interp == VIPS_INTERPRETATION_RGB16 ||
                   interp == VIPS_INTERPRETATION_B_W || interp == VIPS_INTERPRETATION_GREY16 ||
                   interp == VIPS_INTERPRETATION_RGB || interp == VIPS_INTERPRETATION_MULTIBAND;
  bool format_ok = img->BandFmt == VIPS_FORMAT_UCHAR || img->BandFmt == VIPS_FORMAT_USHORT;
  if (!colour_ok || !format_ok) {
    VipsInterpretation target = img->BandFmt == VIPS_FORMAT_USHORT ? VIPS_INTERPRETATION_RGB16 : VIPS_INTERPRETATION_sRGB;
    if (vips_colourspace(img, &t, target, nullptr)) { g_object_unref(img); vips_err(err, errlen); return CBPNG_ERROR; }
    swap_in(&img, t);
    r->lossy = 1;
    if (img->BandFmt != VIPS_FORMAT_UCHAR && img->BandFmt != VIPS_FORMAT_USHORT) {
      if (vips_cast_uchar(img, &t, nullptr)) { g_object_unref(img); vips_err(err, errlen); return CBPNG_ERROR; }
      swap_in(&img, t);
    }
  }
  if (img->Bands > 4) {
    if (vips_extract_band(img, &t, 0, "n", 4, nullptr)) { g_object_unref(img); vips_err(err, errlen); return CBPNG_ERROR; }
    swap_in(&img, t);
    r->lossy = 1;
  }

  r->width = img->Xsize; r->height = img->Ysize; r->bands = img->Bands;
  int bytes = img->BandFmt == VIPS_FORMAT_USHORT ? 2 : 1;
  r->bits = bytes * 8;

  if (!g_encode) {
    // libvips' own encoder (libspng): keeps the ICC profile itself.
    int64_t t1 = now_us();
    int rc = vips_pngsave(img, out, "compression", 1, "interlace", FALSE, "keep", VIPS_FOREIGN_KEEP_ICC, nullptr);
    r->decode_us = 0;  // decode happens lazily inside pngsave
    r->encode_us = (int)(now_us() - t1);
    r->encoder = ENC_VIPS;
    g_object_unref(img);
    if (rc) { vips_err(err, errlen); return CBPNG_ERROR; }
    return CBPNG_OK;
  }

  size_t n = 0;
  uint8_t *px = (uint8_t *)vips_image_write_to_memory(img, &n);
  if (!px) { g_object_unref(img); vips_err(err, errlen); return CBPNG_ERROR; }
  if (bytes == 2) {  // PNG stores 16-bit samples big-endian
    uint16_t *s = (uint16_t *)px;
    for (size_t i = 0, m = n / 2; i < m; i++) s[i] = _byteswap_ushort(s[i]);
  }

  std::vector<char> iccp;
  const void *icc = nullptr;
  size_t icc_len = 0;
  if (!r->lossy && vips_image_get_typeof(img, VIPS_META_ICC_NAME) &&
      !vips_image_get_blob(img, VIPS_META_ICC_NAME, &icc, &icc_len) && icc_len > 0 && icc_len < (1u << 26))
    iccp = iccp_chunk((const uint8_t *)icc, icc_len);
  g_object_unref(img);
  int64_t t1 = now_us();
  r->decode_us = (int)(t1 - t0);

  FPNGEOptions o;
  FPNGEFillOptions(&o, FPNGE_COMPRESS_LEVEL_DEFAULT, FPNGE_CICP_NONE);
  FPNGEAdditionalChunk chunk;
  if (!iccp.empty()) {
    memcpy(chunk.name, "iCCP", 4);
    chunk.data = iccp.data();
    chunk.data_size = (int)iccp.size();
    o.additional_chunks = &chunk;
    o.num_additional_chunks = 1;
  }
  size_t cap = FPNGEOutputAllocSize(bytes, r->bands, r->width, r->height);
  void *png = malloc(cap);
  if (!png) { g_free(px); set_err(err, errlen, "out of memory"); return CBPNG_ERROR; }
  size_t len = g_encode(bytes, r->bands, px, r->width, (size_t)r->width * r->bands * bytes, r->height, png, &o);
  g_free(px);
  bool ok = len > 0 && write_file(out, png, len);
  free(png);
  r->encode_us = (int)(now_us() - t1);
  r->encoder = g_encoder;
  if (!ok) { set_err(err, errlen, "could not write the png"); return CBPNG_ERROR; }
  return CBPNG_OK;
}
