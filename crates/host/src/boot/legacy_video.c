// SPDX-License-Identifier: BSD-2-Clause
//
// Copyright (c) 2020, Seungjoo Kim
// Copyright (c) 2016, Dawid Ciecierski
// Copyright (c) 2014, Red Hat, Inc.
// Copyright (c) 2013 - 2014, Intel Corporation. All rights reserved.
//
// Redistribution and use in source and binary forms, with or without modification, are permitted provided that the
// following conditions are met:
//
// 1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following
//    disclaimer.
// 2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the
//    following disclaimer in the documentation and/or other materials provided with the distribution.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES,
// INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
// DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
// SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
// SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
// WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
// OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//
// Rewritten for natemu from the VESA BIOS Extension 3.0 and UEFI specifications and the i440FX data sheet, after two
// programs that do the same: UefiSeven (Kim, Ciecierski) and the VbeShim it adapts from edk2's OvmfPkg (Red Hat,
// Intel). From them come the calls the handler answers and how, the mode number F1H and claiming page 0
// (third_party/uefiseven).

/*
 * The legacy video helper ([boot.uefi] legacy_video, docs/design/boot.md): an EFI program that natemu gives the firmware,
 * which runs it at every start of the machine before it looks at a boot option.
 *
 * It provides the old video BIOS call, INT 10h, which UEFI firmware for virtual machines does not. Windows 7's boot video
 * driver sets its first screen mode through it; without it Windows 7 stops at "Starting Windows". The program
 *   1. makes C0000H-C7FFFH, where a video BIOS lives, writable memory (i440FX register PAM1),
 *   2. sets the screen to 1024x768 and puts a small INT 10h handler there that offers exactly that mode,
 *   3. points interrupt vector 10h (address 40H) at it, keeps that page out of the free memory, and returns.
 * The firmware then starts whatever it would have started: Windows' own boot manager, or an installer disc.
 *
 * What stays in memory: the handler and, until the system takes over the firmware's memory, page 0 and on some firmware
 * a copy of this program (claim_page0). A restart of the machine clears it all, and the firmware runs the program again.
 */
#include <stdint.h>
#include <stddef.h>

typedef uint64_t UINTN, STATUS;
typedef void *HANDLE;
typedef uint16_t CHAR16;
typedef struct { uint32_t a; uint16_t b, c; uint8_t d[8]; } GUID;
#define API __attribute__((ms_abi))
#define FAILED(s) ((int64_t)(s) < 0)
#define ERROR(n) (0x8000000000000000ull | (n))
#define UNSUPPORTED ERROR(3)
#define BUFFER_TOO_SMALL ERROR(5)

typedef struct { uint32_t type; uint64_t start, virtual_start, pages, attributes; } MEMORY;
typedef STATUS API MAP_FN(UINTN *size, uint8_t *map, UINTN *key, UINTN *step, uint32_t *version);

typedef struct { uint64_t signature; uint32_t revision, size, crc, reserved; } HEADER;
typedef struct {
    HEADER header;
    void *RaiseTPL, *RestoreTPL;
    STATUS (API *AllocatePages)(uint32_t how, uint32_t type, UINTN pages, uint64_t *address);
    void *FreePages;
    MAP_FN *GetMemoryMap;
    void *AllocatePool;
    STATUS (API *FreePool)(void *);
    void *events[6], *InstallProtocolInterface, *ReinstallProtocolInterface, *UninstallProtocolInterface;
    STATUS (API *HandleProtocol)(HANDLE, const GUID *, void **);
    void *Reserved, *RegisterProtocolNotify, *LocateHandle, *LocateDevicePath, *InstallConfigurationTable;
    void *LoadImage, *StartImage, *Exit, *UnloadImage, *ExitBootServices, *GetNextMonotonicCount, *Stall;
    void *SetWatchdogTimer, *ConnectController, *DisconnectController, *OpenProtocol, *CloseProtocol;
    void *OpenProtocolInformation, *ProtocolsPerHandle;
    STATUS (API *LocateHandleBuffer)(uint32_t how, const GUID *, void *key, UINTN *count, HANDLE **out);
    void *LocateProtocol, *InstallMultipleProtocolInterfaces, *UninstallMultipleProtocolInterfaces;
    STATUS (API *CalculateCrc32)(void *, UINTN size, uint32_t *crc);
} BOOT;
typedef struct CONOUT { void *Reset; STATUS (API *OutputString)(struct CONOUT *, const CHAR16 *); } CONOUT;
typedef struct {
    HEADER header;
    CHAR16 *vendor; uint32_t revision;
    HANDLE inHandle; void *in; HANDLE outHandle; CONOUT *out; HANDLE errHandle; void *err;
    void *rt; BOOT *bs;
} SYSTEM;
typedef struct { uint32_t version, width, height, format, masks[4], stride; } MODE_INFO;
typedef struct { uint32_t modes, mode; MODE_INFO *info; UINTN info_size; uint64_t base; UINTN size; } MODE;
typedef struct GOP {
    STATUS (API *QueryMode)(struct GOP *, uint32_t mode, UINTN *size, MODE_INFO **);
    STATUS (API *SetMode)(struct GOP *, uint32_t mode);
    void *Blt;
    MODE *mode;
} GOP;
static const GUID gGop = {0x9042A9DE, 0x23DC, 0x4A38, {0x96,0xFB,0x7A,0xDE,0xD0,0x80,0x51,0x6A}};

