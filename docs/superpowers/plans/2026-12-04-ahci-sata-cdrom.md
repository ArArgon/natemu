# AHCI (SATA Hard Disk + ATAPI CD-ROM) Implementation Plan

## Goal

Add an Intel ICH9-style AHCI 1.3.1 PCI controller (`crates/host/src/ahci/`) supporting both **SATA ATA hard disks** and **ATAPI CD-ROMs**, configured under `[[disk]]` via `bus` and `media`.

Primary driver: unblock M4 stock Windows 10/11 ISO + `virtio-win.iso` installs (optical CD-ROM media for `sources\install.wim` and `virtio-win` drivers, plus optional SATA disk fallback) while keeping the repository lean and reusing `disk::Image`, `pci::Bus`, `Irqs::wired`, and `Backing::copy_guest_windowless`.

## Out of Scope (v1)

- **NCQ** (`CAP.SNCQ = 0`; `PxSACT` is unused beyond reset-clear).
- **Plain PCI MSI** (`0x05` capability) — v1 uses shared INTx via `Irqs::wired`; plain MSI can be added later if small-block AHCI performance ever matters.
- **Hotplug, port multipliers, staggered spin-up** (`CAP.SSS = 0`).
- **Runtime media eject/change** on ATAPI CD-ROMs, optical audio CDs, and DVD CSS.
- **NVMe** (`bus = "nvme"` is reserved for future work; only `"virtio"` and `"sata"` are implemented here).
- **Windows ISOs in `tests/`** — per owner rule, Windows tests remain ad-hoc outside the framework; any Windows strictness or discrepancy found later becomes a minimal self-contained unit or Linux reproducer.

## Performance Expectation

Anchored to natemu's measured `virtio-blk` baseline on Apple M2 Max (`crates/host/src/virtio/README.md`):
- **Measured `virtio-blk` reference:** MMIO (INTx) ≈ 19k IOPS / 75–77 MB/s (4 KiB QD1) and 27–31k IOPS (QD16, 1 vCPU); PCI (MSI-X) ≈ 27.8k IOPS / 111 MB/s (QD1), 75–100k IOPS (QD16), and 3.5–5.0 GB/s (1 MiB direct).
- **Sequential / ISO / CD-ROM / OVMF (AHCI):** Hundreds of MB/s to ~1–3+ GB/s via batched `copy_guest_windowless` + APFS page cache (and OVMF polls `PxCI` without IRQ/EOI exits). Effectively on par with `virtio-blk` for ISO boots and OS installs, where guest translation and decompression dominate.
- **Small random 4 KiB I/O (SATA HDD):** Expected ~12–18k IOPS (~50–75 MB/s) at QD1 (~0.6–0.8× `virtio-blk` MMIO, ~0.45–0.65× `virtio-blk` PCI) because each INTx completion incurs ISR MMIO exits (`IS`, `PxIS` read/RW1C) + an IOAPIC EOI exit; capped near ~12–18k IOPS at QD16+ because `CAP.SNCQ = 0` limits queue depth per port to 1.
- **Performance hygiene built in:**
  - Expose only `ports = sata_count` (`CAP.NP = ports - 1`, `PI = u32::MAX >> (32 - ports)`) to avoid ~30× wasted port-probe exits during boot.
  - Batch reading Command Header + Command Table + PRDT into minimal `Transfer::Read` calls, and batch `(payload + Received FIS + PRDBC)` into a single `copy_guest_windowless` call whenever transfers fit `MAX_BYTES` (1 MiB) and `MAX_SPANS` (1,160).

---

## Configuration Design (`crates/launch/src/config.rs`, `crates/cli/src/flags.rs`, `crates/host/src/linux.rs`)

Add two orthogonal keys to `[[disk]]`:
- `bus`: `"virtio"` | `"sata"` (future: `"nvme"`). Default: `"virtio"` when `media = "disk"`, `"sata"` when `media = "cdrom"`.
- `media`: `"disk"` (default) | `"cdrom"`.

### Layering & Resolution
- Keep `bus: Option<DiskBus>`, `media: DiskMedia`, and `readonly: Option<bool>` unresolved on `config::Disk` through TOML loading (`apply_file`), CLI flags (`--disk` sets `bus: None, media: DiskMedia::Disk, readonly: None` in `crates/cli/src/flags.rs`), and `--set disk.ID.{path,readonly,backing,snapshot,bus,media}` (`DEVICE_KEYS` in `crates/launch/src/config.rs`).
- Resolve effective `(bus, readonly)` **after** `apply_flags` and `--set`, before `validate_settings`'s shared-file/backing checks, `Config::restarts()`, and `to_boot()`.

