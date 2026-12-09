#pragma once
// Jitter buffer with drift compensation for an output whose clock is not the phone's: a linear
// resampler nudged by a PI controller that holds the cushion left after each render at the target.
#include <stdint.h>
#include <string.h>
#include <vector>
#include "pcm.h"

namespace cm {

struct JitterConfig {
    double targetMs = 4.0;    // fill the controller holds
    double catchUpMs = 60.0;  // drop back to the target above this (0 = never)
    double maxPpm = 2000.0;   // drift correction limit
    // critically damped, ~2.5 s time constant (1000 ppm moves the fill 1 ms per second)
    double gainPpmPerMs = 400;      // proportional: ppm per ms of error
    double integralPpmPerMsS = 40;  // integral: ppm per ms of error per second
    bool autoGrow = true;     // raise the target after each underrun
    double growMs = 0.5;
    double maxTargetMs = 40.0;
};

class JitterBuffer {
public:
    void configure(uint32_t srcRate, uint32_t srcChannels, uint32_t dstRate, uint32_t dstChannels, const JitterConfig& c) {
        cfg_ = c;
        srcRate_ = srcRate;
        srcCh_ = srcChannels;
        dstRate_ = dstRate;
        dstCh_ = dstChannels;
        cap_ = 1u << 16;
        fifo_.assign((size_t)cap_ * srcCh_, 0.0f);
        head_ = tail_ = 0;
        pos_ = 0;
        primed_ = false;
        avgFill_ = 0;
        targetMs_ = c.targetMs;
        baseStep_ = (double)srcRate / (double)dstRate;
        ppm_ = 0;
        integral_ = 0;
    }

    void push(const float* in, uint32_t frames) {
        const uint64_t free = cap_ - (head_ - tail_);
        if (frames > free) {  // cannot happen with sane targets; keep the newest
            const uint64_t drop = frames - free;
            tail_ += drop;
            dropped_ += drop;
        }
        for (uint32_t i = 0; i < frames; ++i)
            memcpy(&fifo_[(size_t)((head_ + i) & (cap_ - 1)) * srcCh_], in + (size_t)i * srcCh_, srcCh_ * sizeof(float));
        head_ += frames;
    }

    // writes exactly `frames`; returns how many had to be silence
    uint32_t render(float* out, uint32_t frames) {
        const double need = frames * baseStep_ * (1.0 + cfg_.maxPpm * 1e-6) + 2.0;  // source frames this call can use
        const double targetFrames = targetMs_ * srcRate_ / 1000.0;
        const double fill = (double)(head_ - tail_);
        if (!primed_) {
            if (fill + 1e-9 >= need + targetFrames) {
                // start from the newest audio
                const uint64_t keep = (uint64_t)(need + targetFrames + 0.5);
                if ((uint64_t)fill > keep) {
                    dropped_ += (uint64_t)fill - keep;
                    tail_ = head_ - keep;
                }
                primed_ = true;
                avgFill_ = targetMs_;
                pos_ = 0;
            } else {
                memset(out, 0, (size_t)frames * dstCh_ * sizeof(float));
                return 0;  // waiting for a period plus the target: not an underrun
            }
        }
        if (cfg_.catchUpMs > 0 && (fill - need) * 1000.0 / srcRate_ > cfg_.catchUpMs) {
            const uint64_t keep = (uint64_t)(need + targetFrames);
            tail_ += (head_ - tail_) - keep;
            dropped_ += (uint64_t)fill - keep;
            ++catchUps_;
            avgFill_ = targetMs_;
        }
        const double err = avgFill_ - targetMs_;
        integral_ += err * cfg_.integralPpmPerMsS * frames / dstRate_;
        integral_ = integral_ > cfg_.maxPpm ? cfg_.maxPpm : integral_ < -cfg_.maxPpm ? -cfg_.maxPpm : integral_;
        double ppm = err * cfg_.gainPpmPerMs + integral_;
        ppm = ppm > cfg_.maxPpm ? cfg_.maxPpm : ppm < -cfg_.maxPpm ? -cfg_.maxPpm : ppm;
        ppm_ = ppm;
        const double step = baseStep_ * (1.0 + ppm * 1e-6);
        float a[8], b[8], mixed[8];
        uint32_t i = 0;
        for (; i < frames; ++i) {
            const uint64_t i0 = (uint64_t)pos_;
            if (tail_ + i0 + 1 >= head_) break;  // need frames i0 and i0+1
            const double frac = pos_ - (double)i0;
            const float* f0 = &fifo_[(size_t)((tail_ + i0) & (cap_ - 1)) * srcCh_];
            const float* f1 = &fifo_[(size_t)((tail_ + i0 + 1) & (cap_ - 1)) * srcCh_];
            for (uint32_t c = 0; c < srcCh_ && c < 8; ++c) {
                a[c] = f0[c];
                b[c] = f1[c];
                mixed[c] = (float)(a[c] + (b[c] - a[c]) * frac);
            }
            pcm::mapFrame(mixed, srcCh_, out + (size_t)i * dstCh_, dstCh_);
            pos_ += step;
        }
        const uint64_t used = (uint64_t)pos_;
        tail_ += used;
        pos_ -= (double)used;
        // smoothed over ~50 calls
        avgFill_ += 0.02 * (fillMs() - avgFill_);
        if (i < frames) {
            memset(out + (size_t)i * dstCh_, 0, (size_t)(frames - i) * dstCh_ * sizeof(float));
            ++underruns_;
            primed_ = false;
            if (cfg_.autoGrow && targetMs_ + cfg_.growMs <= cfg_.maxTargetMs) targetMs_ += cfg_.growMs;
            return frames - i;
        }
        return 0;
    }

