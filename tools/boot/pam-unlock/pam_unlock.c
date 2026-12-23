/*
 * Minimal UEFI chainloader that unlocks Intel 82441FX (i440FX) PAM1 (0x5A = 0x33,
 * making 0xC0000..0xC7FFF readable/writable shadow RAM) and chainloads
 * \EFI\Microsoft\Boot\uefiseven.efi from the same ESP.
 *
 * Needed when booting Windows 7 UEFI under modern OVMF (which removed VbeShim in
 * EDK2 commit ab069d5 and does not ship LegacyRegion2Dxe) together with UefiSeven
 * (which only tries LegacyRegion/MTRR unlocks and does not write i440FX PAM1).
 */
#include <stdint.h>
#include <stddef.h>

typedef uint64_t UINTN;
typedef uint64_t EFI_STATUS;
typedef void *EFI_HANDLE;
typedef uint16_t CHAR16;

typedef struct {
    uint32_t Data1;
    uint16_t Data2;
    uint16_t Data3;
    uint8_t  Data4[8];
} EFI_GUID;

typedef struct {
    uint8_t Type;
    uint8_t SubType;
    uint8_t Length[2];
} EFI_DEVICE_PATH_PROTOCOL;

typedef struct {
    uint64_t Signature;
    uint32_t Revision;
    uint32_t HeaderSize;
    uint32_t CRC32;
    uint32_t Reserved;
} EFI_TABLE_HEADER;

typedef EFI_STATUS (__attribute__((ms_abi)) *EFI_HANDLE_PROTOCOL)(
    EFI_HANDLE Handle, EFI_GUID *Protocol, void **Interface);
typedef EFI_STATUS (__attribute__((ms_abi)) *EFI_ALLOCATE_POOL)(
    uint32_t PoolType, UINTN Size, void **Buffer);
typedef EFI_STATUS (__attribute__((ms_abi)) *EFI_FREE_POOL)(void *Buffer);
typedef EFI_STATUS (__attribute__((ms_abi)) *EFI_IMAGE_LOAD)(
    uint8_t BootPolicy, EFI_HANDLE ParentImageHandle,
    EFI_DEVICE_PATH_PROTOCOL *DevicePath, void *SourceBuffer,
    UINTN SourceSize, EFI_HANDLE *ImageHandle);
typedef EFI_STATUS (__attribute__((ms_abi)) *EFI_IMAGE_START)(
    EFI_HANDLE ImageHandle, UINTN *ExitDataSize, CHAR16 **ExitData);

typedef struct {
    EFI_TABLE_HEADER Hdr;
    void *RaiseTPL;
    void *RestoreTPL;
    void *AllocatePages;
    void *FreePages;
    void *GetMemoryMap;
    EFI_ALLOCATE_POOL AllocatePool;
    EFI_FREE_POOL FreePool;
    void *CreateEvent;
    void *SetTimer;
    void *WaitForEvent;
    void *SignalEvent;
    void *CloseEvent;
    void *CheckEvent;
    void *InstallProtocolInterface;
    void *ReinstallProtocolInterface;
    void *UninstallProtocolInterface;
    EFI_HANDLE_PROTOCOL HandleProtocol;
    void *Reserved;
    void *RegisterProtocolNotify;
    void *LocateHandle;
    void *LocateDevicePath;
    void *InstallConfigurationTable;
    EFI_IMAGE_LOAD LoadImage;
    EFI_IMAGE_START StartImage;
} EFI_BOOT_SERVICES;

typedef struct {
    EFI_TABLE_HEADER Hdr;
    CHAR16 *FirmwareVendor;
    uint32_t FirmwareRevision;
    EFI_HANDLE ConsoleInHandle;
    void *ConIn;
    EFI_HANDLE ConsoleOutHandle;
    void *ConOut;
    EFI_HANDLE StandardErrorHandle;
    void *StdErr;
    void *RuntimeServices;
    EFI_BOOT_SERVICES *BootServices;
} EFI_SYSTEM_TABLE;