### Validation (mirrored in `crates/launch/src/config.rs` and `Boot::prepare` / `Boot::placed` in `crates/host/src/linux.rs`)
- `media = "cdrom"` with `bus = "virtio"` → launch error.
- `media = "cdrom"` implies read-only; explicit `readonly = false`, `backing`, or `snapshot = true` → launch error.
- At most 32 SATA devices (`1..=32` AHCI ports).
- `validate_boot` UEFI/firmware MMIO check (`crates/launch/src/config.rs`): only trigger when `cfg.disks.iter().any(|d| effective_bus(d) == Virtio) && t.disk == Mmio` (update wording to `"virtio disk"` so SATA-only or SATA-plus-PCI-virtio boots pass cleanly).
- Existing configs omitting `bus` and `media` behave identically (`bus = "virtio"`, `media = "disk"`, `readonly = false`).

---

## Ordered Implementation Slices

### Slice 1 — `disk::raw` CD-ROM Sizing & Exact Read/Write Helpers
**Files:** `crates/host/src/disk/raw.rs`, `crates/host/src/disk/mod.rs`

- Allow arbitrary nonzero file lengths (`len > 0 && len <= i64::MAX as u64`) when opening a read-only raw image for `media = "cdrom"` (`open_cdrom` or `read_only_unaligned` flag in `raw::inspect`/`raw::image`), while preserving strict `>= 512 && % 512 == 0` checks for normal disks and qcow2.
- Share/expose `read_exact_at` and `write_exact_at` loops over `DiskBackend::read`/`write` so short `pread`/`pwrite` counts are always retried to completion (matching `crates/host/src/virtio/block.rs`).
- **Checks:** Unit tests verifying tiny/non-512B-aligned raw ISOs open read-only for CD-ROM, normal disks still reject `< 512` or `% 512 != 0`, and simulated short `DiskBackend::read` returns are looped completely.

### Slice 2 — AHCI PCI Function, HBA/Port Registers, Worker Pool & DMA
**Files:** `crates/host/src/ahci/mod.rs`

- **PCI Identity & Capabilities:**
  - Intel ICH9 AHCI: vendor `0x8086`, device `0x2922`, revision `0x02`, class `PciClassCode::MassStorage` (`0x01`), subclass `PciMassStorageSubclass::SataController` (`0x06`), prog-if `0x01` (AHCI 1.0), subsystem `0x1AF4:0x1100`, `INTA#` (`1 << 8` in `config_read(15)`).
  - Minimal 8-byte PCI Power Management capability (`PciCapabilityId::PowerManagement = 0x01`) for Windows `storahci.sys` compatibility.
  - Single **BAR5** (`Mem32`, 8 KiB — covers generic HBA registers + up to 32 ports).
- **PCI Config & MMIO Rules:**
  - OR `Status.INTERRUPT_STATUS` (`1 << 19`) in `config_read(1)` while an interrupt is pending (independent of `COMMAND.INTX_DISABLE`).
  - Gate **all** DMA (Command List/Table fetches, payload PRDT, `PRDBC`, and `PxFB` FIS writes including Initial D2H FIS) on `COMMAND.BME` (bit 2); defer pending DMA/initial FIS posting until `config_write` sets `BME`.
  - `bar_access` supports aligned 1/2/4/8-byte BAR5 reads and aligned 4/8-byte writes, dropping reserved writes cleanly and **never** returning `Access::Refused` (which halts the guest with `mmio::DEVICE` in `crates/host/src/devices.rs`).
- **HBA Registers (`0x00..0x28`):**
  - `CAP`: `NP = ports - 1`, `NCS = 31` (32 command slots), `S64A = 1`, `SAM = 1`, `SCLO = 1`, `ISS = 3` (Gen3 6 Gbps), `SNCQ = 0`, `SSS = 0`.
  - `GHC`: `AE` (RO=`1` per `CAP.SAM = 1`), `IE` (RW), `HR` (RW1S, cleared once reset drain completes).
  - `IS`: computed dynamically from `(PxIS[p] & PxIE[p]) != 0`; RW1C clears underlying latched bits only to the extent `(PxIS[p] & PxIE[p])` is clear, matching AHCI 1.3.1 §3.1.3 so clearing `IS` before `PxIS` never loses an interrupt.
  - `PI`: `u32::MAX >> (32 - ports)` (avoids `1u32 << 32` shift overflow when `ports == 32`).
  - `VS = 0x0001_0301`, `CAP2 = 0`.
