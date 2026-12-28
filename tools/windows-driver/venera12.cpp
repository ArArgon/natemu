// natemu_d3d12.dll: lets the Direct3D 12 driver of Venera's release start in Windows 10, which has Direct3D 9 on top of it too.
// That driver, venera_d3d12.dll, offers one version of the driver interface, 0092, which Windows 10 does not know. This DLL stands before it, offers
// 0075 as well and passes everything on. In 0075 the tables and answers are the newer ones without what was added at their end; only the
// description of a resource differs, in three functions.
#include <windows.h>
#include <d3d12umddi.h>
#include <string.h>

#ifdef _M_IX86
#define VENERA L"venera_d3d12_32.dll"
#else
#define VENERA L"venera_d3d12.dll"
#endif

using OldDevice = D3D12DDI_DEVICE_FUNCS_CORE_0075;
using NewDevice = D3D12DDI_DEVICE_FUNCS_CORE_0088;
using OldResource = D3D12DDIARG_CREATERESOURCE_0075;
using NewResource = D3D12DDIARG_CREATERESOURCE_0088;

// Venera's own functions, the same for every adapter and device of a process.
static D3D12DDI_ADAPTERFUNCS venera;
static decltype(NewDevice::pfnCalcPrivateHeapAndResourceSizes) venera_sizes;
static decltype(NewDevice::pfnCreateHeapAndResource) venera_create;
static decltype(NewDevice::pfnCheckResourceAllocationInfo) venera_allocation;

// Venera uses neither the first state of a resource, which only 0075 has, nor the barrier layout that took its place.
struct Resource {
    NewResource r{};
    const NewResource *p = nullptr;
    explicit Resource(const OldResource *o)
    {
        if (!o) return;
        r.ReuseBufferGPUVA = o->ReuseBufferGPUVA;
        r.ResourceType = o->ResourceType;
        r.Width = o->Width;
        r.Height = o->Height;
        r.DepthOrArraySize = o->DepthOrArraySize;
        r.MipLevels = o->MipLevels;
        r.Format = o->Format;
        r.SampleDesc = o->SampleDesc;
        r.Layout = o->Layout;
        r.Flags = (D3D12DDI_RESOURCE_FLAGS_0003)(o->Flags & ~D3D12DDI_RESOURCE_FLAG_0088_RAYTRACING_ACCELERATION_STRUCTURE);     // not defined in 0075
        r.pRowMajorLayout = o->pRowMajorLayout;
        r.SamplerFeedbackMipRegion = o->SamplerFeedbackMipRegion;
        p = &r;
    }
};

static D3D12DDI_HEAP_AND_RESOURCE_SIZES APIENTRY sizes(D3D12DDI_HDEVICE device, const D3D12DDIARG_CREATEHEAP_0001 *heap, const OldResource *resource,
                                                       D3D12DDI_HPROTECTEDRESOURCESESSION_0030 session)
{
    return venera_sizes(device, heap, Resource(resource).p, session);
}

static HRESULT APIENTRY create(D3D12DDI_HDEVICE device, const D3D12DDIARG_CREATEHEAP_0001 *heap, D3D12DDI_HHEAP hheap, D3D12DDI_HRTRESOURCE rt,
                               const OldResource *resource, const D3D12DDI_CLEAR_VALUES *clear, D3D12DDI_HPROTECTEDRESOURCESESSION_0030 session,
                               D3D12DDI_HRESOURCE hresource)
{
    return venera_create(device, heap, hheap, rt, Resource(resource).p, clear, session, hresource);
}

static void APIENTRY allocation(D3D12DDI_HDEVICE device, const OldResource *resource, D3D12DDI_RESOURCE_OPTIMIZATION_FLAGS flags, UINT32 alignment,
                                UINT nodes, D3D12DDI_RESOURCE_ALLOCATION_INFO_0022 *info)
{
    venera_allocation(device, Resource(resource).p, flags, alignment, nodes, info);
}

static HRESULT APIENTRY supported_versions(D3D12DDI_HADAPTER, UINT32 *count, UINT64 *versions)
{
    if (versions) {
        if (*count < 2) return HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER);
        versions[0] = D3D12DDI_SUPPORTED_0075;
        versions[1] = D3D12DDI_SUPPORTED_0092;
    }
    *count = 2;
    return S_OK;
}

static HRESULT APIENTRY create_device(D3D12DDI_HADAPTER adapter, const D3D12DDIARG_CREATEDEVICE_0003 *args)
{
    if (!args || args->Interface != D3D12DDI_INTERFACE_VERSION_R7 || args->Version >> 16 != D3D12DDI_BUILD_VERSION_0075) return venera.pfnCreateDevice(adapter, args);
    D3D12DDIARG_CREATEDEVICE_0003 a = *args;
    a.Interface = D3D12DDI_INTERFACE_VERSION_R8;
    a.Version = D3D12DDI_BUILD_VERSION_0092 << 16;
    return venera.pfnCreateDevice(adapter, &a);
}

