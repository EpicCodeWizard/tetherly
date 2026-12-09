// DirectShow source filter: "<phone> Webcam" (the fast camera).
// Runs in-process in each consumer, so a frame crosses one process boundary.
#include "ds_filter.h"
#include "ids.h"
#include "ipc_reader.h"
#include "diag.h"
#include <stdio.h>

using namespace cf;

namespace {

constexpr uint32_t kDefaultW = 1920, kDefaultH = 1080, kDefaultFpsNum = 30, kDefaultFpsDen = 1;

DWORD envDword(const wchar_t* name, DWORD def) {
    wchar_t buf[32];
    DWORD n = GetEnvironmentVariableW(name, buf, 32);
    if (!n || n >= 32) return def;
    return (DWORD)_wtoi(buf);
}

// Reader-side switches, for measuring (default: use what the writer offers).
//   CAMERAFY_DS_SHARED_SLOT=0  stay on the DirectShow section even when the MF one is offered
//   CAMERAFY_DS_ZERO_COPY=0    always copy into the downstream buffer
bool envAllows(const wchar_t* name) { return envDword(name, 1) != 0; }

// The writer's feature bits in the DirectShow section, without claiming a reader slot.
uint32_t peekFeatures() {
    HANDLE s = OpenFileMappingW(FILE_MAP_READ, FALSE, ipc::kDsSectionName);
    if (!s) return 0;
    uint32_t f = 0;
    if (void* v = MapViewOfFile(s, FILE_MAP_READ, 0, 0, ipc::kRegionHeaderBytes)) {
        if (ipc::validRegion(v) && ((const ipc::RegionHeader*)v)->writerAlive.load(std::memory_order_relaxed))
            f = ((const ipc::RegionHeader*)v)->features.load(std::memory_order_acquire);
        UnmapViewOfFile(v);
    }
    CloseHandle(s);
    return f;
}

// Reads the published stream format without claiming a reader slot.
bool peekShmFormat(uint32_t& w, uint32_t& h, uint32_t& fn, uint32_t& fd) {
    HANDLE s = OpenFileMappingW(FILE_MAP_READ, FALSE, ipc::kDsSectionName);
    if (!s) return false;
    bool ok = false;
    if (void* v = MapViewOfFile(s, FILE_MAP_READ, 0, 0, ipc::kRegionHeaderBytes)) {
        auto* hdr = (const ipc::RegionHeader*)v;
        if (ipc::validRegion(v) && hdr->formatSeq.load(std::memory_order_acquire) && hdr->width && hdr->height) {
            w = hdr->width;
            h = hdr->height;
            fn = hdr->fpsNum ? hdr->fpsNum : kDefaultFpsNum;
            fd = hdr->fpsDen ? hdr->fpsDen : kDefaultFpsDen;
            ok = true;
        }
        UnmapViewOfFile(v);
    }
    CloseHandle(s);
    return ok;
}

}  // namespace

CUnknown* WINAPI CamerafySource::CreateInstance(LPUNKNOWN unk, HRESULT* phr) {
    auto* f = new CamerafySource(unk, phr);
    if (!f && phr) *phr = E_OUTOFMEMORY;
    return f;
}

CamerafySource::CamerafySource(LPUNKNOWN unk, HRESULT* phr)
    : CSource(NAME("Camerafy DirectShow source"), unk, ids::kDsFilterClsid) {
    pin_ = new CamerafyPin(phr, this);
    if (!pin_ && phr) *phr = E_OUTOFMEMORY;
    dtrace("cf-ds", "filter created");
}

CamerafySource::~CamerafySource() { dtrace("cf-ds", "filter destroyed"); }

STDMETHODIMP CamerafySource::NonDelegatingQueryInterface(REFIID riid, void** ppv) {
    if (riid == IID_IAMFilterMiscFlags) return GetInterface((IAMFilterMiscFlags*)this, ppv);
    return CSource::NonDelegatingQueryInterface(riid, ppv);
}