- **Per-Port Registers (`0x100 + p * 0x80`):**
  - `PxCLB/U`, `PxFB/U` (handling both 64-bit and split 32-bit MMIO accesses).
  - `PxIS` (RW1C: `DHRS`, `PSS`, `PCS`, `TFES`, etc.) and `PxIE`.
  - `PxCMD`: `ST`, `FRE`, `FR`, `CR`, `SUD` (RO=`1` per `CAP.SSS = 0`), `POD`, `ATAPI` (RW), `CLO` (sets `PxTFD.STS.{BSY, DRQ} = 0` and self-clears `CLO`). Enforce `ST` 0→1 requires `FRE == 1` (`FR == 1`); `ST` 1→0 clears `PxCI`, `PxSACT`, and resets `CCS` to `0`; ignore `FRE = 0` while `ST || CR`.
  - `PxTFD`, `PxSIG`, `PxSSTS`, `PxSCTL`, `PxSERR` (RW1C), `PxSACT`, `PxCI` (W1S).
- **Link-Up, OVMF Boot, COMRESET & Error Halt:**
  - At power-on and after `GHC.HR = 1`, link starts up (`PxSSTS = 0x133` — `DET=3, SPD=3, IPM=1`, `PxTFD = 0x50`, `PxSIG` set) and posts Initial D2H Register FIS (`PxIS.DHRS`) once `FRE && BME` are enabled (OVMF `AhciMode.c` checks `PxTFD`/`PxSIG` without always issuing COMRESET first).
  - COMRESET (`PxSCTL.DET = 1`): clears `PxSSTS = 0`, `PxTFD = 0x7F`, `PxSIG = 0xFFFF_FFFF`; on `DET` 1→0, restores `PxSSTS = 0x133`, sets `PxSERR.DIAG.X | DIAG.N` and `PxIS.PCS`, sets `PxTFD = 0x50` + `PxSIG`, and posts Initial D2H FIS + `PxIS.DHRS` when `FRE && BME`.
  - Any command finishing with `STS.ERR` (`0x01`) or `STS.DF` (`0x20`) sets `PxIS.TFES` (bit 30) and halts port slot execution until `PxCMD.ST` cycles `1→0`.
- **Concurrency, Worker Pool, `Irqs::busy`, `quiesce()` & `copy_guest_windowless`:**
  - MMIO handlers never block; they update state under the AHCI mutex and wake a scoped owner thread (`Ahci::run`) via `Condvar`.
  - Offload blocking `DiskBackend` calls (`read`, `write`, `sync`, `discard`) to a small worker pool with `CALL_LIMIT` (120 s) watchdog + sticky sync-error handling (mirroring/reusing `virtio/block.rs` so slow `fsync`/`pread` on one port never stalls other ports or trips 500 ms `CR` / 1 s `HR` timeouts).
  - Hold an `Irqs::busy` guard whenever any port has active `PxCI`, reset drain in progress, or pending Initial D2H delivery.
  - `PxCMD.ST` 1→0 and `GHC.HR` cancel the active `CopyPermit` and drain asynchronously (`CR` / `HR` stay set until workers and copies finish).
  - `Function::quiesce()` closes admission, kicks async drain + `backend.sync(true)` (`F_FULLFSYNC`) on workers for all writable SATA disks, and returns `Ok(false)` until complete, then `Ok(true)` (or sticky `Err`).
  - **`copy_guest_windowless` drain guarantee:** Chunk PRDT transfers to `execution::io::MAX_BYTES` (1 MiB) and `MAX_SPANS` (1,160). On intermediate read chunks, append a 1-byte `Transfer::Read` of the first written byte as `publication` (exact `virtio/block.rs:stream_read` pattern) so 50 ms deadline expiry still calls `self.window()`. On the final completion batch, place `Received FIS` + Command Header `PRDBC` in `publication` (`publish = payload_writes_count`) before clearing `PxCI`, updating `PxTFD`/`PxIS`, and driving INTx.
- **Checks:** Unit tests for register semantics (RW1C, `IS`/`PxIS`/`TFES`, `CAP.SCLO`/`CLO`, `GHC.AE`/`PxCMD.SUD`), OVMF no-COMRESET link-up + COMRESET `DET` 1→0, `BME` gating, exact `PRDBC`, multi-chunk `copy_guest_windowless` publication/drain, async `quiesce()` non-blocking `Ok(false)` → `Ok(true)`, and `Irqs::busy` lifetime.

