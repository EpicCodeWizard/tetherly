// DirectShow audio capture source, in-process in each app: delivers each phone packet from the
// shared ring as soon as it is published, in the format the app negotiated.
#include "ds_filter.h"
#include "ids.h"
#include "diag.h"
#include "pcm.h"
#include <avrt.h>
#include <stdio.h>
#include <algorithm>

using namespace cm;

namespace {

constexpr uint32_t kDefaultRate = 48000, kDefaultChannels = 1;
constexpr uint32_t kDefaultBufferMs = 20;

// without claiming a reader slot
bool peekShmFormat(uint32_t& rate, uint32_t& ch) {
    HANDLE s = OpenFileMappingW(FILE_MAP_READ, FALSE, ipc::kSectionName);
    if (!s) return false;
    bool ok = false;
    if (void* v = MapViewOfFile(s, FILE_MAP_READ, 0, 0, ipc::kHeaderBytes)) {
        auto* hdr = (const ipc::RegionHeader*)v;
        if (ipc::validRegion(v) && hdr->sampleRate && hdr->channels) {
            rate = hdr->sampleRate;
            ch = hdr->channels;
            ok = true;
        }
        UnmapViewOfFile(v);
    }
    CloseHandle(s);
    return ok;
}

void fillWave(WAVEFORMATEX* w, uint32_t rate, uint32_t ch, uint32_t bits, bool isFloat) {
    w->wFormatTag = isFloat ? WAVE_FORMAT_IEEE_FLOAT : WAVE_FORMAT_PCM;
    w->nChannels = (WORD)ch;
    w->nSamplesPerSec = rate;
    w->wBitsPerSample = (WORD)bits;
    w->nBlockAlign = (WORD)(ch * bits / 8);
    w->nAvgBytesPerSec = rate * w->nBlockAlign;
    w->cbSize = 0;
}

struct Offer {
    bool fromSource;  // rate and channels of the phone stream
    uint32_t rate, channels, bits;
    bool isFloat;
};

// first the phone's own rate and channels (16-bit is what most apps take), then fixed formats
const Offer kOffers[] = {
    {true, 0, 0, 16, false},   {true, 0, 0, 32, true},    {false, 48000, 2, 16, false}, {false, 48000, 1, 16, false},
    {false, 44100, 2, 16, false}, {false, 44100, 1, 16, false}, {false, 16000, 1, 16, false},
};
constexpr int kOfferCount = (int)(sizeof(kOffers) / sizeof(kOffers[0]));

}  // namespace

CUnknown* WINAPI MicSource::CreateInstance(LPUNKNOWN unk, HRESULT* phr) {
    auto* f = new MicSource(unk, phr);
    if (!f && phr) *phr = E_OUTOFMEMORY;
    return f;
}

MicSource::MicSource(LPUNKNOWN unk, HRESULT* phr) : CSource(NAME("ContinuityMicrophone source"), unk, ids::kDsFilterClsid) {
    pin_ = new MicPin(phr, this);
    if (!pin_ && phr) *phr = E_OUTOFMEMORY;
    dtrace("cm-ds", "filter created");
}

MicSource::~MicSource() { dtrace("cm-ds", "filter destroyed"); }

STDMETHODIMP MicSource::NonDelegatingQueryInterface(REFIID riid, void** ppv) {
    if (riid == IID_IAMFilterMiscFlags) return GetInterface((IAMFilterMiscFlags*)this, ppv);
    return CSource::NonDelegatingQueryInterface(riid, ppv);
}

STDMETHODIMP MicSource::GetState(DWORD ms, FILTER_STATE* state) {
    HRESULT hr = CSource::GetState(ms, state);
    if (SUCCEEDED(hr) && *state == State_Paused) return VFW_S_CANT_CUE;
    return hr;
}

MicPin::MicPin(HRESULT* phr, MicSource* filter) : CSourceStream(NAME("ContinuityMicrophone capture pin"), phr, filter, L"Capture"), filter_(filter) {}

MicPin::~MicPin() { detach(); }