    void reset() {
        head_ = tail_ = 0;
        pos_ = 0;
        primed_ = false;
    }

    uint64_t fillFrames() const { return head_ - tail_; }
    double fillMs() const { return srcRate_ ? (double)(head_ - tail_) * 1000.0 / srcRate_ : 0; }
    double targetMs() const { return targetMs_; }
    double ppm() const { return ppm_; }
    bool primed() const { return primed_; }
    uint64_t underruns() const { return underruns_; }
    uint64_t catchUps() const { return catchUps_; }
    uint64_t droppedFrames() const { return dropped_; }
    uint32_t srcRate() const { return srcRate_; }
    uint32_t srcChannels() const { return srcCh_; }

private:
    JitterConfig cfg_;
    std::vector<float> fifo_;
    uint64_t cap_ = 0, head_ = 0, tail_ = 0;
    double pos_ = 0, baseStep_ = 1, avgFill_ = 0, targetMs_ = 0, ppm_ = 0, integral_ = 0;
    uint32_t srcRate_ = 48000, srcCh_ = 1, dstRate_ = 48000, dstCh_ = 2;
    bool primed_ = false;
    uint64_t underruns_ = 0, catchUps_ = 0, dropped_ = 0;
};

// Fixed-ratio linear resampler; no drift control, since the consumer takes whatever arrives.
class StreamResampler {
public:
    void configure(uint32_t srcRate, uint32_t srcCh, uint32_t dstRate, uint32_t dstCh) {
        srcCh_ = srcCh;
        dstCh_ = dstCh;
        step_ = (double)srcRate / (double)dstRate;
        same_ = srcRate == dstRate;
        pos_ = 0;
        havePrev_ = false;
    }

    uint32_t process(const float* in, uint32_t n, float* out, uint32_t maxOut) {
        if (same_) {
            const uint32_t m = n < maxOut ? n : maxOut;
            for (uint32_t i = 0; i < m; ++i) pcm::mapFrame(in + (size_t)i * srcCh_, srcCh_, out + (size_t)i * dstCh_, dstCh_);
            return m;
        }
        uint32_t o = 0;
        float a[8], mixed[8];
        for (uint32_t i = 0; i < n; ++i) {
            const float* cur = in + (size_t)i * srcCh_;
            if (!havePrev_) {
                memcpy(prev_, cur, srcCh_ * sizeof(float));
                havePrev_ = true;
                continue;
            }
            // outputs between prev (at 0) and cur (at 1)
            while (pos_ < 1.0 && o < maxOut) {
                for (uint32_t c = 0; c < srcCh_ && c < 8; ++c) {
                    a[c] = prev_[c];
                    mixed[c] = (float)(a[c] + (cur[c] - a[c]) * pos_);
                }
                pcm::mapFrame(mixed, srcCh_, out + (size_t)o * dstCh_, dstCh_);
                ++o;
                pos_ += step_;
            }
            pos_ -= 1.0;
            memcpy(prev_, cur, srcCh_ * sizeof(float));
        }
        return o;
    }

    uint32_t maxOutput(uint32_t n) const { return (uint32_t)(n / step_) + 2; }

private:
    float prev_[8] = {};
    uint32_t srcCh_ = 1, dstCh_ = 1;
    double step_ = 1, pos_ = 0;
    bool same_ = true, havePrev_ = false;
};

}  // namespace cm