### Slice 3 — ATA Disk Personality
**Files:** `crates/host/src/ahci/ata.rs`

- `PxSIG = 0x0000_0101`, 512-byte sectors, backed by `disk::Image` (raw, qcow2, overlays, snapshot, readonly).
- `IDENTIFY DEVICE` (`0xEC`, PIO Setup FIS `0x5F` + D2H FIS `0x34`): LBA28/LBA48 capacity, deduplicated 20-byte serial from `image.id`, model `"natemu SATA Disk"`, DMA/FLUSH bits; set word 169 bit 0 (DSM TRIM) & word 105 **only** when `!image.read_only && image.discard`, and do **not** set `RZAT` (word 69 bit 5).
- Commands:
  - `READ/WRITE DMA [EXT]` (`0xC8`/`0x25`, `0xCA`/`0x35`) and `READ/WRITE SECTORS/MULTIPLE [EXT]` (sharing the same sector R/W helper, differing only in PIO Setup FIS `0x5F` + D2H FIS `0x34`).
  - `FLUSH CACHE [EXT]` (`0xE7`/`0xEA`) → `backend.sync(false)`.
  - `DATA SET MANAGEMENT` (`0x06`, `Features = 0x01`) → parse 512-byte blocks of 64-bit `(LBA:48, sector_count:16)` entries → 4 KiB-aligned `backend.discard(...)`.
  - `SET FEATURES` (`0xEF`), `CHECK POWER MODE` (`0xE5` → `0xFF`), `STANDBY`/`IDLE`/`SLEEP` no-ops, `EXECUTE DEVICE DIAGNOSTIC` (`0x90`).
- Writes on `readonly` images and unsupported commands → `STS = DRDY | ERR` (`0x51`), `ERR = ABRT` (`0x04`), D2H FIS + `PxIS.TFES`.
- **Checks:** Unit tests for `IDENTIFY DEVICE` (incl. `discard` bits vs `readonly`), LBA28/LBA48 DMA and PIO read/write, `FLUSH`, `DSM` TRIM descriptor parsing, readonly write refusal, and unsupported command `ABRT` + `TFES`.

### Slice 4 — ATAPI CD-ROM Personality
**Files:** `crates/host/src/ahci/atapi.rs`

- `PxSIG = 0xEB14_0101`, 2048-byte logical blocks (clamping final read at `image.capacity` and zero-padding to 2048 B).
- ATA wrapper commands:
  - `IDENTIFY PACKET DEVICE` (`0xA1`, word 0 `0x85C0`: ATAPI CD-ROM, removable, 12B CDB, DMA; serial from `image.id`; model `"natemu SATA CD-ROM"`), PIO Setup FIS + D2H FIS.
  - `DEVICE RESET` (`0x08`), `SET FEATURES` (`0xEF`), `CHECK POWER MODE` (`0xE5`), power no-ops.
  - `PACKET` (`0xA0`): DMA (`Features & 1 == 1` → D2H FIS) and PIO (`Features & 1 == 0` → PIO Setup FIS + D2H FIS); `PRDBC` = exact PRDT bytes transferred (excluding the 12/16-byte `ACMD`).
- Per-port SCSI sense state (`sense_key`, `asc`, `ascq`): `CHECK CONDITION` sets `Status = 0x51` (`DRDY | ERR`), `Error = sense_key << 4`, `Sector Count = 0x03` (`CoD | IO`), + `PxIS.TFES`.
- SCSI MMC CDBs:
  - `TEST UNIT READY` (`0x00`), `REQUEST SENSE` (`0x03`), `INQUIRY` (`0x12`, std 36 B type `0x05` `RMB=1` + VPD `0x00`/`0x80`/`0x83`), `MODE SENSE (6/10)` (`0x1A`/`0x5A`, pages `0x01`, `0x2A`, `0x3F`), `START STOP UNIT` (`0x1B`), `PREVENT ALLOW MEDIUM REMOVAL` (`0x1E`), `READ CAPACITY (10/16)` (`0x25`/`0x9E`), `READ (10/12)` (`0x28`/`0xA8`), `READ SUB-CHANNEL` (`0x42`), `READ TOC/PMA/ATIP` (`0x43`, formats `0`/`1`/`2` incl. `MSF` bit), `GET CONFIGURATION` (`0x46`, CD-ROM/DVD-ROM profile + features `0x0000`–`0x0003`, `0x001E`), `GET EVENT STATUS NOTIFICATION` (`0x4A`, Polled + Media class `0x10` → Media Present `0x02`), `READ DISC INFORMATION` (`0x51`, Complete disc/session), `READ TRACK INFORMATION` (`0x52`), `MECHANISM STATUS` (`0xBD`).
  - Unsupported CDBs → `CHECK CONDITION` + `ILLEGAL REQUEST` (`0x05`, `ASC 0x20`, `ASCQ 0x00`).