STDMETHODIMP MicPin::NonDelegatingQueryInterface(REFIID riid, void** ppv) {
    if (riid == IID_IAMStreamConfig) return GetInterface((IAMStreamConfig*)this, ppv);
    if (riid == IID_IKsPropertySet) return GetInterface((IKsPropertySet*)this, ppv);
    if (riid == IID_IAMPushSource) return GetInterface((IAMPushSource*)this, ppv);
    if (riid == IID_IAMLatency) return GetInterface((IAMLatency*)(IAMPushSource*)this, ppv);
    if (riid == IID_IAMBufferNegotiation) return GetInterface((IAMBufferNegotiation*)this, ppv);
    return CSourceStream::NonDelegatingQueryInterface(riid, ppv);
}

void MicPin::currentSourceFormat(Format& f) {
    if (!peekShmFormat(f.rate, f.channels)) f = {kDefaultRate, kDefaultChannels};
    if (f.channels > 2) f.channels = 2;
}

HRESULT MicPin::buildType(int index, const Format& src, CMediaType* mt) {
    if (index < 0 || index >= kOfferCount) return VFW_S_NO_MORE_ITEMS;
    const Offer& o = kOffers[index];
    auto* w = (WAVEFORMATEX*)mt->AllocFormatBuffer(sizeof(WAVEFORMATEX));
    if (!w) return E_OUTOFMEMORY;
    fillWave(w, o.fromSource ? src.rate : o.rate, o.fromSource ? src.channels : o.channels, o.bits, o.isFloat);
    mt->SetType(&MEDIATYPE_Audio);
    mt->SetSubtype(o.isFloat ? &MEDIASUBTYPE_IEEE_FLOAT : &MEDIASUBTYPE_PCM);
    mt->SetFormatType(&FORMAT_WaveFormatEx);
    mt->SetTemporalCompression(FALSE);
    mt->SetSampleSize(w->nBlockAlign);
    return S_OK;
}

HRESULT MicPin::GetMediaType(int pos, CMediaType* mt) {
    CAutoLock lock(&formatLock_);
    if (hasForced_) {
        if (pos != 0) return VFW_S_NO_MORE_ITEMS;
        *mt = forced_;
        return S_OK;
    }
    Format f;
    currentSourceFormat(f);
    return buildType(pos, f, mt);
}

HRESULT MicPin::CheckMediaType(const CMediaType* mt) {
    if (!mt || *mt->Type() != MEDIATYPE_Audio || *mt->FormatType() != FORMAT_WaveFormatEx || !mt->Format() ||
        mt->FormatLength() < sizeof(WAVEFORMATEX))
        return E_INVALIDARG;
    auto* w = (const WAVEFORMATEX*)mt->Format();
    const bool isFloat = w->wFormatTag == WAVE_FORMAT_IEEE_FLOAT;
    const bool isPcm = w->wFormatTag == WAVE_FORMAT_PCM;
    if (!(isFloat && w->wBitsPerSample == 32) && !(isPcm && (w->wBitsPerSample == 16 || w->wBitsPerSample == 24 || w->wBitsPerSample == 32)))
        return E_INVALIDARG;
    if (w->nChannels < 1 || w->nChannels > 8 || w->nSamplesPerSec < 8000 || w->nSamplesPerSec > 192000) return E_INVALIDARG;
    if (w->nBlockAlign != w->nChannels * w->wBitsPerSample / 8) return E_INVALIDARG;
    return S_OK;
}

HRESULT MicPin::SetMediaType(const CMediaType* mt) {
    HRESULT hr = CSourceStream::SetMediaType(mt);
    if (FAILED(hr)) return hr;
    auto* w = (const WAVEFORMATEX*)mt->Format();
    outRate_ = w->nSamplesPerSec;
    outCh_ = w->nChannels;
    outBits_ = w->wBitsPerSample;
    outBlock_ = w->nBlockAlign;
    outFloat_ = w->wFormatTag == WAVE_FORMAT_IEEE_FLOAT;
    dtrace("cm-ds", "media type %s %u-bit %u ch %u Hz", outFloat_ ? "float" : "PCM", outBits_, outCh_, outRate_);
    return S_OK;
}