enum { ANYWHERE = 0, AT_ADDRESS = 2 };                /* how to allocate pages */
enum { BOOT_CODE = 3, FREE = 7 };                      /* memory types: boot services code, conventional memory */
enum { ROM = 0xC0000, ROM_SIZE = 0x8000, MODE_BLOCK = 0x100, HANDLER = 0x200, WIDTH = 1024, HEIGHT = 768, MODE_NUMBER = 0xF1 };

/* The handler, copied to C000:0200. The two blocks it hands out are at C000:0000 and C000:0100. An unknown call is
 * refused, never waited on. IRET restores the caller's flags, so CLD needs no care. */
extern const uint8_t handler[], handler_end[];
__asm__(
    ".section .rdata,\"dr\"\n .code16\n .globl handler, handler_end\n"
    "handler:\n"
    " cmpw $0x4f00, %ax\n je 1f\n"
    " cmpw $0x4f01, %ax\n je 2f\n"
    " cmpw $0x4f02, %ax\n je 3f\n"
    " cmpw $0x4f03, %ax\n je 4f\n"
    " testb %ah, %ah\n jz 5f\n"
    "9: movw $0x014f, %ax\n iretw\n"                             /* a VBE call that failed */
    "1: pushw %si\n xorw %si, %si\n jmp 7f\n"                    /* 4F00H: controller information */
    "2: pushw %cx\n andw $0x1ff, %cx\n cmpw $0xf1, %cx\n popw %cx\n jne 9b\n"
    " pushw %si\n movw $0x100, %si\n"                            /* 4F01H: mode information */
    "7: pushw %cx\n pushw %di\n pushw %ds\n pushw %cs\n popw %ds\n"
    " movw $128, %cx\n cld\n rep movsw\n"
    " popw %ds\n popw %di\n popw %cx\n popw %si\n"
    "8: movw $0x004f, %ax\n iretw\n"
    "3: pushw %bx\n andw $0x1ff, %bx\n cmpw $0xf1, %bx\n popw %bx\n jne 9b\n jmp 8b\n"   /* 4F02H: the mode is set already */
    "4: movw $0x40f1, %bx\n jmp 8b\n"                            /* 4F03H: linear frame buffer, mode F1H */
    "5: cmpb $0x07, %al\n movb $0x30, %al\n jbe 6f\n movb $0x20, %al\n"   /* AH=0: old text and VGA modes, in name only */
    "6: iretw\n"
    "handler_end:\n .code64\n .text\n");

/* Page 0 holds the interrupt vector, so it must not count as free memory. Older firmware lets a program allocate it. Newer
 * edk2 (seen in edk2-stable202608, CoreInternalAllocatePages) refuses address 0 to everyone, to catch null pointers, and
 * yet goes on listing the page as free. Windows 7's boot manager then asks for the free memory from 0 on, is refused and
 * stops ("BlInitializeLibrary failed 0xc0000225"), with or without this program. For such a firmware a stand-in for
 * GetMemoryMap reports page 0 as taken. It runs from a copy of this program in memory that stays (the code is
 * position-independent), because the firmware unloads the program when it returns. When something else already holds page 0
 * the firmware does not list it as free, and the stand-in changes nothing.
 * Both claims are boot services code: the system may use the memory once it has left the firmware. */
