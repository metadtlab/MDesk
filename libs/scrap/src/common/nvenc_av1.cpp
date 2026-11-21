// Windows desktop duplication supplies a BGRA texture on the capture device.
// Only the compressed AV1 packet crosses back into system memory.
#include <d3d11.h>
#include <dxgi1_2.h>
#include <wrl/client.h>
#include <ffnvcodec/nvEncodeAPI.h>
#include <memory>
#include <new>

using Microsoft::WRL::ComPtr;
using PacketSink = void (*)(void *, const uint8_t *, uint32_t, int64_t, int);

namespace {
struct Session {
    HMODULE dll = nullptr;
    NV_ENCODE_API_FUNCTION_LIST api = {};
    void *encoder = nullptr;
    NV_ENC_REGISTERED_PTR registered = nullptr;
    NV_ENC_OUTPUT_PTR output = nullptr;
    ComPtr<ID3D11Texture2D> input;
    ComPtr<ID3D11DeviceContext> context;
    NV_ENC_INITIALIZE_PARAMS params = {};
    NV_ENC_CONFIG config = {};
    bool first = true;

    ~Session() {
        if (output) api.nvEncDestroyBitstreamBuffer(encoder, output);
        if (registered) api.nvEncUnregisterResource(encoder, registered);
        if (encoder) api.nvEncDestroyEncoder(encoder);
        if (dll) FreeLibrary(dll);
    }

    bool open(ID3D11Device *device, uint32_t width, uint32_t height, uint32_t bps, uint32_t gop) {
#ifdef _WIN64
        const wchar_t *name = L"nvEncodeAPI64.dll";
#else
        const wchar_t *name = L"nvEncodeAPI.dll";
#endif
        dll = LoadLibraryExW(name, nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!dll || !device || !width || !height || !bps) return false;
        auto create = reinterpret_cast<decltype(&NvEncodeAPICreateInstance)>(
            GetProcAddress(dll, "NvEncodeAPICreateInstance"));
        api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
        if (!create || create(&api) != NV_ENC_SUCCESS) return false;

        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open = {};
        open.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        open.apiVersion = NVENCAPI_VERSION;
        open.device = device;
        open.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
        if (api.nvEncOpenEncodeSessionEx(&open, &encoder) != NV_ENC_SUCCESS) return false;

        params.version = NV_ENC_INITIALIZE_PARAMS_VER;
        params.encodeGUID = NV_ENC_CODEC_AV1_GUID;
        params.presetGUID = NV_ENC_PRESET_P3_GUID;
        params.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        NV_ENC_PRESET_CONFIG preset = {};
        preset.version = NV_ENC_PRESET_CONFIG_VER;
        preset.presetCfg.version = NV_ENC_CONFIG_VER;
        if (api.nvEncGetEncodePresetConfigEx(encoder, params.encodeGUID, params.presetGUID,
                params.tuningInfo, &preset) != NV_ENC_SUCCESS) return false;
        config = preset.presetCfg;
        config.profileGUID = NV_ENC_AV1_PROFILE_MAIN_GUID;
        config.gopLength = gop;
        config.frameIntervalP = 1;
        config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        config.rcParams.averageBitRate = bps;
        config.rcParams.maxBitRate = bps;
        config.rcParams.enableLookahead = 0;
        config.rcParams.lookaheadDepth = 0;
        config.rcParams.zeroReorderDelay = 1;
        auto &av1 = config.encodeCodecConfig.av1Config;
        av1.idrPeriod = gop;
        av1.repeatSeqHdr = 1;
        av1.outputAnnexBFormat = 0;
        av1.chromaFormatIDC = 1;
        av1.inputPixelBitDepthMinus8 = av1.pixelBitDepthMinus8 = 0;
        params.encodeWidth = params.darWidth = width;
        params.encodeHeight = params.darHeight = height;
        params.frameRateNum = 30;
        params.frameRateDen = 1;
        params.enablePTD = 1;
        params.encodeConfig = &config;
        if (api.nvEncInitializeEncoder(encoder, &params) != NV_ENC_SUCCESS) return false;

        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = width;
        desc.Height = height;
        desc.ArraySize = desc.MipLevels = desc.SampleDesc.Count = 1;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.Usage = D3D11_USAGE_DEFAULT;
        if (FAILED(device->CreateTexture2D(&desc, nullptr, &input))) return false;
        device->GetImmediateContext(&context);
        NV_ENC_REGISTER_RESOURCE reg = {};
        reg.version = NV_ENC_REGISTER_RESOURCE_VER;
        reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.width = width;
        reg.height = height;
        reg.resourceToRegister = input.Get();
        reg.bufferFormat = NV_ENC_BUFFER_FORMAT_ARGB;
        if (api.nvEncRegisterResource(encoder, &reg) != NV_ENC_SUCCESS) return false;
        registered = reg.registeredResource;
        NV_ENC_CREATE_BITSTREAM_BUFFER buffer = {};
        buffer.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
        if (api.nvEncCreateBitstreamBuffer(encoder, &buffer) != NV_ENC_SUCCESS) return false;
        output = buffer.bitstreamBuffer;
        return true;
    }