HRESULT MicPin::DecideBufferSize(IMemAllocator* alloc, ALLOCATOR_PROPERTIES* req) {
    // a ceiling, not a delay: each sample carries whatever arrived
    long bytes = (long)(outRate_ * kDefaultBufferMs / 1000 * outBlock_);
    long count = 8;
    if (suggested_.cbBuffer > 0) bytes = suggested_.cbBuffer;
    if (suggested_.cBuffers > 0) count = suggested_.cBuffers;
    bytes -= bytes % (long)outBlock_;
    if (bytes < (long)outBlock_ * 64) bytes = (long)outBlock_ * 64;
    req->cBuffers = count;
    req->cbBuffer = bytes;
    if (req->cbAlign < 1) req->cbAlign = 1;
    ALLOCATOR_PROPERTIES actual{};
    HRESULT hr = alloc->SetProperties(req, &actual);
    if (FAILED(hr)) return hr;
    if (actual.cbBuffer < (long)outBlock_) return E_FAIL;
    maxFrames_ = (uint32_t)(actual.cbBuffer / (long)outBlock_);
    dtrace("cm-ds", "allocator: %ld buffers of %ld bytes (%u frames)", actual.cBuffers, actual.cbBuffer, maxFrames_);
    return S_OK;
}

bool MicPin::attach() {
    if (hdr_) {
        // re-attach once the writer is gone; a new receiver may start
        if (hdr_->writerPid.load(std::memory_order_relaxed)) return true;
        detach();
    }
    const uint64_t now = ipc::nowQpc();
    if (lastAttachTry_ && now - lastAttachTry_ < 250 * ipc::qpcPerMs()) return false;
    lastAttachTry_ = now;
    section_ = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, ipc::kSectionName);
    if (!section_) return false;
    base_ = MapViewOfFile(section_, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0);
    if (!base_ || !ipc::validRegion(base_) || !((ipc::RegionHeader*)base_)->writerPid.load()) {
        detach();
        return false;
    }
    hdr_ = (ipc::RegionHeader*)base_;
    readerIdx_ = ipc::claimReader(hdr_);
    if (readerIdx_ < 0) {
        dtrace("cm-ds", "all %u reader slots busy", ipc::kMaxReaders);
        detach();
        return false;
    }
    wchar_t name[96];
    swprintf(name, 96, ipc::kEventFmt, (unsigned)readerIdx_);
    event_ = OpenEventW(SYNCHRONIZE | EVENT_MODIFY_STATE, FALSE, name);
    if (!event_) event_ = CreateEventW(nullptr, FALSE, FALSE, name);
    seenFormat_ = 0;
    dtrace("cm-ds", "attached as reader %d", readerIdx_);
    return true;
}

void MicPin::detach() {
    if (hdr_ && readerIdx_ >= 0) ipc::releaseReader(hdr_, readerIdx_);
    readerIdx_ = -1;
    hdr_ = nullptr;
    if (event_) CloseHandle(event_);
    event_ = nullptr;
    if (base_) UnmapViewOfFile(base_);
    base_ = nullptr;
    if (section_) CloseHandle(section_);
    section_ = nullptr;
}

HRESULT MicPin::OnThreadCreate() {
    first_ = true;
    lastStop_ = 0;
    lastDataQpc_ = 0;
    scratch_.assign((size_t)ipc::kRingFrames * 2, 0.0f);
    attach();
    return S_OK;
}

HRESULT MicPin::OnThreadDestroy() {
    detach();
    return S_OK;
}

HRESULT MicPin::OnThreadStartPlay() {
    first_ = true;
    return S_OK;
}

