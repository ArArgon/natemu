# Other distributions boot: findings and the design to land

Status: design for review, December 1, 2026, branch `exp-distro-boot` (local; from `main` 4fc4cd68). The roadmap's M2
item "other 64-bit distributions, which carry 32-bit code at boot", started by experiment (owner, November 30): boot
other kernels and userlands, note what stops, fix it. These were one-off experiments, kept out of the test suite
(section 2.5): on the rented M4, through the framework's queue (cases on the experiment branch `exp-distro-boot`, then
`tools/vmlock.py`); the KVM and TCG references on the x86 box. Their numbers are experiments, not bench cases.

## 1. What ran and what stopped

**Kernels** (the `startup` slice of `tests/boot/run_boot_smoke.py` with only the kernel changed; the
Debian 13 installer initrd's busybox as init): Debian 10 (4.19), Ubuntu 20.04 (5.4), Debian 11 (5.10), Ubuntu 22.04
(5.15), Debian 12 (6.1), Ubuntu 24.04 (6.8), Ubuntu 26.04 (7.0), Fedora 45 (7.2), Alpine 3.24 (6.18). Each boots at 2, 4
and 8 vCPUs, with natemu's ACPI wakeup mailbox and without it (INIT/SIPI through Linux's 16-bit trampoline, run by the
boot interpreter), takes every AP offline and online again, and powers off.

- Without the mailbox every kernel passed from the start, as under KVM and TCG on the x86 box (one-off script, an
  experiment: same initrd and script, `-smp 2` and `4`).
- With the mailbox, 6.0 to 6.10 (Debian 12, Ubuntu 24.04) hung re-onlining a CPU in `acpi_wakeup_cpu`. Linux 6.0 added
  the mailbox for TDX guests; until 6.10 only TDX (`CC_ATTR_HOTPLUG_DISABLED`) kept a CPU from going offline, and 6.11
  ("cpu/hotplug, x86/acpi: Disable CPU offlining for ACPI MADT wakeup") made the guard the mailbox's. A non-TDX machine
  with a mailbox, which natemu is, existed nowhere before. 6.11 and later refuse offlining; 5.19 and earlier ignore the
  mailbox and use INIT/SIPI, which natemu's mailbox-waiting APs take correctly.
- Run `20261130-220921-bb7b` (bfc33aa1): with section 2.2's mailbox, all nine pass at 2, 4 and 8 vCPUs with and without
  the mailbox (74 passed).

**Userlands**: Ubuntu 20.04, 22.04, 24.04 and 26.04 cloud images with their own kernel and
initrd, root on a virtio disk, systemd running one command from the kernel command line (`systemd.run`: OS, kernel,
CPUs, init, root filesystem, failed units on serial) and powering off. 20.04, 24.04 and 26.04 passed at 2 and 4 vCPUs.
22.04 at 2 vCPUs stalled in about half its boots, in its initrd, while udev loaded modules:

| 22.04 at 2 vCPUs | passed |
|---|---|
| entropy device on, any transport, with or without PS/2 | 14 / 22 |
| entropy device off (PCI disk) | 6 / 6 |
| every Ubuntu userland, entropy off, disk on PCI and MMIO, network on, 2 and 4 vCPUs (run `20261130-231315-6207`) | 48 / 48 |
| kernel and initrd only, entropy device on PCI, no disk, program driver (run `20261130-232800-0e2a`) | 6 / 10 |