// Has the newer structure filled in, and hands over the part of it that the older one has.
template <class Old, class New, class Ask> static HRESULT older(void *out, New &full, Ask ask)
{
    static_assert(sizeof(Old) < sizeof(New));
    HRESULT hr = ask(&full, sizeof full);
    if (SUCCEEDED(hr)) memcpy(out, &full, sizeof(Old));
    return hr;
}

static HRESULT APIENTRY get_caps(D3D12DDI_HADAPTER adapter, const D3D12DDIARG_GETCAPS *args)
{
    auto ask = [&](void *data, UINT size) {
        D3D12DDIARG_GETCAPS a = *args;
        a.pData = data;
        a.DataSize = size;
        return venera.pfnGetCaps(adapter, &a);
    };
    if (args && args->pData && args->Type == D3D12DDICAPS_TYPE_D3D12_OPTIONS && args->DataSize == sizeof(D3D12DDI_D3D12_OPTIONS_DATA_0073)) {
        D3D12DDI_D3D12_OPTIONS_DATA_0089 full{};
        return older<D3D12DDI_D3D12_OPTIONS_DATA_0073>(args->pData, full, ask);
    }
    if (args && args->pData && args->Type == D3D12DDICAPS_TYPE_SHADER && args->DataSize == sizeof(D3D12DDI_SHADER_CAPS_0042)) {
        D3D12DDI_SHADER_CAPS_0084 full{};
        return older<D3D12DDI_SHADER_CAPS_0042>(args->pData, full, ask);
    }
    return venera.pfnGetCaps(adapter, args);
}

static HRESULT APIENTRY fill_table(D3D12DDI_HADAPTER adapter, D3D12DDI_TABLE_TYPE type, void *table, SIZE_T size, UINT index, D3D12DDI_HRTTABLE rt)
{
    auto ask = [&](void *data, SIZE_T bytes) { return venera.pfnFillDDITable(adapter, type, data, bytes, index, rt); };
    if (table && type == D3D12DDI_TABLE_TYPE_COMMAND_LIST_3D && size == sizeof(D3D12DDI_COMMAND_LIST_FUNCS_3D_0074)) {
        D3D12DDI_COMMAND_LIST_FUNCS_3D_0092 full{};
        return older<D3D12DDI_COMMAND_LIST_FUNCS_3D_0074>(table, full, ask);
    }
    if (table && type == D3D12DDI_TABLE_TYPE_DEVICE_CORE && size == sizeof(OldDevice)) {
        NewDevice full{};
        HRESULT hr = older<OldDevice>(table, full, ask);
        if (FAILED(hr)) return hr;
        venera_sizes = full.pfnCalcPrivateHeapAndResourceSizes;
        venera_create = full.pfnCreateHeapAndResource;
        venera_allocation = full.pfnCheckResourceAllocationInfo;
        auto &t = *(OldDevice *)table;
        t.pfnCalcPrivateHeapAndResourceSizes = sizes;
        t.pfnCreateHeapAndResource = create;
        t.pfnCheckResourceAllocationInfo = allocation;
        return hr;
    }
    return ask(table, size);
}

// Venera's driver, from the folder this DLL is in; it stays loaded.
static HMODULE load()
{
    HMODULE self;
    wchar_t path[MAX_PATH];
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN, (LPCWSTR)&venera, &self)) return nullptr;
    DWORD n = GetModuleFileNameW(self, path, MAX_PATH);
    while (n && path[n - 1] != L'\\') n--;
    if (!n || n + ARRAYSIZE(VENERA) > MAX_PATH) return nullptr;
    memcpy(path + n, VENERA, sizeof VENERA);
    return LoadLibraryExW(path, nullptr, LOAD_WITH_ALTERED_SEARCH_PATH);
}

extern "C" HRESULT APIENTRY OpenAdapter12(D3D12DDIARG_OPENADAPTER *args)
{
    HMODULE dll = load();
    auto open = dll ? (HRESULT(APIENTRY *)(D3D12DDIARG_OPENADAPTER *))GetProcAddress(dll, "OpenAdapter12") : nullptr;
    if (!open) return HRESULT_FROM_WIN32(GetLastError());
    HRESULT hr = open(args);
    if (FAILED(hr)) return hr;
    venera = *args->pAdapterFuncs;
    args->pAdapterFuncs->pfnGetSupportedVersions = supported_versions;
    args->pAdapterFuncs->pfnCreateDevice = create_device;
    args->pAdapterFuncs->pfnGetCaps = get_caps;
    args->pAdapterFuncs->pfnFillDDITable = fill_table;
    return S_OK;
}

BOOL WINAPI DllMain(HINSTANCE, DWORD, LPVOID) { return TRUE; }