STDMETHODIMP CamerafySource::GetState(DWORD ms, FILTER_STATE* state) {
    HRESULT hr = CSource::GetState(ms, state);
    if (SUCCEEDED(hr) && *state == State_Paused) return VFW_S_CANT_CUE;
    return hr;
}

CamerafyPin::CamerafyPin(HRESULT* phr, CamerafySource* filter)
    : CSourceStream(NAME("Camerafy capture pin"), phr, filter, L"Capture"), filter_(filter) {}

CamerafyPin::~CamerafyPin() { detach(); }

STDMETHODIMP CamerafyPin::NonDelegatingQueryInterface(REFIID riid, void** ppv) {
    if (riid == IID_IAMStreamConfig) return GetInterface((IAMStreamConfig*)this, ppv);
    if (riid == IID_IKsPropertySet) return GetInterface((IKsPropertySet*)this, ppv);
    if (riid == IID_IAMPushSource) return GetInterface((IAMPushSource*)this, ppv);
    if (riid == IID_IAMLatency) return GetInterface((IAMLatency*)(IAMPushSource*)this, ppv);
    return CSourceStream::NonDelegatingQueryInterface(riid, ppv);
}

void CamerafyPin::currentSourceFormat(Format& f) {
    if (!peekShmFormat(f.width, f.height, f.fpsNum, f.fpsDen)) {
        f = {kDefaultW, kDefaultH, kDefaultFpsNum, kDefaultFpsDen};
    }
}

// index 0 = NV12, 1 = YUY2 (for older apps)
HRESULT CamerafyPin::buildType(int index, const Format& f, CMediaType* mt) {
    if (index < 0 || index > 1) return VFW_S_NO_MORE_ITEMS;
    auto* vih = (VIDEOINFOHEADER*)mt->AllocFormatBuffer(sizeof(VIDEOINFOHEADER));
    if (!vih) return E_OUTOFMEMORY;
    ZeroMemory(vih, sizeof(VIDEOINFOHEADER));
    const bool yuy2 = index == 1;
    vih->bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    vih->bmiHeader.biWidth = (LONG)f.width;
    vih->bmiHeader.biHeight = (LONG)f.height;
    vih->bmiHeader.biPlanes = 1;
    vih->bmiHeader.biBitCount = yuy2 ? 16 : 12;
    vih->bmiHeader.biCompression = yuy2 ? MAKEFOURCC('Y', 'U', 'Y', '2') : MAKEFOURCC('N', 'V', '1', '2');
    vih->bmiHeader.biSizeImage = yuy2 ? f.width * f.height * 2 : f.width * f.height * 3 / 2;
    vih->AvgTimePerFrame = (REFERENCE_TIME)(10000000ull * f.fpsDen / f.fpsNum);
    vih->dwBitRate = (DWORD)((uint64_t)vih->bmiHeader.biSizeImage * 8 * f.fpsNum / f.fpsDen);
    SetRectEmpty(&vih->rcSource);
    SetRectEmpty(&vih->rcTarget);
    mt->SetType(&MEDIATYPE_Video);
    mt->SetSubtype(yuy2 ? &MEDIASUBTYPE_YUY2 : &MEDIASUBTYPE_NV12);
    mt->SetFormatType(&FORMAT_VideoInfo);
    mt->SetTemporalCompression(FALSE);
    mt->SetSampleSize(vih->bmiHeader.biSizeImage);
    return S_OK;
}

