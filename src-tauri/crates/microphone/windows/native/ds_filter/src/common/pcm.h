#pragma once
// Sample conversion between the wire formats and float32, and channel mapping.
#include <stdint.h>
#include <string.h>
#include "wire.h"

namespace cm::pcm {

inline void toFloat(const uint8_t* in, uint8_t fmt, uint32_t samples, float* out) {
    switch (fmt) {
    case wire::kF32:
        memcpy(out, in, (size_t)samples * 4);
        break;
    case wire::kS16:
        for (uint32_t i = 0; i < samples; ++i) {
            int16_t v;
            memcpy(&v, in + 2 * i, 2);
            out[i] = (float)v * (1.0f / 32768.0f);
        }
        break;
    case wire::kS24:
        for (uint32_t i = 0; i < samples; ++i) {
            const uint8_t* b = in + 3 * i;
            const int32_t v = (int32_t)((uint32_t)b[0] << 8 | (uint32_t)b[1] << 16 | (uint32_t)b[2] << 24) >> 8;
            out[i] = (float)v * (1.0f / 8388608.0f);
        }
        break;
    case wire::kS32:
        for (uint32_t i = 0; i < samples; ++i) {
            int32_t v;
            memcpy(&v, in + 4 * i, 4);
            out[i] = (float)((double)v * (1.0 / 2147483648.0));
        }
        break;
    default:
        memset(out, 0, (size_t)samples * 4);
    }
}

inline int16_t toS16(float x) {
    float v = x * 32768.0f;
    v = v > 32767.0f ? 32767.0f : v < -32768.0f ? -32768.0f : v;
    return (int16_t)(v >= 0 ? v + 0.5f : v - 0.5f);
}

// mono fans out, many to mono averages, otherwise 1:1 with extra outputs silent
inline void mapFrame(const float* src, uint32_t srcCh, float* dst, uint32_t dstCh) {
    if (srcCh == dstCh) {
        for (uint32_t c = 0; c < dstCh; ++c) dst[c] = src[c];
    } else if (srcCh == 1) {
        for (uint32_t c = 0; c < dstCh; ++c) dst[c] = src[0];
    } else if (dstCh == 1) {
        float s = 0;
        for (uint32_t c = 0; c < srcCh; ++c) s += src[c];
        dst[0] = s / (float)srcCh;
    } else {
        for (uint32_t c = 0; c < dstCh; ++c) dst[c] = c < srcCh ? src[c] : 0.0f;
    }
}

}  // namespace cm::pcm