- **Checks:** Unit tests for all CDBs (incl. `MSF` TOC, short `INQUIRY`/`MODE SENSE` `PRDBC`, partial final 2048 B block clamping/zero-pad, PIO vs DMA `PACKET`, illegal CDB → `CHECK CONDITION` → `REQUEST SENSE`).

### Slice 5 — Board Wiring, Config & Docs
**Files:** `crates/host/src/linux.rs`, `crates/launch/src/config.rs`, `crates/cli/src/flags.rs`, `docs/design/devices.md`, `docs/guide/configuration.md`

- `crates/host/src/linux.rs`:
  - Add `DiskBus` (`Virtio`, `Sata`) and `DiskMedia` (`Disk`, `Cdrom`) to `DiskSpec`, with `DiskSpec::open` validating `bus`/`media` invariants and opening CD-ROM raw images via `open_cdrom`.
  - Exclude `DiskBus::Sata` from `place_lines`'s `w.disks` virtio counts; add `Kind::Ahci` (`pci: true`, `has_line: true`) placed after consoles (before `TestDev`/`MappedTestDev`/`Display`) only when `sata_count > 0` (preserving `a_kernel_boots_pci_configuration_space_is_unchanged` verbatim).
  - Deduplicate SATA `image.id` via `unique_serial` across all disks; construct `Ahci` with `irqs.clone()` and `p.intx`, register on PCI `bus`, and spawn/stop/join the `Ahci` scoped owner thread in `Prepared::run` beside `virtio`.
- `crates/launch/src/config.rs` & `crates/cli/src/flags.rs`: implement `bus`/`media`/`readonly: Option<bool>` layering, `--set disk.ID.{bus,media}`, validation, and `to_boot`.
- Update `docs/design/devices.md` (add AHCI/SATA section, remove SATA from "not built") and `docs/guide/configuration.md` (`[[disk]]` `bus` and `media` keys).
- **Checks:** `cargo test` (`unit` family) passes including `a_kernel_boots_pci_configuration_space_is_unchanged`, `--set disk.ID.media=cdrom`, shared-ISO validation, and `testkit/tests/test_layout.py`.

### Slice 6 — Self-Contained Linux & OVMF Guest Verification
**Files:** `tests/io/run_io_coverage.py`, `tests/io/family.toml`, `tests/boot/run_fw_boot.py`, `tests/boot/run_fw_install.py`, `tests/boot/family.toml`

- **Linux guest tests (`tests/io/run_io_coverage.py` + `tests/io/family.toml`):** Reuse `run_io_coverage.py` (launches declared in `family.toml` via `{launch}`, no new standalone scripts); extract `ahci`, `libahci`, `libata`, `scsi_mod`, `sd_mod`, `sr_mod`, `cdrom`, and `isofs` from `KERNEL_DEB` and build test ISOs via `hdiutil makehybrid`:
  - **SATA disk case:** partition scan (`/dev/sda`), ext4 read/write/sync, `fstrim` (DSM TRIM), qcow2 overlay, clean power-off `F_FULLFSYNC`, relaunch verify + offline `e2fsck`, zero AHCI errors/resets in `dmesg`.
  - **SATA CD-ROM case:** 2 CD-ROMs alongside a `virtio-blk` disk — `/dev/sr0` and `/dev/sr1` mount as `iso9660`, SHA-256 read verify, write refusal, clean shutdown.
- **OVMF UEFI boot tests (`tests/boot/`):** Reuse cached `ovmf-24mhz` and `debian-netinst` / Debian disk (plus `--iso-device cdrom` in `run_fw_install.py`) via cases in `tests/boot/family.toml` to verify stock OVMF discovers and boots from both a SATA CD-ROM (`SataControllerDxe` + `ScsiDiskDxe`) and a SATA disk (`AtaBusDxe`).
- **Post-framework manual Windows check:** Once Slices 1–6 pass, test a stock Windows ISO + `virtio-win.iso` + target `virtio-blk` disk ad-hoc outside the framework; any Windows discrepancy becomes a minimal unit or Linux regression test.
- **Close-out:** Run required `tools/natemu-test` tiers (`unit`, `io`, `boot`, and gate before merge) and retire this plan into `docs/retired.md` once landed.