HRESULT CamerafyPin::GetMediaType(int pos, CMediaType* mt) {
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

HRESULT CamerafyPin::CheckMediaType(const CMediaType* mt) {
    if (!mt || *mt->Type() != MEDIATYPE_Video || *mt->FormatType() != FORMAT_VideoInfo || !mt->Format() ||
        mt->FormatLength() < sizeof(VIDEOINFOHEADER))
        return E_INVALIDARG;
    const GUID& sub = *mt->Subtype();
    if (sub != MEDIASUBTYPE_NV12 && sub != MEDIASUBTYPE_YUY2) return E_INVALIDARG;
    auto* vih = (const VIDEOINFOHEADER*)mt->Format();
    Format f;
    currentSourceFormat(f);
    if (vih->bmiHeader.biWidth != (LONG)f.width || labs(vih->bmiHeader.biHeight) != (LONG)f.height)
        return E_INVALIDARG;
    return S_OK;
}

HRESULT CamerafyPin::SetMediaType(const CMediaType* mt) {
    HRESULT hr = CSourceStream::SetMediaType(mt);
    if (FAILED(hr)) return hr;
    auto* vih = (const VIDEOINFOHEADER*)mt->Format();
    yuy2_ = *mt->Subtype() == MEDIASUBTYPE_YUY2;
    outW_ = (uint32_t)vih->bmiHeader.biWidth;
    outH_ = (uint32_t)labs(vih->bmiHeader.biHeight);
    outStride_ = yuy2_ ? outW_ * 2 : outW_;
    frameDur_ = vih->AvgTimePerFrame ? vih->AvgTimePerFrame : 333333;
    dtrace("cf-ds", "media type %s %ux%u", yuy2_ ? "YUY2" : "NV12", outW_, outH_);
    return S_OK;
}

bool CamerafyPin::zeroCopyOffered() {
#ifdef _WIN64
    // NV12 only (YUY2 is a conversion), and only when the writer offers it.
    return !yuy2_ && envAllows(L"CAMERAFY_DS_ZERO_COPY") && (peekFeatures() & ipc::kFeatureDsZeroCopy);
#else
    // A 32-bit consumer has no address space to spare for the allocator's extra section views.
    return false;
#endif
}

// Offers the zero-copy allocator first; a pin that refuses it gets the copy path.
HRESULT CamerafyPin::DecideAllocator(IMemInputPin* pin, IMemAllocator** ppAlloc) {
    if (slotAlloc_) {
        slotAlloc_->Release();
        slotAlloc_ = nullptr;
    }
    if (zeroCopyOffered()) {
        HRESULT hr = S_OK;
        auto* a = new SlotAllocator(&hr);
        if (a && SUCCEEDED(hr)) {
            a->AddRef();
            ALLOCATOR_PROPERTIES prop{};
            pin->GetAllocatorRequirements(&prop);
            if (prop.cbAlign == 0) prop.cbAlign = 1;
            hr = DecideBufferSize(a, &prop);
            if (SUCCEEDED(hr)) hr = pin->NotifyAllocator(a, TRUE);  // read-only: no in-place writes
            if (SUCCEEDED(hr)) {
                a->AddRef();
                slotAlloc_ = a;
                *ppAlloc = a;
                dtrace("cf-ds", "zero-copy allocator accepted downstream");
                return S_OK;
            }
            dtrace("cf-ds", "zero-copy allocator refused (0x%08lx); copying", hr);
            a->Release();
        } else {
            delete a;
        }
    }
    return CSourceStream::DecideAllocator(pin, ppAlloc);
}

HRESULT CamerafyPin::BreakConnect() {
    if (slotAlloc_) {
        slotAlloc_->Release();
        slotAlloc_ = nullptr;
    }
    return CSourceStream::BreakConnect();
}

HRESULT CamerafyPin::DecideBufferSize(IMemAllocator* alloc, ALLOCATOR_PROPERTIES* req) {
    auto* vih = (const VIDEOINFOHEADER*)m_mt.Format();
    // One buffer: downstream cannot queue frames behind the newest one.
    req->cBuffers = (long)envDword(L"CAMERAFY_DS_BUFFERS", 1);
    if (req->cBuffers < 1) req->cBuffers = 1;
    req->cbBuffer = (long)vih->bmiHeader.biSizeImage;
    if (req->cbAlign < 1) req->cbAlign = 1;
    ALLOCATOR_PROPERTIES actual{};
    HRESULT hr = alloc->SetProperties(req, &actual);
    if (FAILED(hr)) return hr;
    if (actual.cbBuffer < req->cbBuffer) return E_FAIL;
    dtrace("cf-ds", "allocator: %ld buffers of %ld bytes", actual.cBuffers, actual.cbBuffer);
    return S_OK;
}

// Shared slot: read the MF section (one DMA feeds both cameras); the DS header stays mapped.
bool CamerafyPin::attachShared() {
    HANDLE ds = OpenFileMappingW(FILE_MAP_READ, FALSE, ipc::kDsSectionName);
    if (!ds) return false;
    auto* dh = (ipc::RegionHeader*)MapViewOfFile(ds, FILE_MAP_READ, 0, 0, ipc::kRegionHeaderBytes);
    if (!dh || !ipc::validRegion(dh) || !(dh->features.load(std::memory_order_acquire) & ipc::kFeatureSharedSlot)) {
        if (dh) UnmapViewOfFile(dh);
        CloseHandle(ds);
        return false;
    }
    HANDLE mf = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, ipc::mfSectionName());
    void* mb = mf ? MapViewOfFile(mf, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0) : nullptr;
    int idx = -1;
    if (mb && ipc::validRegion(mb)) idx = ipc::claimReader((ipc::RegionHeader*)mb, 1);
    if (idx < 0) {
        if (mb) UnmapViewOfFile(mb);
        if (mf) CloseHandle(mf);
        UnmapViewOfFile(dh);
        CloseHandle(ds);
        return false;
    }
    section_ = mf;
    base_ = mb;
    hdr_ = (ipc::RegionHeader*)mb;
    readerIdx_ = idx;
    dsSection_ = ds;
    dsHdr_ = dh;
    shared_ = true;
    wchar_t name[96];
    swprintf(name, 96, ipc::kDsSharedEventFmt, (unsigned)readerIdx_);
    event_ = CreateEventW(nullptr, FALSE, FALSE, name);
    return true;
}

