# A 64-bit PCI memory window above RAM: plan

December 18, 2026, branch `dd-pci64` (from `desktop-devices`). Builds
[the accepted design](../specs/2026-12-18-pci-64bit-window-design.md) as written; deviations go in the commit messages
and the design pages updated with the change.

## Steps, in order

1. **Prototype, host side** (one commit, unit-tested): `platform::Window64::above_ram` (OVMF's classic rule, 32 GiB);
   the bus takes both windows (placement puts `Mem64` BARs high, the registry gets a second range, decoding and mapped
   publishes accept either window, a warning for a memory BAR enabled outside both); `_CRS` gains a `QWordMemory` in
   both boots; fw_cfg `opt/ovmf/X-PciMmio64Mb` = `32768`; the display's BAR0 is 64-bit above 64 MiB, `vram_mib` up to
   256; `SNAPSHOT_MAX` 3840 x 2160 after checking the reply path (`OUTPUT_CAP`, `control/mod.rs`); the bound check in
   `cache.rs` `post`. Checked by `tools/natemu-test run tests/unit` (the host crate's tests, the new ones included).
2. **Kernel boot at 4K** (riskiest Linux part): a `display-4k` case in `devices-display` (`vram_mib = 128`,
   3840 x 2160); passes when the bochs driver binds at BAR0 0x800000000, the picture reads back through the descriptor
   and a 4K snapshot, and `natemu: mapped` shows the region at 32 GiB. Then `mapped-bar` with the BAR in the high
   window (above 35 GiB). Checked by `tools/natemu-test run tests/devices -k ...`.
3. **OVMF boot at 4K**: `fw-shell-natemu` and the installer-GUI case with `vram_mib = 128` at 3840 x 2160; the debug
   log's root-bridge dump and resource map show the BAR inside the declared window. The exact log strings come from
   that run's `debug.log`.
4. **Windows 10 under OVMF** (experiment, not a case): the owner's device set on a qcow2 overlay in its own folder,
   started through `tools/vmlock.py shared`; first a baseline on today's display, then 128 MiB at 3840 x 2160. Pass:
   the display region decodes inside the window with Windows at its desktop. Fallback if it fails: split the cause
   (mapped test function high, display low), then a per-boot threshold (firmware boots keep a 32-bit BAR0).
5. **Harden once**: the regression cases (`display-4k`, a 256 MiB OVMF case or kernel case, `mapped-bar` high,
   `pci-multibar` BAR2 high, `l2-iasl`'s DSDT, `run_fw_shell.py`'s inverted Mem64 check), each new check shown to
   fail when it should; docs (`devices.md`, `boot.md`, `memory.md`, configuration and control-API guides, roadmap).
   Checked by `tools/natemu-test run` (affected tier). The gate is the orchestrator's.

## Out of scope

Mapping host memory into a BAR while the guest runs, bridges, hotplug, expansion ROMs, Q35, raising the 256 MiB mapped
total, a launch key for the window, any CPUID change.

## Deviations found while building

- **A firmware boot keeps the display's BAR0 32-bit at every size** (the design's fallback, for another cause than
  Windows). With a 64-bit BAR0, OVMF placed it at 0x800000000 and enabled it, but its console driver (`QemuVideoDxe`)
  asks for the registers as `PciIo` BAR index 2, the third BAR *resource*: a 64-bit BAR0 is one resource, so index 2
  is register 1CH, not 18H. It logs `No mmio bar, fallback to port io`, finds no VBE ports and draws nothing, so
  Windows would have no display (case `fw-shell-natemu-4k`, M2 Max, the first build). OVMF's 32-bit window (960 MiB
  with 3 GiB of RAM) holds 256 MiB, and the shell draws at 3840 x 2160 there. The 64-bit window in firmware boots is
  proved with the mapped test function's 64-bit BAR instead (`--high-bar`). Moving the registers to BAR3 would suit
  OVMF but not Linux's `bochs` driver, which reads them from BAR2.
- **4K needs 128 MiB for a compositor's buffers, not for `Spec::check`**: 64 MiB already holds two 3840 x 2160 frames.
- **OVMF dumps two apertures**: `MemAbove4G` (the window) and an empty `PMemAbove4G` (`CombineMemPMem`). The firmware
  check also reads `AddressWidthInitialization: Pci64Base=... Pci64Size=...`, which OVMF prints whether or not a BAR
  goes high.

## Windows 10 proof (experiment, M2 Max, December 18, 2026)

The owner's Windows 10 VM's devices on a qcow2 overlay of its disk, a copy of its variables, the owner's debug OVMF
image; deleted afterwards. Not a framework case: an experiment the owner allowed.

- **Baseline**, the owner's workspace build (main `c3059cd9`), 1024 x 768, 32 MiB: desktop at 1024 x 768 in about
  three minutes; the display's region enabled at C0000000H.
- **Prototype**, this branch after the fallback, 3840 x 2160, `vram_mib = 128`, plus `debug.io.mapped_testdev`: OVMF
  put the display's 128 MiB BAR0 at C0000000H (32-bit) and the test function's 64-bit BAR at 800000000H; its console
  ran at 3840 x 2160. Windows reached its desktop at **3840 x 2160**, and natemu's report at the end showed both regions
  enabled: the test function's at 32 GiB (Windows kept the firmware's placement in the 64-bit window and turned on its
  decoding), the display's at C0000000H. No outside-the-windows warning.
- So Windows accepts a BAR in the 64-bit window. A 64-bit display BAR0 was not tried under Windows: OVMF's console
  cannot drive it (above), and Windows draws through that console's framebuffer.
