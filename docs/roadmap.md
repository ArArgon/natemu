# natemu roadmap

**Performance and desktop experience come first.** Run unmodified x86-64 Linux and Windows
on Apple Silicon. A user should be able to boot, open a browser and editor, start a build
and keep working comfortably while it runs. Support 32-bit and 64-bit applications inside
a 64-bit OS. Fix bottlenecks in the [emulated machine](design/decisions.md#scope-and-principles)
so all guests benefit.

## Reading the roadmap

Desktop usability (MU) and Windows (M4) overlap. Linux provides repeatable performance
tests. Windows exercises the same engine with different desktop and application workloads.

| Priority | Meaning |
| --- | --- |
| **P1** | Required to close the relevant milestone. |
| **P2** | A prerequisite for a named later feature. Due before that feature needs it. |
| **P3** | Optional or deferred. A workload or new dependency can bring it forward. |

A † marks a proposed priority. **Built** and **Partial** describe implementation.
**Open** marks missing work. **Investigate** means the cause or payoff is unsettled.

## Performance across a whole session

**Goal.** Cut time to first use, keep the desktop responsive under load and raise sustained
throughput within a bounded memory budget. The [desktop aspiration](design/decisions.md#benchmarks)
is over a third of native speed or five times QEMU on comparable workloads.

| Feature or fix | Priority | Status | Delivered or still needed |
| --- | --- | --- | --- |
| [64-bit tiered translation](design/translation.md#el1-tier-0-template-compiler) | P1 | Built | Tier 0 and hot-page promotion are on by default. Single-page multiblock regions support loops and precise recovery. |
| [Reuse across ASLR layouts](design/translation.md#hot-page-variant-c-multiblock-promotion) | P1† | Built | The Linux desktop fix shares eligible 64-bit blocks and regions across randomized load addresses. The mechanism applies to any guest. |
| [32-bit code reuse](design/translation.md#32-bit-code) | P1† | Built | Multiple processes share position-independent 32-bit user code. |
| [Persistent compile cache](design/translation.md#answers-reuse-and-the-persistent-cache) | P3 | Built | Eligible 32-bit and 64-bit host compiler results persist across boots. Tier 0 starts fresh. |
| [Selective code reclamation](work/code-cache-lifecycle.md) | P1† | Open | Keep useful translations when the store fills. Measure pauses and relaunch time under browser activity at a fixed memory budget. |
| Translation memory limits | P1† | Partial | Individual caches have caps. Bound total host memory, including metadata and per-vCPU state, and measure how much returns to the host. |
| [Address-space switching](design/memory.md#pcid-and-invpcid-on-arm-asids) | P1† | Partial | Slots work with and without PCID. Reduce non-global dispatcher and shadow refills together, including after idle. Verify remaps and permission changes. |
| 32-bit Tier 0 | P1† | Open | Prototype fast first-pass translation for 32-bit apps. Compare time to the first usable window or prompt and check warm execution. |
| Resident `LDMXCSR` handling | P1† | Partial | Handle common mode changes from translated code without a host trip. The current fast path covers eligible system blocks. |
| 32-bit hot-page promotion | P3† | Open | Extend sampling and region compilation to 32-bit code. Evaluate independently of Tier 0. |
| SSE/AVX lowering | P3† | Partial | Regions cache upper vector halves, aligned 128-bit moves use direct `ldr`/`str q`, `SSE_PE_SET` skips `FPCR`/`FPSR` on `VROUND*`/`VRCP*`/`VRSQRT*` (including zero-lane screening), and M3/M4 use 12-bit `FEAT_RPRES` `frecpe`/`frsqrte`. Next: trim cross-block legacy-SSE scalar-insert moves. |
| HVF live feature probes (`FEAT_ECV`, `FEAT_RPRES`) | P3† | Built | Boot-time live HVF probes verify `cntvctss_el0` at EL1/EL0 (M2/M3/M4) and 12-bit `FEAT_RPRES` under `FPCR.AH=1` (M3/M4, gated on `FEAT_AFP`), enabling `+FEAT_ECV` and `+FEAT_RPRES` despite masked ID bits. |
| Idle wakeups | P3† | Investigate | Measure host CPU use with a quiet guest and viewer. Reduce polling without increasing input latency. |
| Background compiler workers | P3† | Open | Revisit if avoiding synchronous compilation stalls outweighs contention with guest threads. |
| Cross-page regions | P3† | Open | Extend regions where profiles show useful work lost at page boundaries (e.g. AVX-high reloads and unlinked cross-page loops). |
| Multi-VA ASLR dispatch & DL1 associativity | P3† | Open | Reduce guard-stub / lookup churn and 2-way DL1 conflicts in multi-process workloads such as `MC Clang`, plus stack-base `split_check` elision on fixed-offset `RSP`/`RBP` accesses. |
| Profile-guided optimization | P3 | Open | Evaluate whether execution profiles improve hot code beyond today's sampling for promotion. |
| Indirect branches and inline return cache | P3† | Investigate | **Lowest priority / deferred (assess separately after the clean wins above land and fresh readings are taken).** Prior return-prediction attempts regressed or added high risk ([decisions](design/decisions.md)); only revisit if post-win profiles still show `RET` dispatch dominating. |

**Performance checkpoint for MU.** Compare [KDE startup, app launches and Speedometer](dev/benchmarks.md#web-browsing)
against the baseline on the same M4 Mac. Show gains beyond noise. Check warm workloads
and runs with Tier 0 disabled for regressions. Track throughput as vCPU count rises. Use existing
public suites and same-machine QEMU controls for milestone comparisons. Judge the boot
interpreter on correctness. Use the [proposed CR3 test](work/windows-performance.md#how-to-test-retention),
[Linux handoffs](dev/microbenchmarks.md#context-switches) and `hackbench` for diagnosis.

## Desktop usability (MU)

**Goal.** Set up a VM, work across Mac and guest applications and resume after reboot
without repeating setup. Verify input, display and audio together during browsing and builds.

| Feature or fix | Priority | Status | Delivered or still needed |
| --- | --- | --- | --- |
| [Workspace and VM configuration](../README.md#setup-and-first-boot) | P1† | Built | Build, sign and update natemu, launch from per-VM TOML and open the viewer for a configured display and control socket. |
| [Guided desktop setup](../tools/setup_vm.py) | P1† | Built | A window creates and changes VMs with every setting; CLI and templates offer virtio-gpu, Bochs or headless display, optional viewer/control socket, virtio tablet, HD Audio, storage bus (`virtio`/`mmio`/`sata`) and `qcow2`/`raw` disks. |
| [Mac viewer](guide/viewer.md) and basic display | P1 | Built | Bochs firmware and desktop display, window, zoom, input capture and audio playback. |
| [Control API](guide/control-api.md) | P2† | Built | The viewer depends on this socket for display access and input. It also supports VM status, screenshots and shutdown. |
| [Resizable 2D display](design/devices.md#display-display) | P3 | Built | Virtio-gpu supports guest resize, cursor images and 4K with suitable guest drivers. |
| Keyboard and pointer | P1 | Partial | PS/2, absolute tablet and native cursor path exist. Fix Caps Lock and verify focus, capture, scaling and pointer latency with live guests. |
| [Audio playback](guide/configuration.md#sound) | P1† | Built | HD Audio stereo output through the viewer. Check for dropouts under load. |
| Host–guest clipboard | P1 | Open | Add a guest helper and per-VM controls. Copy multiline Unicode text both ways and stop transfers when disabled. |
| Partial redraws | P3† | Partial | The viewer copies changed rectangles but scales the whole picture. Measure the benefit of scaling only changed areas. |
| Shared folders | P3 | Open | Share selected directories read-only or read/write. Respect access boundaries, propagate file changes and restore shares after reboot. |
| 64-bit PCI memory window | P2 | Built | Places large device memory ranges above RAM. |
| [Host-visible GPU memory](design/memory.md#live-device-memory) | P2† | Partial | Mac memory can be mapped and unmapped in a window of up to 8 GiB while the VM runs, and virtio-gpu's 3D uses that window. Still needed: the instructions that stop the VM on device memory. |
| [Accelerated graphics](guide/graphics.md) | P3† | Partial | Linux guests draw on the Mac's GPU with `display.acceleration.venus`, and Direct3D programs in Windows 10 with `display.acceleration.neptune` (both off by default). `tools/workspace build` makes the driver for Windows. Still needed: [the next steps for Windows](#3d-in-windows-and-older-windows), games (none tried), an automatic test of Direct3D, frame pacing, Chromium's WebGPU. |
| Hardware video decoding in Linux guests | P3† | Open | After Direct3D in Windows guests: offer the Mac's decoder to the guest through virtio-media, whose Linux driver was not yet in the mainline kernel in December 2026. It mostly saves power: 1080p already plays without it. |
| Zero-copy presentation | P3† | Open | Present a shared display surface without copying pixels through the viewer. |
| Native Mac VM management | P3† | Partial | Add a VM manager and lifecycle menus. Package and sign the app bundle. The command-line emulator is already signed. |

**MU is complete when** the Linux desktop passes the performance checkpoint and the
required workflows work together, including clipboard exchange under load. Record which
P2 and P3 features shipped and explicitly defer the rest.

## Windows 10 and 11 (M4)

**Goal.** Install from stock media, reboot to the desktop, get online and run everyday
32-bit and 64-bit applications on multiple vCPUs. Record install and boot times for each OS.

| Feature or fix | Priority | Status | Delivered or still needed |
| --- | --- | --- | --- |
| [Installer and storage devices](design/boot.md#what-boots) | P1 | Built | AHCI SATA disk and ATAPI CD-ROMs expose the system disk, installation media and driver ISO to Windows Setup. |
| [Installer setup options](../tools/setup_lib.py) | P1† | Built | Wizard, CLI (`vm iso`, `vm disk`) and templates expose SATA/virtio disks, `qcow2`/`raw` formats, CD-ROM media and a second driver ISO; for Windows, SATA, the driver discs and Direct3D by default. |
| CPU and multiprocessor startup | P1 | Partial | PREFETCHW, MCE/MCA, required MSRs and INIT/SIPI support Windows 10. Verify the Windows 11 CPU requirements. |
| [PAT and MTRRs](../tests/system/run_m2.py) | P1 | Built | Guest page and physical range settings determine effective memory types. |
| [Timers and interrupts](design/interrupts-smp.md) | P1 | Built | APIC, RTC, ACPI PM timer and Hyper-V synthetic timers, interrupts and remote TLB flushes. |
| Windows 10 installation | P1 | Partial | A clean install of Enterprise LTSC 2021 from its disc, through the drivers to Direct3D 11, worked once; [the steps](guide/uefi-and-installers.md#windows). Record install and boot times with a repeatable case. |
| Windows 11 installation | P1 | Open | Establish the stock-media path and document TPM and Secure Boot checks, installation options and limitations. |
| Signed virtio-win drivers | P1 | Partial | On both versions, check SATA and virtio storage, load drivers from a second ISO and verify networking, resize and tablet input after removing it. |
| 32-bit and 64-bit application execution | P1 | Partial | [Both run on Windows 10](work/windows-performance.md#application-startup). Verify both on Windows 11 with networking, audio and input active. |
| [x64 PowerShell relaunch](work/windows-performance.md#application-startup) | P3† | Investigate | Tier 0 work varies on the second process. Distinguish new code, conversion to shared code and lost reuse. Measure file waits separately. |
| [Uneven frame delivery](work/windows-performance.md#frame-pacing-and-display-work) | P3† | Investigate | A temporary timer request helped one drag trial. Measure guest frame gaps, pointer motion and input-to-display delay separately. |
| [Multicore scaling](work/windows-performance.md#cinebench-202616) | P3 | Investigate | Separate synchronization, interrupt and exit costs from generated code. Floating-point mode changes cost time in preparation. The rendering gap remains unexplained. |
| HPET | P3 | Open | Add a high-precision event timer if a guest needs one. |

Use Windows at checkpoints. Preparing the image is expensive and background activity
makes individual timings noisy.

### 3D in Windows, and older Windows

Next: Venera, another way to draw Direct3D on the Mac's GPU. It cannot be chosen yet.

Paused until UTM's direction is clearer (owner, December 27, 2026): the newer renderer, which brings the missing
[safety fixes](design/devices.md#display-display). It exists only on UTM's development branch, made for
UTM's new Windows driver, and changes the format the two speak, so installed drivers would break. Take it up again when
UTM releases it. A port is saved on the branches `natemu-neptune-next` (virglrenderer fork) and `neptune-next` (Mesa
fork): it builds and passes the Linux 3D tests, and was never run in Windows.

Later:

- Direct3D 9 speed: find out why it is [slow with D3DMetal](design/windows-3d-driver.md#direct3d-9). Committed for a later
  batch of work.
- Windows 7: Direct3D 9, full screen, and a window picture that only the user's own programs can read ([now](design/windows-3d-driver.md#windows-7)).
- 3D in Windows Vista. Its desktop runs without 3D; with the Windows 7 driver the package goes in, but no picture
  appears (tried once, December 27, 2026).
- Windows 11, which is not taken up for now because it needs a TPM ([Windows 10 and 11](#windows-10-and-11-m4)).
- A ready-made driver, so that nobody has to build it. A direction to consider: UTM's signed driver.
- For Windows 10 and newer, the driver UTM is moving to
  ([virtio-drivers-windows-rs](https://github.com/utmapp/virtio-drivers-windows-rs), which also brings Vulkan programs):
  try it against ours once it has settled; in December 2026 it still changed daily. It is AGPL, so it stays a separate
  program built from its own source, with no code taken into natemu. Windows 7 cannot run it.

## Platform coverage and reliability

**Goal.** Keep existing guests correct as the engine changes and extend hardware coverage
where it enables a real workload. The optional items below carry forward from M1–M4.

| Feature or fix | Priority | Status | Delivered or still needed |
| --- | --- | --- | --- |
| [Device writes to translated pages](design/devices.md#open-items) | P1† | Open | Close the race that can publish a device write before stale code has stopped executing. Check this during MU code store work. |
| Persistent firmware variables | P3† | Partial | UEFI boot entries survive restart. Resolve the [stale variable restore](design/boot.md#open-items) from a previously booted disk. |
| [Differential tests](dev/testing.md) | P3 | Partial | Expand real-x86 comparisons, recheck assumptions inherited from QEMU and resolve [intermittent failures](work/test-migration-findings.md). |
| [x87 integer copies](../tests/smp/compat_limits.py#L1160) | P3† | Built | Recognized `FILD`/`FISTP` pairs preserve the 64-bit integer, including on a store retry. |
| [80-bit x87](design/floating-point.md) | P3 | Open | Both floating-point modes use doubles for x87 arithmetic. Extended precision would address the i386 musl math gap. |
| Legacy 32-bit segments | P3† | Open | Support non-flat default segments when an application requires them. |
| Disk snapshots | P3 | Built | Persistent qcow2 overlays and [throwaway snapshot disks](guide/configuration.md#limits) work. |
| VHD/VHDX and NVMe | P3 | Open | Read and write Windows disk formats and offer an NVMe controller. SATA already serves the installer. |
| VM save and restore | P3 | Open | Preserve CPU, RAM and device state alongside disks. Lowest priority. |
| Virtio networking | P3 | Partial | One NIC, IPv4 NAT, forwarding and checksum offload work. Add multiple NICs and IPv6. Investigate wake latency and further offloads. |
| vmnet backend | P3 | Open | Add alongside libslirp if workloads need bridging or higher throughput. |
| USB devices and forwarding | P3 | Open | Emulate a controller and keyboard/mouse devices. For physical forwarding, compare that route with USB/IP using one device. |
| PCI expansion | P3† | Partial | Multiple functions and BARs, MSI-X and shared INTx work. Revisit option ROMs, per-pin routing, plain MSI, bridges and PCIe configuration as needed. |
| Automated builds | P3† | Open | Establish a build service and verify which VM tests can run on its Mac workers. |
| Software TPM | P3† | Open | Outside M4. Revisit if Windows 11 workloads require it. |
| [Windows 7 boot](design/boot.md#the-old-video-bios-call-bootuefi-legacy_video) | P3† | Partial | An installed 64-bit Windows 7 starts through UEFI with an unchanged disk and two settings, which `tools/workspace` writes. Setup of the original Windows 7 SP1 disc reaches its first screen, and a full installation through the VM window worked once, without issues. Direct3D 11 works with [the driver disc](design/windows-3d-driver.md#windows-7). Vista SP2 runs its desktop without 3D. Legacy BIOS emulation stays out of scope. |

**Hardware coverage runs in parallel.** Verify the CPU feature floor and guest behavior
for each [supported Mac generation](../README.md#requirements). M1 verification remains open.
Keep [known deviations](design/decisions.md#accepted-deviations-from-x86) explicit.

## Completed milestones

| Milestone | Delivered features | Completion evidence |
| --- | --- | --- |
| **M1 · Linux platform** | Multiprocessor Linux, CPU feature detection, fast and accurate floating point, TOML device lists, raw and qcow2 disks, backing files, discard and read-only media. | Debian 13 boots from both formats. The [test framework](dev/testing.md) owns input preparation, queues, tiers and result retention. |
| **M2 · 32-bit programs** | [32-bit user code](design/translation.md#32-bit-code), mixed-mode transfers, thread-local storage, syscalls and signals. The [boot interpreter](design/interpreter.md) covers firmware and CPU startup. | Debian i386 [builds CPython](dev/benchmarks.md#cpython-313-build-64-bit-and-i386-chroot). Kernels from Debian, Ubuntu, Fedora and Alpine have booted. |
| **M3 · UEFI** | Stock OVMF, ACPI and SMBIOS tables, persistent variables, guest reset, graphical firmware and PS/2 input. | [Debian and Fedora](design/boot.md#what-boots) install from ISO and boot from disk. Windows PE and Windows Setup also boot. |