bool CamerafyPin::attach() {
    if (hdr_) return true;
    const uint64_t now = cf::qpc();
    if (lastAttachTry_ && now - lastAttachTry_ < (uint64_t)cf::usToTicks(250000)) return false;
    lastAttachTry_ = now;
    if (envAllows(L"CAMERAFY_DS_SHARED_SLOT") && attachShared()) {
        lastSeen_ = hdr_->publishCount.load(std::memory_order_acquire);
        if (hdr_->latest.load(std::memory_order_acquire) < ipc::kSlotCount && lastSeen_) --lastSeen_;
        dtrace("cf-ds", "attached to the shared MF section as reader %d", readerIdx_);
        return true;
    }
    section_ = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, ipc::kDsSectionName);
    if (!section_) return false;
    base_ = MapViewOfFile(section_, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0);
    if (!base_ || !ipc::validRegion(base_)) {
        detach();
        return false;
    }
    hdr_ = (ipc::RegionHeader*)base_;
    readerIdx_ = ipc::claimReader(hdr_, 1);
    if (readerIdx_ < 0) {
        dtrace("cf-ds", "all %u reader slots busy", ipc::kMaxReaders);
        detach();
        return false;
    }
    wchar_t name[96];
    swprintf(name, 96, ipc::kDsEventFmt, (unsigned)readerIdx_);
    event_ = OpenEventW(SYNCHRONIZE | EVENT_MODIFY_STATE, FALSE, name);
    if (!event_) event_ = CreateEventW(nullptr, FALSE, FALSE, name);
    lastSeen_ = hdr_->publishCount.load(std::memory_order_acquire);
    // A frame published before we attached is still the newest one; take it immediately.
    if (hdr_->latest.load(std::memory_order_acquire) < ipc::kSlotCount && lastSeen_) --lastSeen_;
    dtrace("cf-ds", "attached as reader %d", readerIdx_);
    return true;
}