The program driver's report (section 2.4) showed the stalled guest idle and alive: vCPUs halted with nothing in the IRR
or ISR and timers re-armed to within milliseconds of the end. The cause is in natemu: `Virtio::notify` drops a queue
notification before DRIVER_OK, and nothing looks at the queues when DRIVER_OK is set. Linux's virtio-rng before 5.19
(228432551bd8, "virtio-rng: make device ready before making request", syzbot's "task hung in add_early_randomness")
asks for entropy before DRIVER_OK and waits killably, which the hung-task detector does not report. QEMU's virtio-rng
processes the queue on the status change. With section 2.1, run `20261130-234802-b58f` (c8829fb3): the no-disk
reproducer 10 of 10 (it stalled 5 of 10 before).

## 1b. Alpine and Fedora userlands, packages installed in the guest

Alpine 3.24's netboot kernel and initramfs to its own userland (OpenRC, musl) at 4 vCPUs, 4 GiB, network on; in the
guest, `apk add`, then Alpine 3.24's x86 minirootfs in a chroot (every program 32-bit) and Fedora 45's container rootfs
in a chroot with dnf (one-off script under `tools/vmlock.py`, rented M4, December 1, natemu at the experiment branch):

| | Alpine 64-bit | Alpine 32-bit | Fedora 45 64-bit | Fedora 45 `-m32` |
|---|---|---|---|---|
| packages (apk / dnf) | ok | ok | ok (dnf 263 s) | ok |
| C, 4 threads, libm | ok | ok (`ELF 32-bit ... i386`) | ok | link failed: the script left out `libatomic.i686` |
| Python (sqlite, hashlib, zlib, OpenSSL) | ok | ok (32-bit pointers) | ok (OpenSSL 4.0.3) | not run |
| Lua 5.4.7 built, workload | ok | ok | ok | as C |
| `git clone`, `fsck`, `gc` | ok | not run | not run | not run |
| CPython's json, hashlib, sqlite3, zlib, struct, threading, math, decimal, re, pickle tests | 3,190 run, pass | **5 failures in 1 of 10 files** | 3,319 run, pass | not run |

The 32-bit failures do not happen natively: the same Alpine 3.24 i386 userland's tests pass under Docker on the x86 box
(3,190 run, 75 skipped, as on natemu), and accurate mode does not change them. They are `test_math`'s `testCos`,
`testLdexp_denormal`, `testLog2`, `test_mtestfile` and `test_testfile`, from the accepted `x87-doubles` deviation
(`docs/floating-point.md`, now with musl's case): musl's i386 libm assumes the x87's 64-bit precision in its argument
reduction, so `cos(-8.79645943005142)` is −5.449. The listed glibc case (`tests/correctness` `py-test_math-files`) loses
ulps; musl's gives wrong values. The 80-bit x87 mode the x87 session plans is the fix; no case was added here.

## 2. What lands

### 2.1 virtio: look at the queues when the driver goes live

`Virtio::write_status`, the one status write of every device on both transports (PCI's common `device_status` maps to
the MMIO STATUS register), calls `went_live` when DRIVER_OK is set on a device that has neither failed nor asked for a
reset: a hosted model starts (as before), and for the entropy device `live_scan` is set and its owner rung. The owner
(`next_work`), which reads the ring, then offers the ready queue to admission once: a ring that holds work is served,
an empty one is found empty. The register write marks nothing pending and holds no busy count, and a device reset
clears `live_scan`. Only the entropy device looks, as QEMU's virtio-rng does on this status change
(`virtio_rng_set_status`); the network device, the models and the block device stay notification-driven, as QEMU's
are. Two versions came first: `notify` for every queue in the status write (five virtio unit tests caught it: right
after DRIVER_OK nothing may be pending), then the owner's look for every device (`tests/io` `virtio-net`'s
`malformed` case caught it: a ring the driver filled before DRIVER_OK must wait for its first kick). The virtio spec
(1.2 3.1.1) forbids the device to use buffers before DRIVER_OK, not to look after it.

### 2.2 The ACPI wakeup mailbox, re-armable

- **Version 1** (ACPI 6.6, 24 bytes): the MADT's wakeup structure gains a ResetVector, `AP_RESET` = 0x801000 in the NVS
  boot scratch, which holds the stub `CLI; HLT; JMP back to the HLT`. Linux 6.11 and later then allow offlining: a dying
  CPU switches to an identity map and jumps there (and so does every AP at shutdown, `acpi_mp_stop_this_cpu`), and the
  BSP sends a Test command (2) before declaring it dead. 6.0 to 6.10 read only version 0's fields (the entry's length is
  checked as at least the old size); earlier kernels ignore the entry.