void MicPin::stamp(IMediaSample* sample, uint32_t frames) {
    const REFERENCE_TIME dur = (REFERENCE_TIME)((uint64_t)frames * 10000000ull / outRate_);
    REFERENCE_TIME now = 0;
    const bool clock = filter_->HasClock() && SUCCEEDED(filter_->CurrentStreamTime(&now));
    // gapless timestamps; resync to the graph clock when more than 50 ms apart
    REFERENCE_TIME start = lastStop_;
    bool discont = first_;
    if (clock && (first_ || llabs(lastStop_ - (now - dur)) > 500000)) {
        start = now - dur;
        discont = true;
    }
    REFERENCE_TIME stop = start + dur;
    lastStop_ = stop;
    sample->SetTime(&start, &stop);
    sample->SetMediaTime(nullptr, nullptr);
    sample->SetSyncPoint(TRUE);
    sample->SetDiscontinuity(discont ? TRUE : FALSE);
    sample->SetPreroll(FALSE);
    first_ = false;
}

uint32_t MicPin::emitSilence(BYTE* p, uint32_t frames) {
    memset(p, 0, (size_t)frames * outBlock_);
    return frames;
}

void MicPin::convertOut(const float* in, uint32_t frames, BYTE* out) {
    const uint32_t samples = frames * outCh_;
    if (outFloat_) {
        memcpy(out, in, (size_t)samples * 4);
        return;
    }
    for (uint32_t i = 0; i < samples; ++i) {
        float v = in[i];
        v = v > 1.0f ? 1.0f : v < -1.0f ? -1.0f : v;
        if (outBits_ == 16) {
            const int16_t s = pcm::toS16(v);
            memcpy(out + 2 * i, &s, 2);
        } else if (outBits_ == 24) {
            const int32_t s = (int32_t)(v * 8388607.0f);
            out[3 * i] = (BYTE)s;
            out[3 * i + 1] = (BYTE)(s >> 8);
            out[3 * i + 2] = (BYTE)(s >> 16);
        } else {
            const int32_t s = (int32_t)((double)v * 2147483647.0);
            memcpy(out + 4 * i, &s, 4);
        }
    }
}