extern uint8_t image_base[] __asm__("__ImageBase");
static MAP_FN *firmware_map;

static STATUS API map_without_page0(UINTN *size, uint8_t *map, UINTN *key, UINTN *step, uint32_t *version) {
    const UINTN room = size ? *size : 0; UINTN own; STATUS s;
    if (!step) step = &own;                              /* optional for the caller, needed here */
    s = firmware_map(size, map, key, step, version);
    if (s == BUFFER_TOO_SMALL) *size += *step;           /* one entry more than the firmware's */
    if (FAILED(s)) return s;
    for (uint8_t *e = map, *end = map + *size; e < end; e += *step) {
        MEMORY *free = (MEMORY *)e;
        if (free->start || free->type != FREE) continue;
        if (free->pages > 1) {                           /* split it: page 0, and the rest one entry further on */
            if (*size + *step > room) { *size += *step; return BUFFER_TOO_SMALL; }
            for (volatile uint8_t *p = end; p-- > e; ) p[*step] = *p;
            MEMORY *rest = (MEMORY *)(e + *step); rest->start = 4096; rest->pages--;
            free->pages = 1;
            *size += *step;
        }
        free->type = BOOT_CODE;
        break;
    }
    return s;
}

static STATUS claim_page0(BOOT *bs) {
    uint64_t at = 0; STATUS s;
    if (!FAILED(bs->AllocatePages(AT_ADDRESS, BOOT_CODE, 1, &at))) return 0;
    const uint32_t bytes = *(uint32_t *)(image_base + *(uint32_t *)(image_base + 0x3C) + 0x50);   /* SizeOfImage */
    if (FAILED(s = bs->AllocatePages(ANYWHERE, BOOT_CODE, (bytes + 4095) >> 12, &at))) return s;
    firmware_map = bs->GetMemoryMap;                     /* before the copy, which needs it */
    for (uint32_t i = 0; i < bytes; i++) ((volatile uint8_t *)at)[i] = image_base[i];
    bs->GetMemoryMap = (MAP_FN *)(at + ((uint8_t *)map_without_page0 - image_base));
    bs->header.crc = 0;                                  /* the table's checksum covers its functions */
    uint32_t crc = 0;
    bs->CalculateCrc32(bs, bs->header.size, &crc);
    bs->header.crc = crc;
    return 0;
}

static inline void outl(uint16_t p, uint32_t v) { __asm__ volatile("outl %0, %1" :: "a"(v), "Nd"(p)); }
static inline uint32_t inl(uint16_t p) { uint32_t v; __asm__ volatile("inl %1, %0" : "=a"(v) : "Nd"(p)); return v; }
static uint32_t pci_read(uint32_t reg) { outl(0xCF8, 0x80000000u | reg); return inl(0xCFC); }
static void pci_write(uint32_t reg, uint32_t v) { outl(0xCF8, 0x80000000u | reg); outl(0xCFC, v); }

static volatile uint8_t *const rom = (volatile uint8_t *)ROM;
static void put(uint32_t at, uint32_t value, int bytes) { while (bytes--) { rom[at++] = (uint8_t)value; value >>= 8; } }
static void text(uint32_t at, const char *s) { do rom[at++] = (uint8_t)*s; while (*s++); }
static uint32_t far(uint32_t offset) { return (ROM >> 4) << 16 | offset; }

static STATUS fail(SYSTEM *st, const CHAR16 *why, STATUS s) {
    st->out->OutputString(st->out, u"natemu: ");
    st->out->OutputString(st->out, why);
    st->out->OutputString(st->out, u"; the old video BIOS call is missing\r\n");
    return FAILED(s) ? s : UNSUPPORTED;
}