- **Re-arming:** an AP the mailbox woke keeps watching it while it halts with IF = 0 in translated code (where 6.0-6.10's
  `hlt_play_dead` and the version-1 stub park it). In `events::park`, after the event check, it marks the mailbox page
  and reads it, as `wait_mailbox` does: a Test for its APIC ID is acknowledged (then mark and read again: the
  acknowledgement's store drops the mark); a Wakeup for it ends the park, and after the park's own clean-up `rewake`
  takes INIT's reset (`startup::reset`: architectural state, local APIC, every shadow and link), the firmware wake state
  (long mode, CR3 the loader's identity map, the APs' GDT, CS 0x10 and data 0x18, IF = 0, no IDT, RIP the vector), the
  trap test at the next boundary (`debug::INTERPRET`), then the acknowledgement. An NMI, INIT or interrupt still ends the
  HLT as before (they are looked at first); the host's end rule and the `halted` report are unchanged.
- **Beyond the spec:** version 0 wakes a CPU once (ACPI 6.5 5.2.12.19). A second Wakeup for a CPU halted with IF = 0 is
  something no spec-following OS sends; natemu takes it, as firmware that takes an offline CPU back would. A deviation
  entry records it.

**Decided after the review** ([distro-boot-review.md](distro-boot-review.md), December 1; built):

- The re-arm state is a record of its own, `exec::Wake` in the page after the FEX frame (`WAKE_OFFSET`), written by the
  host for every AP the mailbox starts (the Linux loader and the program driver's `mailbox` sections alike): the
  mailbox's address and the AP's first wake state, which a re-wake copies whole (the host's per-run FP fields kept).
  `State` is `main`'s again (review B1, N3; proposals 1 and 2).
- The rule is any AP halted with IF = 0 in translated code, however it was started (review B2: a kexec from an
  INIT/SIPI kernel into a mailbox kernel works too).
- `park` only detects: a Test is acknowledged there; a Wakeup is noted (`Wake::vector`) with `debug::INTERPRET`, and the
  next boundary's trap test takes it (`events::rewake_due`, before the interpreter's look): an INIT pending first wins,
  else INIT's reset, the first wake state at the vector, a global flush, the acknowledgement (review A1, N4).
- Acknowledgements are a compare-and-swap of the mailbox's head word (review N1); a halted AP reads the mailbox once
  more after the host's end request before ending (N2); `wait_mailbox` acknowledges a Test too (N6). `mailbox::TEST`.
- Accepted: an NMI to an AP parked in the version-1 stub is delivered through the OS's IDT (N5; Linux sends none there
  outside a crash); the BSP has no re-arm (N7; Linux never offlines it).
- `tools/models/mailbox_model.py` is version 1 with the re-arm rule (`run(..., parks)`); X4's `ignored` script's
  command 2 is now a Test (acknowledged, the AP keeps waiting); a new X4 unit `rearm` parks AP 1 and re-wakes it, with
  AP 2 as the negative control.

**The prototype's open points before the review** (kept for the record):

1. The re-arm state (`rearm`, `rearm_cr3`, `rearm_gdt`, `rearms`: 32 bytes) sits in `State`, which the resident copies at
   every entry. Move it to a record of its own in the state page beside the MSRs and the LAPIC (written by the host,
   read only on this path), or keep only `rearm` in `State` and derive CR3 and the GDT from the loader's constants
   (`PAGE_TABLES`, `AP_GDT`), which `natemu_abi` would then own.
2. The wake state's selectors and descriptors are written out in `rewake`; take them from the same place the loader's
   `ap_wake` does (one definition in `natemu_abi`).
3. Name the Test command (`mailbox::TEST`) beside `WAKEUP`.
4. `tools/models/mailbox_model.py` and its X4 tests say "a second wakeup for a woken AP is ignored". They gain: ignored
   unless the AP is halted with IF = 0 after its first wakeup; Test acknowledged only then; a Wakeup or Test for another
   APIC ID ignored. New cases (K1-style, `tests/system`): re-wake of a parked AP, Test, NMI and INIT during the re-armed
   wait, and negative controls (a second Wakeup to a running AP and to one halted with IF = 1 stays ignored).

### 2.3 `machine.mailbox`

A `[machine]` key (and `--set machine.mailbox=...`), default `true` (owner, December 1: the mailbox stays on), `false`
for INIT/SIPI as on a PC. With section 2.2 every kernel from 4.19 to 7.2 boots and offlines CPUs either way; UEFI (M3)
and Windows (M4) start CPUs with INIT/SIPI.

### 2.4 The program driver's report

`boot-linux`'s per-vCPU report gains `apic`: IRR, ISR, TPR, SVR, the LVT timer, initial count, deadline, spent, fired,
the event record's pending, halted and posts words, and the host's clock at the end. It costs nothing at run time and
told the stall apart from a lost interrupt here. Keep.

### 2.5 The tests

The distributions' kernels and userlands were one-off experiments (owner, December 1: not in the suite; a failure there
becomes a minimal reproducer, not the userland). What stays:

- **virtio** (`crates/host/src/virtio/mod.rs`, unit): `an_entropy_request_queued_before_driver_ok_is_admitted_once_it_is_set`,
  the virtio-rng order in a few register writes: an early notification ignored, DRIVER_OK marking nothing pending, the
  owner admitting the queue, the network device unchanged.
- **The mailbox** (`tests/system` `x4`): the unit `rearm` (an AP parks with IF = 0, a Test is acknowledged, a second
  Wakeup restarts it in its first wake state; the negative control's second Wakeup stays unacknowledged), the
  `ignored` script's command 2 as a Test, and `mailbox_model` at version 1 with the re-arm rule.
- **`boot-startup`** (Debian 13's 6.12): with the version-1 mailbox it now offlines and onlines every AP, as Linux 6.11+
  do through the reset vector; the judge expects that.
- The table digests are re-pinned; on a mismatch they print what they got (the launch plans their table digests only,
  short enough for the framework's kept tail of a message).

The experiments' scripts and inputs stay outside the repository; their results are section 1 and 1b.

## 3. Not in this change

- Debian's and Fedora's userlands on their own kernels (Fedora's and Alpine's userlands ran in a chroot or from
  netboot, section 1b; Debian 13's userland is the io5 and desktop images').
- Installers: M3's firmware boot.
- An interactive serial shell on every kernel (the existing `stdin` case, Debian's kernel only).
- The kernel's 32-bit boot entry (no loader natemu runs uses it).

## 4. Tests before landing

A subset at the tip (owner: a small fix runs a subset): the Rust unit suite (virtio, the pins, the config key),
`mailbox_model`'s tests, `tests/io` `virtio-lifecycle`, `io-coverage`, `io-coverage-pci`, `net-linux`, `net-linux-pci`,
`virtio-net`, `tests/system` `x4`, `tests/boot` `boot-startup`; each new check shown to fail on a build without its fix.
The gate before `main`.

## 5. Review

- [x] A different model's review of this page ([distro-boot-review.md](distro-boot-review.md)); its blocking points built.
- [x] The owner: `machine.mailbox` stays on by default (December 1).
- Landing: left aside on `distro-boot` (owner, December 1); its subset passed at the tip (section 4).