void CamerafyPin::detach() {
    if (hdr_ && readerIdx_ >= 0) ipc::releaseReader(hdr_, readerIdx_);
    readerIdx_ = -1;
    hdr_ = nullptr;
    shared_ = false;
    if (dsHdr_) UnmapViewOfFile(dsHdr_);
    dsHdr_ = nullptr;
    if (dsSection_) CloseHandle(dsSection_);
    dsSection_ = nullptr;
    if (event_) CloseHandle(event_);
    event_ = nullptr;
    if (base_) UnmapViewOfFile(base_);
    base_ = nullptr;
    if (section_) CloseHandle(section_);
    section_ = nullptr;
}

HRESULT CamerafyPin::OnThreadCreate() {
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    copier_.start(0);
    first_ = true;
    lastStart_ = 0;
    synthetic_ = 0;
    attach();
    return S_OK;
}

HRESULT CamerafyPin::OnThreadDestroy() {
    copier_.stop();
    detach();
    return S_OK;
}

HRESULT CamerafyPin::OnThreadStartPlay() {
    first_ = true;
    return S_OK;
}

void CamerafyPin::stampAndFinish(IMediaSample* sample) {
    REFERENCE_TIME start = 0;
    if (!(filter_->HasClock() && SUCCEEDED(filter_->CurrentStreamTime(&start)))) start = synthetic_;
    if (start <= lastStart_ && !first_) start = lastStart_ + 1;
    REFERENCE_TIME stop = start + frameDur_;
    lastStart_ = start;
    synthetic_ = stop;
    sample->SetTime(&start, &stop);
    sample->SetMediaTime(nullptr, nullptr);
    sample->SetSyncPoint(TRUE);
    sample->SetDiscontinuity(first_ ? TRUE : FALSE);
    sample->SetPreroll(FALSE);
    first_ = false;
}

HRESULT CamerafyPin::FillBuffer(IMediaSample* sample) {
    // DirectShow's streaming thread: real-time band on its first frame (ipc_reader.h).
    static thread_local bool raised = false;
    if (!raised) {
        ipc::raiseCameraThread();
        raised = true;
    }
    BYTE* p = nullptr;
    if (FAILED(sample->GetPointer(&p)) || !p) return E_POINTER;
    const long cb = sample->GetSize();
    const long need = (long)(yuy2_ ? outStride_ * outH_ : outW_ * outH_ * 3 / 2);
    if (cb < need) return E_FAIL;
    sample->SetActualDataLength(need);

    if (!attach()) {
        // no receiver running: black at the negotiated rate keeps the device open
        if (!haveFrame_) {
            if (yuy2_) {
                for (uint32_t y = 0; y < outH_; ++y)
                    for (uint32_t x = 0; x < outW_; x += 2) {
                        BYTE* d = p + (size_t)y * outStride_ + x * 2;
                        d[0] = 16; d[1] = 128; d[2] = 16; d[3] = 128;
                    }
            } else {
                ipc::fillBlackNv12(p, outW_, p + (size_t)outW_ * outH_, outW_, outW_, outH_);
            }
        }
        Sleep((DWORD)(frameDur_ / 10000));
        stampAndFinish(sample);
        return S_OK;
    }

    // the poll timeout only lets a stop interrupt the wait; it never paces delivery. A paused
    // phone gets the latest frame repeated every 500 ms, so apps keep the device open
    const uint64_t waitStart = cf::qpc();
    const uint64_t dsPubAtStart = dsHdr_ ? dsHdr_->publishCount.load(std::memory_order_acquire) : 0;
    bool repeat = false;
    while (true) {
        const auto r = ipc::waitForFrame(hdr_, readerIdx_, lastSeen_, event_, 50, [&] { copier_.prepare(); });
        if (r == ipc::WaitResult::Frame) break;
        // shared slot, but the writer feeds the DirectShow section instead: go back there
        if (shared_ && cf::ticksToUs((int64_t)(cf::qpc() - waitStart)) > 1000000.0 &&
            (dsHdr_->publishCount.load(std::memory_order_acquire) != dsPubAtStart ||
             !(dsHdr_->features.load(std::memory_order_acquire) & ipc::kFeatureSharedSlot))) {
            dtrace("cf-ds", "shared MF section idle while the DirectShow section is fed; switching back");
            detach();
            lastAttachTry_ = 0;
            stampAndFinish(sample);
            return S_OK;
        }
        if (haveFrame_ && cf::ticksToUs((int64_t)(cf::qpc() - waitStart)) > 500000.0) {
            repeat = true;
            break;
        }
        if (CheckRequest(nullptr)) {
            // Stop/pause pending: hand back whatever is in the buffer so the thread can exit.
            stampAndFinish(sample);
            return S_OK;
        }
        ipc::heartbeat(hdr_, readerIdx_);
    }
    lastSeen_ = hdr_->publishCount.load(std::memory_order_acquire);

    ipc::FrameInfo fi{};
    const bool yuy2 = yuy2_;
    const uint32_t w = outW_, h = outH_, stride = outStride_;
    if (slotAlloc_ && !yuy2 &&
        slotAlloc_->pinLatest(sample, shared_ ? ipc::mfSectionName() : ipc::kDsSectionName, w, h, fi)) {
        haveFrame_ = true;
        if (!repeat) ipc::recordConsumed(hdr_, readerIdx_, fi, retries_);
        stampAndFinish(sample);
        return S_OK;
    }
    if (slotAlloc_) {
        slotAlloc_->useOwnBuffer(sample);
        if (FAILED(sample->GetPointer(&p)) || !p) return E_POINTER;
        sample->SetActualDataLength(need);
    }
    const bool ok = ipc::readLatest(hdr_, base_, fi,
        [&](const uint8_t* src, const ipc::SlotHeader& s) {
            if (yuy2) copier_.nv12ToYuy2(src, s, p, stride, w, h);
            else copier_.copyNv12(src, s, p, w, p + (size_t)w * h, w, w, h);
        },
        &retries_);
    if (ok) {
        haveFrame_ = true;
        if (!repeat) ipc::recordConsumed(hdr_, readerIdx_, fi, retries_);  // repeats are not latency samples
    }
    stampAndFinish(sample);
    return S_OK;
}