/* The display with a frame buffer below 4 GiB, set to 1024x768. */
static STATUS display(BOOT *bs, MODE **out) {
    UINTN n = 0, size; HANDLE *h; STATUS s = bs->LocateHandleBuffer(2 /* by protocol */, &gGop, NULL, &n, &h);
    if (FAILED(s)) return s;
    s = UNSUPPORTED;
    for (UINTN i = 0; i < n && FAILED(s); i++) {
        GOP *g; MODE_INFO *info;
        if (FAILED(bs->HandleProtocol(h[i], &gGop, (void **)&g))) continue;
        for (uint32_t m = 0; m < g->mode->modes && FAILED(s); m++) {
            if (FAILED(g->QueryMode(g, m, &size, &info))) continue;
            int fits = info->width == WIDTH && info->height == HEIGHT && info->format <= 1;
            bs->FreePool(info);
            if (!fits || (g->mode->mode != m && FAILED(g->SetMode(g, m)))) continue;
            if (g->mode->base && g->mode->base < 1ull << 32) { *out = g->mode; s = 0; }
        }
    }
    bs->FreePool(h);
    return s;
}

STATUS API efi_main(HANDLE image, SYSTEM *st) {
    BOOT *bs = st->bs; MODE *mode = NULL; STATUS s;
    (void)image;
    if (pci_read(0) != 0x12378086u) return fail(st, u"not an i440FX machine", UNSUPPORTED);
    if (FAILED(s = display(bs, &mode))) return fail(st, u"no display that can show 1024x768", s);

    pci_write(0x58, (pci_read(0x58) & 0xFF00FFFFu) | 0x00330000u);     /* 59H is PAM0, 5AH PAM1: read and write memory */
    rom[0] = 0x55; rom[1] = 0xAA;
    if (rom[0] != 0x55 || rom[1] != 0xAA) return fail(st, u"C0000H is not writable", UNSUPPORTED);
    if (FAILED(s = claim_page0(bs))) return fail(st, u"no memory", s);
    for (uint32_t i = 0; i < ROM_SIZE; i++) rom[i] = 0;

    /* VBE controller information (VBE 3.0, function 00h). */
    text(0x00, "VESA"); put(0x04, 0x0300, 2);
    put(0x06, far(0x80), 4); text(0x80, "natemu");        /* OEM name */
    put(0x0A, 1, 4);                                      /* 8-bit palette */
    put(0x0E, far(0x90), 4); put(0x90, MODE_NUMBER, 2); put(0x92, 0xFFFF, 2);
    put(0x12, (uint32_t)((mode->size + 0xFFFF) >> 16), 2);
    put(0x16, far(0x80), 4); put(0x1A, far(0x80), 4); put(0x1E, far(0x80), 4);

    /* VBE mode information (function 01h): 1024x768, 32 bits per pixel, linear frame buffer only. */
    const uint32_t m = MODE_BLOCK, pitch = mode->info->stride * 4, bgr = mode->info->format == 1;
    const uint32_t red = bgr ? 16 : 0, blue = bgr ? 0 : 16;
    put(m + 0x00, 0xFB, 2);                               /* supported, colour, graphics, not VGA, no windows, linear */
    put(m + 0x10, pitch, 2); put(m + 0x12, WIDTH, 2); put(m + 0x14, HEIGHT, 2);
    put(m + 0x16, 8, 1); put(m + 0x17, 16, 1);            /* character cell */
    put(m + 0x18, 1, 1); put(m + 0x19, 32, 1); put(m + 0x1A, 1, 1); put(m + 0x1B, 6, 1);   /* planes, bits, banks, direct colour */
    put(m + 0x1E, 1, 1);
    put(m + 0x27, 2, 1);                                  /* the fourth byte is free to use */
    put(m + 0x28, (uint32_t)mode->base, 4);
    put(m + 0x32, pitch, 2);
    for (uint32_t at = 0x1F; at <= 0x36; at += 0x17) {    /* the masks twice: for windowed and for linear modes */
        put(m + at + 0, 8, 1); put(m + at + 1, red, 1); put(m + at + 2, 8, 1); put(m + at + 3, 8, 1);
        put(m + at + 4, 8, 1); put(m + at + 5, blue, 1); put(m + at + 6, 8, 1); put(m + at + 7, 24, 1);
    }

    for (const uint8_t *p = handler; p < handler_end; p++) rom[HANDLER + (p - handler)] = *p;
    volatile uint32_t *vector = (volatile uint32_t *)(uintptr_t)0x40;   /* interrupt 10h */
    __asm__("" : "+r"(vector));
    *vector = far(HANDLER);
    st->out->OutputString(st->out, u"natemu: the old video BIOS call is ready\r\n");
    return 0;
}