    int encode(ID3D11Texture2D *texture, int64_t pts, PacketSink sink, void *user) {
        D3D11_TEXTURE2D_DESC desc;
        texture->GetDesc(&desc);
        if (desc.Width != params.encodeWidth || desc.Height != params.encodeHeight ||
            desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.SampleDesc.Count != 1 ||
            desc.ArraySize != 1 || desc.MipLevels != 1) return NV_ENC_ERR_INVALID_PARAM;
        context->CopyResource(input.Get(), texture);
        NV_ENC_MAP_INPUT_RESOURCE map = {};
        map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
        map.registeredResource = registered;
        auto status = api.nvEncMapInputResource(encoder, &map);
        if (status != NV_ENC_SUCCESS) return status;
        NV_ENC_PIC_PARAMS pic = {};
        pic.version = NV_ENC_PIC_PARAMS_VER;
        pic.inputWidth = desc.Width;
        pic.inputHeight = desc.Height;
        pic.inputBuffer = map.mappedResource;
        pic.bufferFmt = map.mappedBufferFmt;
        pic.outputBitstream = output;
        pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        pic.inputTimeStamp = pts;
        if (first) pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        status = api.nvEncEncodePicture(encoder, &pic);
        if (status == NV_ENC_SUCCESS) {
            NV_ENC_LOCK_BITSTREAM lock = {};
            lock.version = NV_ENC_LOCK_BITSTREAM_VER;
            lock.outputBitstream = output;
            status = api.nvEncLockBitstream(encoder, &lock);
            if (status == NV_ENC_SUCCESS) {
                if (lock.bitstreamBufferPtr && lock.bitstreamSizeInBytes) {
                    sink(user, static_cast<const uint8_t *>(lock.bitstreamBufferPtr),
                         lock.bitstreamSizeInBytes, lock.outputTimeStamp,
                         first || lock.pictureType == NV_ENC_PIC_TYPE_IDR || lock.pictureType == NV_ENC_PIC_TYPE_I);
                    first = false;
                }
                status = api.nvEncUnlockBitstream(encoder, output);
            }
        }
        auto unmap = api.nvEncUnmapInputResource(encoder, map.mappedResource);
        return status == NV_ENC_SUCCESS ? unmap : status;
    }
};
} // namespace

extern "C" void *scrap_av1_open(ID3D11Device *device, uint32_t width, uint32_t height,
                                uint32_t bps, uint32_t gop) {
    std::unique_ptr<Session> s(new (std::nothrow) Session);
    return s && s->open(device, width, height, bps, gop) ? s.release() : nullptr;
}

extern "C" void scrap_av1_close(Session *s) { delete s; }

extern "C" int scrap_av1_encode(Session *s, ID3D11Texture2D *texture, int64_t pts,
                                PacketSink sink, void *user) {
    return texture ? s->encode(texture, pts, sink, user) : NV_ENC_ERR_INVALID_PTR;
}

extern "C" int scrap_av1_bitrate(Session *s, uint32_t bps) {
    NV_ENC_CONFIG config = s->config;
    config.rcParams.averageBitRate = config.rcParams.maxBitRate = bps;
    NV_ENC_RECONFIGURE_PARAMS reconfig = {};
    reconfig.version = NV_ENC_RECONFIGURE_PARAMS_VER;
    reconfig.reInitEncodeParams = s->params;
    reconfig.reInitEncodeParams.encodeConfig = &config;
    auto status = s->api.nvEncReconfigureEncoder(s->encoder, &reconfig);
    if (status == NV_ENC_SUCCESS) s->config = config;
    return status;
}

// Called in the existing isolated driver-check process. 0 ends enumeration,
// 1 skips an adapter, 2 returns its keyframe for verification by libaom.
extern "C" int scrap_av1_probe(uint32_t index, int64_t *luid, PacketSink sink, void *user) {
    ComPtr<IDXGIFactory1> factory;
    ComPtr<IDXGIAdapter1> adapter;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory))) ||
        FAILED(factory->EnumAdapters1(index, &adapter))) return 0;
    DXGI_ADAPTER_DESC1 desc;
    if (FAILED(adapter->GetDesc1(&desc)) || desc.VendorId != 0x10de) return 1;
    ComPtr<ID3D11Device> device;
    if (FAILED(D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr, 0,
                                 nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, nullptr))) return 1;
    Session session;
    constexpr uint32_t width = 256, height = 144;
    if (!session.open(device.Get(), width, height, 1000000, 60)) return 1;
    // Use initialized synthetic pixels, never the actual display in a probe.
    static const uint32_t pixels[width * height] = {};
    D3D11_SUBRESOURCE_DATA data = {pixels, width * sizeof(uint32_t), 0};
    D3D11_TEXTURE2D_DESC tex;
    session.input->GetDesc(&tex);
    ComPtr<ID3D11Texture2D> frame;
    if (FAILED(device->CreateTexture2D(&tex, &data, &frame)) ||
        session.encode(frame.Get(), 0, sink, user) != NV_ENC_SUCCESS) return 1;
    LARGE_INTEGER id;
    id.HighPart = desc.AdapterLuid.HighPart;
    id.LowPart = desc.AdapterLuid.LowPart;
    *luid = id.QuadPart;
    return 2;
}