HRESULT MicPin::FillBuffer(IMediaSample* sample) {
    // MMCSS at HIGH, never REALTIME priority
    static thread_local bool raised = false;
    if (!raised) {
        DWORD idx = 0;
        if (HANDLE h = AvSetMmThreadCharacteristicsW(L"Pro Audio", &idx)) AvSetMmThreadPriority(h, AVRT_PRIORITY_HIGH);
        else SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        raised = true;
    }
    BYTE* p = nullptr;
    if (FAILED(sample->GetPointer(&p)) || !p) return E_POINTER;
    const uint32_t cap = std::min<uint32_t>(maxFrames_, (uint32_t)(sample->GetSize() / (long)outBlock_));
    const uint32_t tenMs = std::max<uint32_t>(1, std::min(cap, outRate_ / 100));

    if (!attach()) {
        // no receiver: silence so apps keep the device open
        Sleep(10);
        const uint32_t n = emitSilence(p, tenMs);
        sample->SetActualDataLength((long)(n * outBlock_));
        stamp(sample, n);
        return S_OK;
    }
    const uint32_t fs = hdr_->formatSeq.load(std::memory_order_acquire);
    if (fs != seenFormat_ && hdr_->sampleRate && hdr_->channels) {
        seenFormat_ = fs;
        // never deliver old audio
        readPos_ = hdr_->writeFrame.load(std::memory_order_acquire);
        resampler_.configure(hdr_->sampleRate, hdr_->channels, outRate_, outCh_);
    }
    if (!seenFormat_) {
        Sleep(10);
        const uint32_t n = emitSilence(p, tenMs);
        sample->SetActualDataLength((long)(n * outBlock_));
        stamp(sample, n);
        return S_OK;
    }

    const uint64_t waitStart = ipc::nowQpc();
    const uint64_t perMs = ipc::qpcPerMs();
    const uint32_t minIn = std::max<uint32_t>(1, hdr_->deliverFrames);
    uint64_t w = 0;
    while (true) {
        w = hdr_->writeFrame.load(std::memory_order_acquire);
        if (w >= readPos_ + minIn) break;
        if (CheckRequest(nullptr)) {
            sample->SetActualDataLength(0);
            stamp(sample, 0);
            return S_OK;
        }
        ipc::waitForData(hdr_, readerIdx_, readPos_ + minIn - 1, event_, 20);
        ipc::heartbeat(hdr_, readerIdx_);
        // phone paused or receiver gone: keep time moving with silence
        const uint64_t waited = ipc::nowQpc() - waitStart;
        if (waited > 100 * perMs) {
            const uint32_t n = emitSilence(p, std::min<uint32_t>(cap, (uint32_t)(waited / perMs * outRate_ / 1000)));
            sample->SetActualDataLength((long)(n * outBlock_));
            stamp(sample, n);
            readPos_ = hdr_->writeFrame.load(std::memory_order_acquire);
            if (!hdr_->writerPid.load()) detach();
            return S_OK;
        }
    }
    ipc::heartbeat(hdr_, readerIdx_);
    auto& slot = hdr_->readers[readerIdx_];
    uint64_t avail = w - readPos_;
    if (avail > ipc::kRingFrames - 4096) {
        readPos_ = w - minIn;
        slot.overruns.fetch_add(1, std::memory_order_relaxed);
    } else if (hdr_->catchUpFrames && avail > hdr_->catchUpFrames) {
        // the app fell behind: keep only the newest packet
        ipc::PacketEntry e;
        const uint64_t keep = ipc::packetAt(hdr_, w, e) && e.frames ? e.frames : minIn;
        readPos_ = w - std::min<uint64_t>(keep, avail);
        slot.catchUps.fetch_add(1, std::memory_order_relaxed);
    }
    avail = w - readPos_;
    const uint32_t srcCh = hdr_->channels;
    const uint32_t srcRate = hdr_->sampleRate;
    const uint64_t room = srcRate == outRate_ ? cap : (uint64_t)(cap > 2 ? cap - 2 : 1) * srcRate / outRate_;
    uint32_t nIn = (uint32_t)std::min<uint64_t>(avail, room);
    if (nIn == 0) nIn = 1;
    const size_t need = (size_t)nIn * srcCh + (size_t)(resampler_.maxOutput(nIn) + cap) * outCh_;
    if (scratch_.size() < need) scratch_.resize(need);
    const float* ring = ipc::ring(base_);
    uint32_t done = 0;
    while (done < nIn) {
        const uint32_t at = (uint32_t)((readPos_ + done) & (ipc::kRingFrames - 1));
        const uint32_t chunk = std::min(nIn - done, ipc::kRingFrames - at);
        memcpy(scratch_.data() + (size_t)done * srcCh, ring + (size_t)at * srcCh, (size_t)chunk * srcCh * sizeof(float));
        done += chunk;
    }
    readPos_ += nIn;
    float* conv = scratch_.data() + (size_t)nIn * srcCh;
    const uint32_t nOut = resampler_.process(scratch_.data(), nIn, conv, cap);
    convertOut(conv, nOut, p);
    sample->SetActualDataLength((long)(nOut * outBlock_));
    stamp(sample, nOut);
    ipc::PacketEntry e;
    if (ipc::packetAt(hdr_, readPos_, e))
        ipc::recordConsumed(hdr_, readerIdx_, {e.publishedQpc, ipc::nowQpc(), e.captureQpc, nOut, (uint32_t)(w - readPos_)});
    slot.delivered.fetch_add(1, std::memory_order_relaxed);
    lastDataQpc_ = ipc::nowQpc();
    return S_OK;
}

STDMETHODIMP MicPin::SuggestAllocatorProperties(const ALLOCATOR_PROPERTIES* props) {
    if (!props) return E_POINTER;
    if (IsConnected()) return VFW_E_ALREADY_CONNECTED;
    suggested_ = *props;
    return S_OK;
}