typedef struct {
    uint32_t Revision;
    EFI_HANDLE ParentHandle;
    EFI_SYSTEM_TABLE *SystemTable;
    EFI_HANDLE DeviceHandle;
    EFI_DEVICE_PATH_PROTOCOL *FilePath;
} EFI_LOADED_IMAGE_PROTOCOL;

static inline void outl(uint16_t port, uint32_t val) {
    __asm__ volatile ("outl %0, %1" : : "a"(val), "Nd"(port));
}
static inline uint32_t inl(uint16_t port) {
    uint32_t val;
    __asm__ volatile ("inl %1, %0" : "=a"(val) : "Nd"(port));
    return val;
}
static inline uint32_t pci_read32(uint32_t addr) {
    outl(0xCF8, addr);
    return inl(0xCFC);
}
static inline void pci_write32(uint32_t addr, uint32_t val) {
    outl(0xCF8, addr);
    outl(0xCFC, val);
}

static EFI_GUID gLoadedImageGuid = {
    0x5B1B31A1, 0x9562, 0x11D2, {0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B}
};
static EFI_GUID gDevicePathGuid = {
    0x09576E91, 0x6D3F, 0x11D2, {0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B}
};

static UINTN dp_size(const EFI_DEVICE_PATH_PROTOCOL *dp) {
    UINTN n = 0;
    for (;;) {
        UINTN len = (UINTN)dp->Length[0] | ((UINTN)dp->Length[1] << 8);
        if (dp->Type == 0x7F && dp->SubType == 0xFF)
            return n;
        n += len;
        dp = (const EFI_DEVICE_PATH_PROTOCOL *)((const uint8_t *)dp + len);
    }
}

static void mem_copy(uint8_t *dst, const uint8_t *src, UINTN n) {
    for (UINTN i = 0; i < n; i++) dst[i] = src[i];
}

EFI_STATUS __attribute__((ms_abi))
efi_main(EFI_HANDLE ImageHandle, EFI_SYSTEM_TABLE *SystemTable) {
    EFI_BOOT_SERVICES *bs = SystemTable->BootServices;

    /* Unlock i440FX PAM1 (0x5A = 0x33: 0xC0000..0xC7FFF RW) on Intel 82441FX (8086:1237). */
    if (pci_read32(0x80000000u) == 0x12378086u) {
        uint32_t reg58 = pci_read32(0x80000058u);
        reg58 = (reg58 & 0xFF00FFFFu) | 0x00330000u;
        pci_write32(0x80000058u, reg58);
    }

    EFI_LOADED_IMAGE_PROTOCOL *li = NULL;
    EFI_STATUS st = bs->HandleProtocol(ImageHandle, &gLoadedImageGuid, (void **)&li);
    if (st) return st;

    EFI_DEVICE_PATH_PROTOCOL *dev_dp = NULL;
    st = bs->HandleProtocol(li->DeviceHandle, &gDevicePathGuid, (void **)&dev_dp);
    if (st) return st;

    static const CHAR16 path[] = u"\\EFI\\Microsoft\\Boot\\uefiseven.efi";
    UINTN dev_len = dp_size(dev_dp);
    UINTN file_node_len = 4 + sizeof(path);
    UINTN total = dev_len + file_node_len + 4;

    uint8_t *buf = NULL;
    st = bs->AllocatePool(2 /* EfiLoaderData */, total, (void **)&buf);
    if (st) return st;

    mem_copy(buf, (const uint8_t *)dev_dp, dev_len);
    uint8_t *p = buf + dev_len;
    p[0] = 4; /* MEDIA_DEVICE_PATH */
    p[1] = 4; /* MEDIA_FILEPATH_DP */
    p[2] = (uint8_t)(file_node_len & 0xFF);
    p[3] = (uint8_t)(file_node_len >> 8);
    mem_copy(p + 4, (const uint8_t *)path, sizeof(path));
    p += file_node_len;
    p[0] = 0x7F;
    p[1] = 0xFF;
    p[2] = 4;
    p[3] = 0;

    EFI_HANDLE child = NULL;
    st = bs->LoadImage(0, ImageHandle, (EFI_DEVICE_PATH_PROTOCOL *)buf, NULL, 0, &child);
    bs->FreePool(buf);
    if (st) return st;

    return bs->StartImage(child, NULL, NULL);
}
