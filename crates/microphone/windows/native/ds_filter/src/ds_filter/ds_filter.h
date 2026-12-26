#pragma once
#include <streams.h>
#include <initguid.h>
#include <mmreg.h>
#include <ks.h>
#include <ksmedia.h>
#include <vector>
#include "ipc.h"
#include "jitter.h"

class MicPin;

class MicSource final : public CSource, public IAMFilterMiscFlags {
public:
    static CUnknown* WINAPI CreateInstance(LPUNKNOWN unk, HRESULT* phr);

    DECLARE_IUNKNOWN
    STDMETHODIMP NonDelegatingQueryInterface(REFIID riid, void** ppv) override;

    // IAMFilterMiscFlags
    STDMETHODIMP_(ULONG) GetMiscFlags() override { return AM_FILTER_MISC_FLAGS_IS_SOURCE; }

    // live source: no data while paused
    STDMETHODIMP GetState(DWORD ms, FILTER_STATE* state) override;

    HRESULT CurrentStreamTime(REFERENCE_TIME* rt) { return StreamTime(*(CRefTime*)rt); }
    bool HasClock() const { return m_pClock != nullptr; }

private:
    MicSource(LPUNKNOWN unk, HRESULT* phr);
    ~MicSource() override;
    MicPin* pin_ = nullptr;
};

class MicPin final : public CSourceStream, public IAMStreamConfig, public IKsPropertySet, public IAMPushSource,
                     public IAMBufferNegotiation {
public:
    MicPin(HRESULT* phr, MicSource* filter);
    ~MicPin() override;

    DECLARE_IUNKNOWN
    STDMETHODIMP NonDelegatingQueryInterface(REFIID riid, void** ppv) override;

    // CSourceStream / CBasePin
    HRESULT GetMediaType(int pos, CMediaType* mt) override;
    HRESULT CheckMediaType(const CMediaType* mt) override;
    HRESULT SetMediaType(const CMediaType* mt) override;
    HRESULT DecideBufferSize(IMemAllocator* alloc, ALLOCATOR_PROPERTIES* req) override;
    HRESULT FillBuffer(IMediaSample* sample) override;
    HRESULT OnThreadCreate() override;
    HRESULT OnThreadDestroy() override;
    HRESULT OnThreadStartPlay() override;
    STDMETHODIMP Notify(IBaseFilter*, Quality) override { return E_NOTIMPL; }

    // IAMStreamConfig
    STDMETHODIMP SetFormat(AM_MEDIA_TYPE* mt) override;
    STDMETHODIMP GetFormat(AM_MEDIA_TYPE** mt) override;
    STDMETHODIMP GetNumberOfCapabilities(int* count, int* size) override;
    STDMETHODIMP GetStreamCaps(int index, AM_MEDIA_TYPE** mt, BYTE* caps) override;

    // IKsPropertySet
    STDMETHODIMP Set(REFGUID, DWORD, LPVOID, DWORD, LPVOID, DWORD) override { return E_NOTIMPL; }
    STDMETHODIMP Get(REFGUID set, DWORD id, LPVOID instData, DWORD instLen, LPVOID data, DWORD dataLen, DWORD* returned) override;
    STDMETHODIMP QuerySupported(REFGUID set, DWORD id, DWORD* support) override;

    // IAMLatency / IAMPushSource: live push source, no added latency
    STDMETHODIMP GetLatency(REFERENCE_TIME* lat) override { if (!lat) return E_POINTER; *lat = 0; return S_OK; }
    STDMETHODIMP GetPushSourceFlags(ULONG* flags) override { if (!flags) return E_POINTER; *flags = 0; return S_OK; }
    STDMETHODIMP SetPushSourceFlags(ULONG) override { return E_NOTIMPL; }
    STDMETHODIMP SetStreamOffset(REFERENCE_TIME) override { return E_NOTIMPL; }
    STDMETHODIMP GetStreamOffset(REFERENCE_TIME* o) override { if (!o) return E_POINTER; *o = 0; return S_OK; }
    STDMETHODIMP GetMaxStreamOffset(REFERENCE_TIME* o) override { if (!o) return E_POINTER; *o = 0; return S_OK; }
    STDMETHODIMP SetMaxStreamOffset(REFERENCE_TIME) override { return E_NOTIMPL; }

    // IAMBufferNegotiation (ffmpeg's audio_buffer_size uses it)
    STDMETHODIMP SuggestAllocatorProperties(const ALLOCATOR_PROPERTIES* props) override;
    STDMETHODIMP GetAllocatorProperties(ALLOCATOR_PROPERTIES* props) override;

private:
    struct Format {
        uint32_t rate, channels;
    };
    void currentSourceFormat(Format& f);
    HRESULT buildType(int index, const Format& src, CMediaType* mt);
    bool attach();
    void detach();
    void stamp(IMediaSample* sample, uint32_t frames);
    uint32_t emitSilence(BYTE* p, uint32_t frames);
    void convertOut(const float* in, uint32_t frames, BYTE* out);

    MicSource* filter_;
    CCritSec formatLock_;
    CMediaType forced_;
    bool hasForced_ = false;
    ALLOCATOR_PROPERTIES suggested_{-1, -1, -1, -1};

    // owned by the streaming thread
    HANDLE section_ = nullptr;
    void* base_ = nullptr;
    cm::ipc::RegionHeader* hdr_ = nullptr;
    HANDLE event_ = nullptr;
    int readerIdx_ = -1;
    uint64_t lastAttachTry_ = 0;
    uint32_t seenFormat_ = 0;
    uint64_t readPos_ = 0;
    cm::StreamResampler resampler_;
    std::vector<float> scratch_;

    // cached at SetMediaType
    uint32_t outRate_ = 48000, outCh_ = 1, outBits_ = 16, outBlock_ = 2;
    bool outFloat_ = false;
    uint32_t maxFrames_ = 960;
    REFERENCE_TIME lastStop_ = 0;
    uint64_t lastDataQpc_ = 0;
    bool first_ = true;
};
