# A 64-bit PCI memory window above RAM: design

Draft, December 18, 2026, branch `desktop-devices`. Roadmap item P2 "A 64-bit PCI memory window above RAM" (owner backlog,
November 24, 2026). One of four parallel desktop designs (virtio tablet, virtio-gpu 2D, HDA playback, this one).

**As built (December 18, 2026; [the plan's deviations](../plans/2026-12-18-pci-64bit-window-plan.md)).** The display's
BAR0 is 64-bit above 64 MiB in a kernel boot only. Under OVMF it stays 32-bit at every size: OVMF's console driver
finds the display's registers only behind a 32-bit BAR0, and without that console Windows has no picture. So the goal
"Windows with the framebuffer BAR above 4 GiB" was not met. What was shown instead: Windows 10 reaches its desktop
at 3840 x 2160 with 128 MiB (32-bit BAR0), and it keeps a 64-bit BAR (the mapped test function's) at 32 GiB and
decodes it there.

## 1. Intent

**Why.** Every memory BAR natemu places sits in one 256 MiB window below 4 GiB. So the Bochs display's video memory
stops at 64 MiB. A 4K desktop needs 128 MiB: a compositor keeps its own two buffers besides the console's, and one
3840 x 2160 frame is about 32 MiB. Later, virtio-gpu 3D needs a 64-bit BAR of several GiB for host-visible memory.

**Goals.**
- A second PCI memory window, above RAM and above 4 GiB, in both boot kinds: kernel (direct) boots, where natemu places
  BARs, and UEFI boots with stock OVMF, where the firmware places them.
- Every 64-bit memory BAR is placed in that window. The display's BAR0 becomes one when `vram_mib` is above 64, so
  every configuration that works today keeps its 32-bit BAR0 and its addresses (the owner's Windows VM included).
- `[display] vram_mib` accepts 128 and 256.
- The control API's `snapshot` takes pictures up to 3840 x 2160 (today it stops at 2560 x 1600).
- With 128 MiB, Linux (kernel boot and OVMF boot) drives the display at 3840 x 2160. Windows 10 under OVMF boots to
  its desktop with the framebuffer BAR above 4 GiB. The resolution Windows picks is recorded, not required: Windows has
  no Bochs driver and keeps the mode OVMF's GOP set.

**Non-goals (this round).** Mapping or unmapping host memory inside a BAR while the guest runs (3D's host-visible
memory; section 8 says what it needs). PCI bridges, hotplug, expansion ROM BARs. Q35. Raising the 256 MiB total of
mapped device memory.

**Anti-goals.** No new launch key for the window: natemu computes it. No change to the advertised CPU (vendor, physical
address width). No GPL code: QEMU is read as a behaviour reference only; edk2 is BSD-2-Clause-Patent and is read as
source. No new machinery beyond a second window value threaded through what exists.

## 2. Current state

### Where the windows are

| Boot | 32-bit window | Defined at | 64-bit window |
|---|---|---|---|
| Kernel | E0000000H-EFFFFFFFH, 256 MiB, natemu's choice | `crates/host/src/pci/mod.rs:44` (`Window::KERNEL`), used at `crates/host/src/linux.rs:512`, `:1002` | none |
| UEFI (i440FX) | OVMF's rule: `4 GiB - 2^k` (C0000000H with 2-3 GiB low RAM, 80000000H with 2 GiB or less) up to FC000000H | `crates/host/src/pci/chipset.rs:36`, `:47-59`, used at `linux.rs:999-1003` | OVMF makes one (32 GiB at 32 GiB for RAM up to 31 GiB), but natemu neither forwards it nor declares it (below) |

The bus forwards one window and decodes BARs itself (`Bus::with_window`, `pci/mod.rs:268`). `Bus::install`
(`pci/mod.rs:350-415`) places, programs, and registers that one window as one registry range. The root bridge's `_CRS`
declares it with one `DWordMemory` (`crates/host/src/boot/acpi.rs:293-301`, assembled at `:323`).

**Placement** (`crates/host/src/pci/place.rs:37-105`). Function 0's BAR0 of at most 64 KiB keeps a 64 KiB stride over
the window's first 2 MiB. Every other memory BAR, 32- or 64-bit, goes upward from start + 2 MiB, largest first, naturally
aligned. A BAR that does not fit is a launch error. A 128 MiB BAR lands at E8000000H and leaves no room for anything
smaller. That is where the 64 MiB cap comes from (`VRAM_MIB_MAX`, `crates/host/src/display/mod.rs:46`). The display asks for
BAR0 as a 32-bit prefetchable BAR (`crates/host/src/display/bochs.rs:172-173`, `:192-195`).

**What OVMF does today (inferred from edk2 source, section 5).** natemu sends no `opt/ovmf/X-PciMmio64Mb`, so OVMF uses
its built-in 32 GiB aperture (`PcdPciMmio64Size`). It places it at 32 GiB (64 GiB with 32 GiB of RAM or more). Its PCI
bus driver puts 64-bit BARs there; `IncompatiblePciDeviceSupportDxe` tells it not to degrade them to 32 bits.
`tests/boot/run_fw_shell.py:97` today fails a run whose debug log shows any `Type = Mem64`/`PMem64` resource line. No production device has a 64-bit BAR today, so
nothing breaks. The debug test functions' 64-bit BARs (`pci_testdev` BAR2, `mapped_testdev` BAR0) would not decode under
OVMF; no UEFI case uses them.

### Audit: paths that assume addresses below 4 GiB

Done now, by reading the code at `desktop-devices`.

| Path | Assumption | Change needed |
|---|---|---|
| `pci::platform::Window` (`pci/mod.rs:37-80`) | `start`/`end` are `u32` | Add a 64-bit window type (u64 bounds). Keep `Window` for the 32-bit one. |
| `place::place` (`pci/place.rs:37-105`) | one memory range for all memory BARs | `Mem64` BARs go to the high window. Same rule there: upward, largest first, naturally aligned. |
| `Bus::install` registry ranges (`pci/mod.rs:401-406`) | registers one memory range | Register the high window as a second range with the same decoder. |
| `decodes`, `MemoryWindow::decode`, mapped-BAR publish (`pci/mod.rs:345`, `:511-512`, `:584-605`) | a BAR decodes only inside the one window | Decodes inside either window. A mapped BAR publishes when wholly inside either. |
| `Bars::assign`/`publish` (`pci/mod.rs:204-240`) | none: both halves of a 64-bit BAR already handled | No change. |
| ACPI `_CRS` (`boot/acpi.rs:293-323`) | only `DWordMemory` | Add a `QWordMemory` for the high window, both boots. |
| `chipset::window` (`pci/chipset.rs:47`) | OVMF's 32-bit rule only | Add OVMF's 64-bit rule beside it (section 4). |
| fw_cfg items (`crates/host/src/fw_cfg.rs:21-37`, `linux.rs:1010-1011`) | no aperture item | Add `opt/ovmf/X-PciMmio64Mb`. |
| Device registry (`crates/host/src/devices.rs:266-271`) and page requests (`devices.rs:469`) | range below 2^40, outside RAM | Already true for the window: no change. |
| Resident claim cache (`Control::claimed_pages`, `crates/abi/src/execution.rs:2135-2139`, `:3396-3404`) | page numbers in `u64` | No change. |
| Request records (`Mmio`, `crates/abi/src/execution.rs:7017`; `gpa: u64`) | none | No change. |
| Region table (`MappedRegion`, `crates/abi/src/execution.rs:1919-1927`; `mmio::mapped`, `crates/runtime/src/execution/mmio.rs:60-74`) | base and length in `u64` | No change. |
| Resident per-page arrays, sized for a 35 GiB physical span (`MAX_GUEST_PAGES`, `crates/abi/src/execution.rs:236-243`). `post` (`crates/runtime/src/cache.rs:6372`) writes without a bound check; `page_gen` (`:834`) is a checked slice index (a panic, not corruption) reached only from fetches of RAM; the rest check (`table_read` `:945-946`, `code_page` `:964-967`, `.get` sites) | every page they see is below 35 GiB | `post`'s callers pass peers only after `code_page`, which refuses pages past RAM, and `install_mapped` (`crates/runtime/src/execution.rs:10031`) takes no page index. Still: **add `table_read`'s bound check to `post`** (one compare, cold path), and test a mapped BAR above 35 GiB (section 6). |
| Mapped alias (`MAPPED_VA`, `MAX_MAPPED_BYTES` = 256 MiB, `crates/abi/src/execution.rs:214-226`); IPA plan (`crates/host/src/vm.rs:160-217`) | none on the BAR's address: a BAR is only a table entry pointing at the region's fixed IPA | No change (section 4, mapped memory). |
| CPUID 80000008H = 0x3028, 40 physical bits (`crates/abi/src/cpu_profile.rs:12`, `:50`) | windows end below 1 TiB | No change: the high window ends at 64 or 96 GiB. |
| Guest walker (`crates/abi/src/paging.rs:132`) | reserved bits from bit 40 up | No change. |
| Kernel-boot memory map (`crates/host/src/boot.rs:342-380`) | lists nothing above RAM | No change: the window stays unlisted, as on QEMU. |
| Display BAR0 (`display/bochs.rs:173`), `VRAM_MIB_MAX` (`display/mod.rs:46`), `VIDEO_MEMORY_64K` (`bochs.rs:99`, a u16 count of 64 KiB units) | 32-bit BAR, at most 64 MiB | `Mem64` prefetchable when above 64 MiB, at most 256. 256 MiB is 4096 units, which fits the u16. |
| Snapshot cap `SNAPSHOT_MAX` = 2560 x 1600 (`display/mod.rs:152`, refused at `:220`; limits reported at `control/mod.rs:681`; error -32005 in `docs/guide/control-api.md:151`, `:306`, `:314`) | no picture larger than 2560 x 1600 | Raise to 3840 x 2160 and check the reply path takes it (a 4K PNG in base64 can be tens of MiB; `MAX_LINE` at `control/mod.rs:51` bounds requests only, to be confirmed for replies). |
| `pci/memory.rs:8-15` comment ("any region fits in any boot's window"); size-probe comments (`pci/mod.rs:195-196`, `Bus::install`) | a region fits the 32-bit window; an all-ones probe lies outside the window | Reword. A 256 MiB region needs the high window, and a low-half probe of a BAR at 32 GiB can land inside the high window (as on hardware; guests size with decoding off). |

## 3. Approaches

**A. A 64-bit window above RAM in both boots (chosen).** This is the roadmap's work. It serves 4K Bochs, and it is the
place 3D's big BAR will go. The cost is a second window value through bus, placement, ACPI and fw_cfg, plus one
fw_cfg file.

**B. Stopgap: first-fit placement in today's kernel window, `vram_mib` up to 128.** A small change. Under OVMF a 128
MiB 32-bit BAR already fits the firmware's 960 MiB window. But 256 MiB never fits the 256 MiB kernel window, and
3D is not served. Keep this in reserve only if 4K must ship before A.

**C. A bigger 32-bit kernel window.** Kernel boots allow low RAM up to 3 GiB, so the window must fit in 3-4 GiB around
the I/O APIC, local APIC and virtio-MMIO pages: under 1 GiB at best. 3D is not served. Rejected.

**Where the high window sits.**
- *Computed from RAM by OVMF's own rule (chosen).* natemu and OVMF reach the same answer from the same inputs (the
  `etc/e820` natemu sends and the aperture size). The kernel boot uses the same function, so there is one rule.
- *Fixed base, for example 64 GiB.* OVMF would need `etc/reserved-memory-end`, which means "memory hotplug ends
  here". That is a misuse of a file with another meaning. Rejected.
- *OVMF's dynamic window at the top of the physical space.* OVMF uses it only when it trusts CPUID's physical width.
  natemu shows GenuineIntel with 40 bits, which OVMF treats as untrusted (Intel's trusted values are 36 and 39). Trust
  would need a CPU-profile change (GuestPhysBits, or 41+ bits), and that touches every guest. Rejected.

**How OVMF is told the size.**
- *Not told:* today's 32 GiB build default.
- *`opt/ovmf/X-PciMmio64Mb` (chosen):* natemu states the size. Today its value equals OVMF's default, so it changes
  nothing now. What it buys: it pins the size against a build with another default, and it keeps the classic placement
  if natemu's CPUID width ever becomes trusted (GuestPhysBits, an AMD profile), because an override turns off the
  dynamic window. A case checks the placement OVMF actually made (section 6).
- *`etc/hardware-info` host-bridge records:* a newer, larger format. Rejected to stay lean.

## 4. The design

**The window.** Size 32 GiB, natemu's constant: QEMU's and OVMF's default, with room for a 16 GiB 3D BAR. Base: OVMF's
classic rule, `MemDetect.c` `PlatformGetFirstNonAddress`:

    first = max(4 GiB, end of RAM above 4 GiB)        // as OVMF scans etc/e820
    base  = align_up(align_up(first, 1 GiB), 32 GiB)  // 1 GiB, then natural alignment of the size
    window = [base, base + 32 GiB)

With natemu's RAM limit (34 GiB, physical span to 35 GiB): RAM up to 31 GiB gives 32-64 GiB; 32-34 GiB gives 64-96 GiB.
One function, `pci::platform::Window64::above_ram(high_ram_end)` (name for the builder to choose), serves both boots. A
unit test pins it against OVMF's formula for RAM sizes 1, 3, 8, 31, 32 and 34 GiB.

**Kernel boot.** The bus gets both windows. `place` puts every `Mem64` BAR in the high window: upward from its base,
largest first, naturally aligned. Other memory BARs keep today's rule in the 32-bit window. The stride rule wins over
"64-bit goes high": a function 0 BAR0 of at most 64 KiB keeps its stride address whatever its kind (no device has one
today). A 128 MiB display BAR0 then sits at 32 GiB. The 32-bit window keeps the small BARs.

**UEFI boot.** natemu adds `opt/ovmf/X-PciMmio64Mb` = `"32768"` (ASCII decimal, as QEMU's `-fw_cfg name=...,string=`)
and computes the same window from the RAM it puts in `etc/e820`. OVMF places BARs itself. The bus forwards both windows
and follows the guest's BARs as today.

**Which BARs go high.** Every 64-bit memory BAR, in both boots. That is what OVMF does: its PCI bus driver puts 64-bit
BARs in the 64-bit aperture, and `IncompatiblePciDeviceSupportDxe` keeps it from degrading them to 32 bits. natemu's
64-bit BARs are all prefetchable (the display's large BAR0, the two test functions). The roadmap's "64-bit prefetchable" therefore holds as an invariant. A debug assertion in `Bars::new` or the configuration keeps it true. On a root bridge, a non-prefetchable
64-bit BAR above 4 GiB is legal anyway. The 32-bit-only limit applies to bridges' non-prefetchable windows.

**The display's BAR0 rule.** `bochs::requests` asks for a 64-bit prefetchable BAR0 when `vram_mib` is above 64, and a
32-bit prefetchable one otherwise, as today. Every configuration that works today stays exactly as it is in both boots,
including the default of 32 MiB and the owner's Windows VM. The high path is covered by the 4K case and the test
functions. If Windows rejects a high framebuffer, the fallback is a per-boot threshold. The virtio-gpu 2D design's
virtio-vga-style BAR0 is a small fallback framebuffer (default 16 MiB, at most 64). Under this rule it stays 32-bit, and
only a framebuffer above 64 MiB would go high.

**A firmware BAR outside both windows.** When a configuration write enables a memory BAR that lies outside both
windows, natemu prints one stderr line, for example `PCI 02.0 BAR0 at 0x1000000000: outside the windows natemu
forwards`. Such a BAR does not decode, so a user's OVMF build that disagrees with the rule would otherwise just give
a black screen.

**ACPI.** `\_SB.PCI0._CRS` gains a `QWordMemory` (ACPI 6.5, 6.4.3.5.1, tag 8AH): producer, positive decode, min and
max fixed, cacheable, read-write (as QEMU's i440FX DSDT declares its 64-bit hole), granularity 0, `base`, `base +
32 GiB - 1`, translation 0, length 32 GiB. It goes in both boots whenever there is a bus. With no 64-bit BAR it is
harmless, and declaring it always is the simpler rule. `RootBridge` (`boot/acpi.rs:273-277`) gains the high
window. Linux trusts `_CRS` when it decides whether to keep a BAR where it was placed. Windows `pci.sys` checks firmware
BARs against `_CRS` too, so the declaration must match OVMF's choice exactly. It does, because both use the same rule.

**CPUID.** No change. Leaf 80000008H stays 40 physical bits (1 TiB). The window ends at 96 GiB at most. OVMF ignores
the 40 (section 5) and works from the fw_cfg size and RAM. Linux drops root windows above its physical width; 96 GiB
is far below.

**Memory map.** No change. The kernel boot's e820 lists nothing above RAM, and OVMF's `etc/e820` lists RAM only. Like
QEMU, the window is space nobody lists. MTRRs need nothing either: the resident decides device versus RAM by address,
not memory type.

**Mapped device memory.** No change. A BAR's guest-physical address never becomes an IPA. The resident's shadow maps a
BAR page onto the region's fixed IPA above the backing (`vm.rs:160-182`). So the high window costs no IPA bits and no
Hypervisor.framework setting. The 256 MiB total (`MAX_MAPPED_BYTES`) stays:
- 128 MiB (4K) fits beside the debug test function's 2 MiB.
- 256 MiB fits only alone. VM creation already refuses more (`vm.rs:195-199`); the display check should say so at
  launch.

Raising the total later is cheap but not needed now. The alias lives in the 3-4 GiB hole of the resident's RAM alias, below the
16 MiB firmware image, so the hard bound is 1008 MiB: 512 MiB is the next power of two. That change is two constants and
a test (`alias_fits_the_hole_slots`, `crates/host/src/execution.rs:15225`). It needs no new table pages, since that
GiB's level-2 table exists in every window, and it adds at most 256 MiB of IPA. Host memory is spent only on touched pages.

**Snapshot.** `SNAPSHOT_MAX` becomes 3840 x 2160, so the control API reads back a 4K picture. The builder confirms
that the socket's reply path carries a 4K PNG in base64 with no line limit, then updates the -32005 text in
`docs/guide/control-api.md`. Until that lands, a 4K check reads the picture through the mapped `framebuffer`
descriptor, as `tests/devices/run_display.py` already does.

**Launch keys.** None new. `[display] vram_mib` accepts powers of two from 4 to 256.

**Docs to update in the same change.**
- `docs/design/devices.md`: the window, BAR placement.
- `docs/design/boot.md`: the fw_cfg items, and "A PCI window per boot".
- `docs/design/memory.md`: mapped device memory, where a BAR may sit.
- `docs/guide/configuration.md`: `vram_mib` text, the key table, and the error table.
- `docs/guide/control-api.md`: the snapshot limit and error -32005.
- `docs/roadmap.md`: the P2 item, and the "Still missing" note in the multi-BAR P1 item.
- The module comments of `fw_cfg.rs`, `pci/place.rs`, `pci/chipset.rs`.

## 5. Facts

| Fact | Kind | Source |
|---|---|---|
| OVMF reads `opt/ovmf/X-PciMmio64Mb` (MiB, at most 16 TiB) and sets the aperture size, marking it an override | source-backed | edk2 `edk2-stable202608` `OvmfPkg/Library/PlatformInitLib/MemDetect.c`, `PlatformGetFirstNonAddress` |
| Base = RAM end above 4 GiB (from `etc/e820`, at least 4 GiB), aligned to 1 GiB, then to the largest power of two not above the size | source-backed | same function |
| Default aperture 32 GiB (`PcdPciMmio64Size` 0x800000000) | source-backed | `OvmfPkg/OvmfPkgX64.dsc`; `OvmfPkg/PlatformPei/Platform.c:373` |
| CPUID's width is trusted only if GuestPhysBits is set, or 41+ bits, or Intel with 36/39, or AMD with 40. natemu shows GenuineIntel and 40, so it is untrusted. OVMF then sizes from the aperture's end (36 bits for 64 GiB) and the dynamic window is not used | source-backed (rule); inferred (natemu's case: vendor at `cpu_profile.rs:18`, width at `:50`) | `MemDetect.c`, `PlatformAddressWidthFromCpuid`, `PlatformAddressWidthInitialization` |
| natemu does not show 1 GiB pages (80000001H EDX bit 26 clear), which would also cap a trusted width at 40 | inferred | `cpu_profile.rs:43` (EDX 0x28100000) |
| OVMF's root bridge decodes the 64-bit aperture whenever its size is nonzero; the PCI bus driver puts 64-bit BARs there, and `IncompatiblePciDeviceSupportDxe` stops it degrading them to 32 bits | source-backed | `OvmfPkg/Library/PciHostBridgeLib/PciHostBridgeLib.c:54-59`; `OvmfPkg/IncompatiblePciDeviceSupportDxe/IncompatiblePciDeviceSupport.c` |
| The host bridge allocates within the aperture bottom-up from its base | inferred (one read) | `MdeModulePkg/Bus/Pci/PciHostBridgeDxe/PciHostBridge.c`, `AllocateResource` |
| With natemu's untrusted CPUID width, `PlatformDynamicMmioWindow` is never called, so its log lines (`using fwcfg override`, `Pci64 Base`, `Pci64 Size`) never print. What does print on this path: the root bridge's aperture dump (`MemAbove4G: <base> - <limit> ...`) and the PCI bus driver's resource map (`Type = Mem64`/`PMem64` lines with the BAR's base) | source-backed (exact text to confirm from a prototype's `debug.log`) | `MemDetect.c:811-837`, `:1114-1119`; PciHostBridgeDxe's root-bridge dump; `tests/boot/run_fw_shell.py:97` already parses the resource map |
| The rule holds for the pinned edk2 source. The owner's `resources/OVMF.fd` and QEMU's edk2 build are other builds | inferred | each proof run's log confirms it for its image |
| QemuVideoDxe takes the framebuffer base from BAR0 as 64 bits, reads the EDID's preferred mode, and offers 3840 x 2160 when video memory holds it | source-backed | `OvmfPkg/QemuVideoDxe/Gop.c:72`, `Initialize.c:234-240`, `:289-376` |
| Hypervisor.framework API: `hv_vm_config_get_default_ipa_size`, `hv_vm_config_get_max_ipa_size`, `hv_vm_config_set_ipa_size` (macOS 13+). natemu raises the IPA size to what backing plus regions need | source-backed | `crates/host/src/vm.rs:24-27`, `:202-217`; Apple's Hypervisor docs |
| IPA default 36 bits, maximum 40, on M2 Max and on Mac mini M4 (macOS 26.6.2) | experiment (a scratch C program calling the two getters, December 18) | not a framework case. M1 and M3 not measured (the M3 Air was unreachable): hypothesis that they also allow at least 36. It does not matter here, because BAR addresses use no IPA |
| Guest RAM at most 34 GiB (physical span 35 GiB), bounded by the resident's private page-table space | source-backed | `crates/abi/src/execution.rs:228-243`; `crates/driver/src/drivers/linux.rs:245`; `docs/design/interrupts-smp.md:76` |
| A BAR's guest-physical address is only a table entry; the region is mapped once at a fixed IPA above the backing | source-backed | `docs/design/memory.md` "Mapped device memory"; `vm.rs:160-182` |
| Mapped total 256 MiB, at most 8 regions; the alias bound is the 3-4 GiB hole below the firmware image | source-backed | `crates/abi/src/execution.rs:214-226` |
| qcow2 overlays over a raw base are supported: created at the first launch when missing, base read-only with a shared lock | source-backed | `docs/guide/configuration.md` "Overlays"; `docs/design/devices.md` "qcow2 rules" |
| Windows `pci.sys` and `BasicDisplay` accept a GOP framebuffer and a firmware BAR above 4 GiB | hypothesis | retired by the Windows proof run (section 6) |
| Linux accepts a 64-bit `_CRS` window and keeps BARs placed in it (`root bus resource [mem ... window]`) | inferred (standard x86 ACPI host bridge handling) | checked in the kernel-boot prototype's dmesg |

## 6. Prove first

The smallest prototype: all of section 4, built on a work branch, without regression cases. Riskiest first. Every VM
starts through the framework, or for the Windows experiment under `tools/vmlock.py`.

1. **Host-side unit checks**, minutes. Run with `tools/natemu-test run` on the unit family:
   - the window rule against OVMF's formula;
   - placement putting a 128 MiB `Mem64` BAR at 32 GiB, and the stride rule winning for a small `Mem64` BAR0;
   - the display asking for a 32-bit BAR0 up to 64 MiB and a 64-bit one above;
   - the `_CRS` bytes with the `QWordMemory`, and the fw_cfg file;
   - a 3840 x 2160 snapshot accepted;
   - the outside-both-windows warning.
2. **Kernel boot, the display case's Linux.** Add a temporary case to the `devices` family on the work branch (it
   becomes `display-4k`): the `display` case's launch with `vram_mib = 128`, `width = 3840`, `height = 2160`. Pass when:
   - dmesg shows the 64-bit root window and the bochs driver at a BAR0 of 0x800000000;
   - kms_pattern's picture reads back, through the mapped `framebuffer` descriptor and through a 4K `snapshot`;
   - natemu's `natemu: mapped` line shows the region enabled at 32 GiB.

   Then the `mapped-bar` case with its BAR moved to the top 2 MiB of the window (above 35 GiB).
3. **OVMF, Linux, with a display.** Run `fw-installer-gui-debian-natemu`, the firmware case that already judges "Linux's
   display driver took over the firmware's framebuffer". Run it with a temporary launch of `vram_mib = 128` at
   3840 x 2160, and the debug console on as the suite has it. Pass when:
   - the debug log's root-bridge dump shows `MemAbove4G` from 0x800000000 to 0xFFFFFFFFF;
   - the resource map shows the display's BAR0 as a `Mem64`/`PMem64` line with a base inside that window;
   - the installer's screen appears in a 4K snapshot.

   Also run `fw-shell-natemu` with the same display settings: the shell draws, and the resource map shows the BAR in
   the window.
4. **OVMF, Windows 10.** An experiment, not a case, and the numbers from it are experiments (the orchestrator's ruling
   from the owner's words). The rules:
   - It runs in its own folder outside the owner's VM folder: `<run>/pci64-proof/windows/`, where `<run>` is the owner's natemu run folder (machine-local; never written into git).
   - It has its own qcow2 overlay, its own copy of the variables, its own compile cache and its own control socket.
   - It has the same device set as the owner's VM, so only the display differs.
   - It starts as `python3 tools/vmlock.py shared natemu --config <that folder>/vm.toml`, and never while the owner's VM
     runs (its lock on `disk.raw` would also refuse).

   First copy `<run>/vms/windows/nvram.bin` into the folder. Run once on
   today's build with today's display (1024 x 768, default video memory) to learn what Windows does on the overlay. Then
   run the prototype with this file:

   ```toml
   # Proof run for the 64-bit PCI window: an overlay over the owner's Windows disk; the owner's disk, variables,
   # cache and socket are never touched. Same devices as vms/windows/vm.toml except [display].
   [machine]
   ram = "8G"
   vcpus = 8

   [engine]
   compile_cache = "<run>/pci64-proof/windows/cache.raw"
   compile_cache_mb = 2048

   [serial]
   stdin = true

   [boot.uefi]
   image = "<run>/resources/OVMF.fd"
   nvram = "<run>/pci64-proof/windows/nvram.bin"   # the copy

   [[disk]]
   id = "virtio"
   path = "<virtio-win ISO, as in the owner's vm.toml>"
   media = "cdrom"
   readonly = true

   [[disk]]
   id = "root"
   bus = "sata"
   path = "<run>/pci64-proof/windows/disk.qcow2"   # created at first launch
   backing = "<run>/vms/windows/disk.raw"          # read-only, never written

   [[nic]]
   id = "net0"

   [[rng]]
   id = "rng0"

   [display]
   device = "bochs"
   width = 3840
   height = 2160
   vram_mib = 128

   [control]
   socket = "<run>/pci64-proof/windows/vm.sock"

   [debug.io]
   debugcon = "<run>/pci64-proof/windows/debug.log"
   ```

   The window's pass condition does not depend on the resolution. With Windows at its desktop:
   - natemu's `natemu: mapped` line shows the display's region enabled at a base of 32 GiB or more (or the debug log's
     resource map shows it, if the image is a debug build);
   - a snapshot shows the desktop.

   The resolution Windows took is recorded separately: it depends on the OVMF build and the copied variables, not on the
   window. If Windows fails, split the cause before falling back. Boot once with the debug mapped test function (a
   64-bit BAR that is not a framebuffer) and a 32-bit display, and see whether Windows keeps that BAR above 4 GiB. 3D's
   BAR will meet the same question. Deleting the folder undoes everything.
5. **Regression cases, once the goal is met.**
   - Unit tests from step 1.
   - In the `devices` family: `display-4k` (step 2), and `mapped-bar` moving its BAR above 35 GiB.
   - In the `boot` family, `tests/boot/run_fw_shell.py:97` is inverted. Today a `Mem64` resource line fails the run; now
     every `Mem64`/`PMem64` line's base must lie in the 64-bit window natemu declared, and the `MemAbove4G` line must
     equal it. This catches a changed OVMF rule (another base or size). A dropped `X-` knob changes nothing visible
     today, because 32768 is OVMF's default.
   - `fw-installer-gui-debian-natemu` gets the same check, if it stays in its campaign tier with a 4K launch.
   - Existing cases whose expected values move: `pci-multibar` (the test function's 64-bit BAR2 goes high), `mapped-bar`
     (its BAR0 goes high; the publish count), the `l2-iasl` DSDT decompile, and every case run by `run_fw_shell.py`.

   Then the gate before merging. The change alters what natemu does.

## 7. Risks and unknowns

| Risk | Cheap way to retire it | If it fails |
|---|---|---|
| Windows rejects a framebuffer or BAR above 4 GiB | Proof step 4, early: it needs only the UEFI half. Split framebuffer from BAR with the mapped test function | Raise the 64-bit threshold in firmware boots: OVMF's 32-bit window (960 MiB with 3 GiB of low RAM) holds 256 MiB |
| A resident per-page array is indexed with a BAR page above 35 GiB | The bound check added to `post`; proof step 2's moved `mapped-bar` | Add the check where another site lacks it |
| OVMF's rule differs in another build (the owner's image, QEMU's edk2) | The inverted `run_fw_shell.py` check; the outside-both-windows warning | Follow the new rule in `chipset.rs`, as for the 32-bit window |
| The 4K snapshot reply is too large for the control socket | Unit test of a 3840 x 2160 snapshot through the server | Keep the cap and read 4K through the mapped descriptor |
| A test pins today's BAR addresses or the Mem64 ban | The cases listed in step 5 | Update them |
| 3840 x 2160 refused by the EDID check | `edid::fits(3840, 2160)` unit test (4095 x 2048 is already accepted; 4K at 60 Hz is inside the pixel-clock bound) | None expected |

**Left to the builder:**
- the names and exact type of the second window;
- the debug assertion's place and the warning's wording;
- the display check's wording for 256 MiB;
- the exact OVMF log strings, taken from a prototype's `debug.log`.

## 8. What 3D adds later

virtio-gpu host-visible memory is a shared-memory region (a virtio PCI capability) on a 64-bit prefetchable BAR of
several GiB. The host maps and unmaps blob resources into it while the guest runs. This design gives it a window: a
16 GiB BAR fits the 32 GiB window, and the window's size is one constant. On top, 3D needs:
- **A region bigger than the alias hole.** The 3-4 GiB hole caps mapped memory below 1 GiB. A large region needs its
  own alias slot in the resident's tables and IPA space beyond the backing. HVF allowed 40 bits in the scratch experiment (M2 Max and M4 only, section 5).
- **Mapping and unmapping parts of a region while running.** That means `hv_vm_map`/`hv_vm_unmap` on 16 KiB host
  pages, plus the existing remap shootdown limited to the affected range. Because shadows translate each 4 KiB guest
  page on its own, a blob's guest offset need not match host page alignment. The region table would hold
  offset-to-IPA entries per blob, not 8 fixed regions.

Nothing in this round fixes the window's size or the region count in a way that would block either.