STDMETHODIMP CamerafyPin::SetFormat(AM_MEDIA_TYPE* pmt) {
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

STDMETHODIMP CamerafyPin::GetFormat(AM_MEDIA_TYPE** ppmt) {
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

STDMETHODIMP CamerafyPin::GetNumberOfCapabilities(int* count, int* size) {
    if (!count || !size) return E_POINTER;
    *count = 2;
    *size = sizeof(VIDEO_STREAM_CONFIG_CAPS);
    return S_OK;
}

STDMETHODIMP CamerafyPin::GetStreamCaps(int index, AM_MEDIA_TYPE** ppmt, BYTE* capsBytes) {
    if (!ppmt || !capsBytes) return E_POINTER;
    Format f;
    currentSourceFormat(f);
    CMediaType mt;
    HRESULT hr = buildType(index, f, &mt);
    if (hr != S_OK) return hr == VFW_S_NO_MORE_ITEMS ? S_FALSE : hr;
    *ppmt = CreateMediaType(&mt);
    if (!*ppmt) return E_OUTOFMEMORY;
    auto* caps = (VIDEO_STREAM_CONFIG_CAPS*)capsBytes;
    ZeroMemory(caps, sizeof(*caps));
    const LONGLONG dur = (LONGLONG)(10000000ull * f.fpsDen / f.fpsNum);
    caps->guid = FORMAT_VideoInfo;
    caps->VideoStandard = AnalogVideo_None;
    caps->InputSize = {(LONG)f.width, (LONG)f.height};
    caps->MinCroppingSize = caps->MaxCroppingSize = caps->InputSize;
    caps->CropGranularityX = caps->CropGranularityY = 1;
    caps->CropAlignX = caps->CropAlignY = 1;
    caps->MinOutputSize = caps->MaxOutputSize = caps->InputSize;
    caps->OutputGranularityX = caps->OutputGranularityY = 1;
    caps->MinFrameInterval = caps->MaxFrameInterval = dur;
    const LONG bits = (LONG)(mt.GetSampleSize() * 8 * f.fpsNum / f.fpsDen);
    caps->MinBitsPerSecond = caps->MaxBitsPerSecond = bits;
    return S_OK;
}

STDMETHODIMP CamerafyPin::Get(REFGUID set, DWORD id, LPVOID, DWORD, LPVOID data, DWORD dataLen, DWORD* returned) {
    if (set != AMPROPSETID_Pin) return E_PROP_SET_UNSUPPORTED;
    if (id != AMPROPERTY_PIN_CATEGORY) return E_PROP_ID_UNSUPPORTED;
    if (!data && !returned) return E_POINTER;
    if (returned) *returned = sizeof(GUID);
    if (!data) return S_OK;
    if (dataLen < sizeof(GUID)) return E_UNEXPECTED;
    *(GUID*)data = PIN_CATEGORY_CAPTURE;
    return S_OK;
}

STDMETHODIMP CamerafyPin::QuerySupported(REFGUID set, DWORD id, DWORD* support) {
    if (set != AMPROPSETID_Pin) return E_PROP_SET_UNSUPPORTED;
    if (id != AMPROPERTY_PIN_CATEGORY) return E_PROP_ID_UNSUPPORTED;
    if (support) *support = KSPROPERTY_SUPPORT_GET;
    return S_OK;
}

namespace {
struct SlotSample final : public CMediaSample {
    SlotSample(SlotAllocator* a, HRESULT* phr, BYTE* own, LONG size)
        : CMediaSample(NAME("Camerafy slot sample"), a, phr, own, size), own(own), ownSize(size) {}
    BYTE* own;
    LONG ownSize;
    ipc::SlotHeader* pinned = nullptr;
};
}  // namespace

SlotAllocator::SlotAllocator(HRESULT* phr) : CBaseAllocator(NAME("Camerafy slot allocator"), nullptr, phr) {}

SlotAllocator::~SlotAllocator() {
    Decommit();
    reallyFree();
    for (auto& v : views_) {
        if (v.base) UnmapViewOfFile(v.base);
        if (v.section) CloseHandle(v.section);
    }
}

STDMETHODIMP SlotAllocator::SetProperties(ALLOCATOR_PROPERTIES* req, ALLOCATOR_PROPERTIES* actual) {
    CheckPointer(actual, E_POINTER);
    CAutoLock lock(this);
    if (m_bCommitted) return VFW_E_ALREADY_COMMITTED;
    if (m_lFree.GetCount() < m_lAllocated) return VFW_E_BUFFERS_OUTSTANDING;
    // Slot payloads are page aligned; any power-of-two alignment up to a page is met.
    if (req->cbAlign > (long)ipc::kPage || (req->cbAlign & (req->cbAlign - 1))) return VFW_E_BADALIGN;
    if (req->cbPrefix != 0) return E_INVALIDARG;
    return CBaseAllocator::SetProperties(req, actual);
}

HRESULT SlotAllocator::Alloc() {
    CAutoLock lock(this);
    HRESULT hr = CBaseAllocator::Alloc();
    if (FAILED(hr)) return hr;
    if (hr == S_FALSE && own_) return S_OK;
    reallyFree();
    const LONG size = (m_lSize + 4095) & ~4095;
    own_ = (BYTE*)VirtualAlloc(nullptr, (SIZE_T)size * m_lCount, MEM_COMMIT, PAGE_READWRITE);
    if (!own_) return E_OUTOFMEMORY;
    ownStride_ = size;
    for (; m_lAllocated < m_lCount; m_lAllocated++) {
        HRESULT shr = S_OK;
        auto* smp = new SlotSample(this, &shr, own_ + (size_t)m_lAllocated * size, m_lSize);
        if (!smp) return E_OUTOFMEMORY;
        m_lFree.Add(smp);
    }
    m_bChanged = FALSE;
    return S_OK;
}

void SlotAllocator::reallyFree() {
    while (CMediaSample* smp = m_lFree.RemoveHead()) {
        unpin(smp);
        delete smp;
    }
    m_lAllocated = 0;
    if (own_) VirtualFree(own_, 0, MEM_RELEASE);
    own_ = nullptr;
}

void* SlotAllocator::view(const wchar_t* section) {
    for (auto& v : views_)
        if (v.base && wcscmp(v.name, section) == 0) return v.base;
    for (auto& v : views_) {
        if (v.base) continue;
        HANDLE s = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, section);
        if (!s) return nullptr;
        void* b = MapViewOfFile(s, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0);
        if (!b || !ipc::validRegion(b)) {
            if (b) UnmapViewOfFile(b);
            CloseHandle(s);
            return nullptr;
        }
        wcsncpy_s(v.name, section, _TRUNCATE);
        v.section = s;
        v.base = b;
        return b;
    }
    return nullptr;
}

void SlotAllocator::unpin(IMediaSample* sample) {
    auto* smp = static_cast<SlotSample*>(static_cast<CMediaSample*>(sample));
    if (smp->pinned) {
        smp->pinned->readers.fetch_sub(1, std::memory_order_release);
        smp->pinned = nullptr;
    }
    smp->SetPointer(smp->own, smp->ownSize);
}

void SlotAllocator::useOwnBuffer(IMediaSample* sample) { unpin(sample); }

STDMETHODIMP SlotAllocator::ReleaseBuffer(IMediaSample* sample) {
    CheckPointer(sample, E_POINTER);
    unpin(sample);
    return CBaseAllocator::ReleaseBuffer(sample);
}

bool SlotAllocator::pinLatest(IMediaSample* sample, const wchar_t* section, uint32_t w, uint32_t h, ipc::FrameInfo& fi) {
    unpin(sample);
    void* base = view(section);
    if (!base) return false;
    auto* hdr = (ipc::RegionHeader*)base;
    const LONG bytes = (LONG)((size_t)w * h * 3 / 2);
    for (int attempt = 0; attempt < 8; ++attempt) {
        const uint32_t idx = hdr->latest.load(std::memory_order_acquire);
        if (idx >= ipc::kSlotCount) return false;
        ipc::SlotHeader* s = ipc::slotHeader(base, idx);
        // Held until downstream releases the sample: the writer skips slots with readers.
        s->readers.fetch_add(1, std::memory_order_acq_rel);
        const uint64_t q1 = s->seq.load(std::memory_order_acquire);
        if (q1 & 1) {
            s->readers.fetch_sub(1, std::memory_order_release);
            _mm_pause();
            continue;
        }
        // Packed NV12 at the negotiated size only (the writer's --copy 2d layout).
        const bool packed = s->width == w && s->height == h && s->strideY == w && s->strideUV == w && s->offsetUV == w * h;
        fi.frameId = s->frameId;
        fi.phoneCaptureUs = s->phoneCaptureUs;
        fi.winRecvQpc = s->winRecvQpc;
        fi.winAuCompleteQpc = s->winAuCompleteQpc;
        fi.winDecodedQpc = s->winDecodedQpc;
        fi.winPublishedQpc = s->winPublishedQpc;
        fi.width = s->width;
        fi.height = s->height;
        fi.flags = s->flags;
        std::atomic_thread_fence(std::memory_order_acquire);
        const uint64_t q2 = s->seq.load(std::memory_order_relaxed);
        if (!packed || q1 != q2) {
            s->readers.fetch_sub(1, std::memory_order_release);
            if (!packed) return false;
            continue;
        }
        auto* smp = static_cast<SlotSample*>(static_cast<CMediaSample*>(sample));
        smp->pinned = s;
        smp->SetPointer(ipc::slotPayload(base, idx), bytes);
        return true;
    }
    return false;
}