STDMETHODIMP MicPin::GetAllocatorProperties(ALLOCATOR_PROPERTIES* props) {
    if (!props) return E_POINTER;
    if (!m_pAllocator) return VFW_E_NO_ALLOCATOR;
    return m_pAllocator->GetProperties(props);
}

STDMETHODIMP MicPin::SetFormat(AM_MEDIA_TYPE* pmt) {
    if (!pmt) {
        CAutoLock lock(&formatLock_);
        hasForced_ = false;
        return S_OK;
    }
    CMediaType mt(*pmt);
    HRESULT hr = CheckMediaType(&mt);
    if (FAILED(hr)) return hr;
    {
        CAutoLock lock(&formatLock_);
        forced_ = mt;
        hasForced_ = true;
    }
    if (IsConnected()) {
        if (IFilterGraph* g = filter_->GetFilterGraph()) return g->Reconnect(this);
    }
    return S_OK;
}

STDMETHODIMP MicPin::GetFormat(AM_MEDIA_TYPE** ppmt) {
    if (!ppmt) return E_POINTER;
    CMediaType mt;
    if (IsConnected()) {
        mt = m_mt;
    } else {
        HRESULT hr = GetMediaType(0, &mt);
        if (FAILED(hr)) return hr;
    }
    *ppmt = CreateMediaType(&mt);
    return *ppmt ? S_OK : E_OUTOFMEMORY;
}

STDMETHODIMP MicPin::GetNumberOfCapabilities(int* count, int* size) {
    if (!count || !size) return E_POINTER;
    *count = kOfferCount;
    *size = sizeof(AUDIO_STREAM_CONFIG_CAPS);
    return S_OK;
}

STDMETHODIMP MicPin::GetStreamCaps(int index, AM_MEDIA_TYPE** ppmt, BYTE* capsBytes) {
    if (!ppmt || !capsBytes) return E_POINTER;
    Format f;
    currentSourceFormat(f);
    CMediaType mt;
    HRESULT hr = buildType(index, f, &mt);
    if (hr != S_OK) return hr == VFW_S_NO_MORE_ITEMS ? S_FALSE : hr;
    *ppmt = CreateMediaType(&mt);
    if (!*ppmt) return E_OUTOFMEMORY;
    auto* w = (const WAVEFORMATEX*)mt.Format();
    auto* caps = (AUDIO_STREAM_CONFIG_CAPS*)capsBytes;
    ZeroMemory(caps, sizeof(*caps));
    caps->guid = MEDIATYPE_Audio;
    caps->MinimumChannels = caps->MaximumChannels = w->nChannels;
    caps->ChannelsGranularity = 1;
    caps->MinimumBitsPerSample = caps->MaximumBitsPerSample = w->wBitsPerSample;
    caps->BitsPerSampleGranularity = 8;
    caps->MinimumSampleFrequency = caps->MaximumSampleFrequency = w->nSamplesPerSec;
    caps->SampleFrequencyGranularity = 1;
    return S_OK;
}

STDMETHODIMP MicPin::Get(REFGUID set, DWORD id, LPVOID, DWORD, LPVOID data, DWORD dataLen, DWORD* returned) {
    if (set != AMPROPSETID_Pin) return E_PROP_SET_UNSUPPORTED;
    if (id != AMPROPERTY_PIN_CATEGORY) return E_PROP_ID_UNSUPPORTED;
    if (!data && !returned) return E_POINTER;
    if (returned) *returned = sizeof(GUID);
    if (!data) return S_OK;
    if (dataLen < sizeof(GUID)) return E_UNEXPECTED;
    *(GUID*)data = PIN_CATEGORY_CAPTURE;
    return S_OK;
}

STDMETHODIMP MicPin::QuerySupported(REFGUID set, DWORD id, DWORD* support) {
    if (set != AMPROPSETID_Pin) return E_PROP_SET_UNSUPPORTED;
    if (id != AMPROPERTY_PIN_CATEGORY) return E_PROP_ID_UNSUPPORTED;
    if (support) *support = KSPROPERTY_SUPPORT_GET;
    return S_OK;
}
