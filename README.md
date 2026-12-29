<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/natemu-stack-dark.webp">
  <img src="docs/images/natemu-stack-light.webp" alt="natemu — x86-64 emulation on Apple Silicon. Minecraft on Linux, 3DMark, Windows 7 and Cinebench." width="100%">
</picture>

**natemu** is a fast, experimental full-system x86-64 emulator for Apple Silicon.
Run unmodified Linux and Windows on your Mac, with optional GPU acceleration.

## [Set up natemu →](docs/guide/setup.md)

Requires macOS 15+. We recommend **M3 or newer with macOS 26+**.

[Create or edit a VM](docs/guide/vms.md) · [Compatibility](#compatibility) ·
[Performance](#performance) · [How it works](#how-it-works)

## Where natemu fits

**Keep the x86 operating system, too.** [Prism](https://learn.microsoft.com/en-us/windows/arm/apps-on-arm-x86-emulation)
can run an x86 app on Windows 11 for Arm. It can’t boot the Windows 7 disk that app came from.

natemu boots x86-64 Windows and Linux on Apple Silicon, with multiple virtual CPUs and
optional GPU acceleration. On our [16-workload suite](#performance), natemu was **6.2× as fast as QEMU TCG**
(geometric mean, M4).

![QEMU TCG emulates many CPU architectures. natemu focuses on x86-64 kernels and apps. Prism, Rosetta, FEX and Box64 translate apps on an existing Arm OS. An Arm VM alone boots an Arm kernel.](docs/images/natemu-scope.svg)

Other ways to boot an x86 guest include [UTM with QEMU](https://github.com/utmapp/UTM),
[Parallels’ x86 preview](https://kb.parallels.com/en/130217) and, for Linux,
[Lima’s experimental Hybrid Hypervisor](https://github.com/lima-vm/lima-hybrid-hypervisor).

## Compatibility

| x86-64 guest | Start from | GPU acceleration |
| --- | --- | --- |
| [Linux](docs/guide/uefi-and-installers.md#debian-and-fedora) · Debian 13, Fedora 45 | ISO or disk | [Vulkan and OpenGL](docs/guide/graphics.md) |
| [Windows 10](docs/guide/uefi-and-installers.md#windows-10) | ISO or disk | [Direct3D 10–11 (DXMT), or 9–12 (D3DMetal or Venera)](docs/guide/windows-3d.md#choosing-and-building) |
| [Windows 7 SP1](docs/guide/uefi-and-installers.md#windows-7) | ISO or disk | [Direct3D 10–11 and Aero](docs/guide/windows-3d.md#windows-7) |
| [Windows Vista](docs/guide/uefi-and-installers.md#windows-vista) | ISO or disk | None |

32-bit apps run inside 64-bit guests. Windows 11 is untested.

Windows 3D backends currently target macOS 26+. **Enable Direct3D only for trusted guests and apps.**
[Known renderer vulnerabilities](docs/guide/windows-3d.md) put files on your Mac at risk.

## Performance

We ran Debian 13 under both emulators on the same M4 Mac. With one virtual CPU, speedups
ranged from **1.2× to 42×** across [our 16 workloads](docs/dev/benchmarks.md#64-bit-programs).

| Benchmark · 4 virtual CPUs | natemu | QEMU TCG | Speedup |
| --- | ---: | ---: | ---: |
| [Geekbench 7.1.2](docs/dev/benchmarks.md#geekbench-712) · single-core | 1,586 | 126 | **12.6×** |
| Geekbench 7.1.2 · multi-core | 4,467 | 383 | **11.7×** |
| [Speedometer 3.1](docs/dev/benchmarks.md#speedometer-31) · Firefox ESR | 5.04 | 1.43 | **3.5×** |
| Speedometer 3.1 · Chromium | 5.90 | — | — |

[Results and methodology](docs/dev/benchmarks.md)

Separate Geekbench 7 runs (single-core / multi-core)

- [M2 Max · 8 virtual CPUs · 1,107 / 6,218](https://browser.geekbench.com/v7/cpu/1193897)
- [M4 · 4 virtual CPUs · 1,594 / 4,290](https://browser.geekbench.com/v7/cpu/1170760)

## How it works

Like QEMU TCG, natemu translates x86 instructions into ARM64 code. It uses Apple's
Hypervisor.framework to run that code in an Arm virtual machine (VM) with access to
privileged CPU features.

![QEMU TCG runs translated code in a user process. natemu uses an Arm VM for address translation, memory ordering and device traps.](docs/images/natemu-comparison.svg)

**Hardware-assisted emulation.** With [shadow paging](docs/design/memory.md#shadow-paging),
natemu mirrors x86 memory mappings in Arm page tables.
The CPU translates addresses and enforces permissions. Arm address space identifiers (ASIDs)
keep cached mappings distinct across guest processes, avoiding unnecessary flushes.
Apple's Total Store Ordering (TSO) mode preserves x86 memory ordering.

**Tiered compilation.** A baseline compiler inside the VM translates common instructions on first use.
The host compiler handles complex instructions and optimizes frequently executed code.
It compiles eligible control-flow graphs (CFGs), including loops, as a unit.

**Efficient ARM64 code.** Thanks to [FEX](https://github.com/FEX-Emu/FEX), natemu can use native
Arm instructions for x86 vector math, arithmetic flags and atomic operations. For example, an x86
memory swap (`XCHG`) can become a single Arm instruction (`SWPAL`).

**Shared code cache.** Virtual CPUs reuse the same translations. natemu links compiled blocks
with direct Arm branches so execution can skip the dispatcher. A disk cache saves translations
of application code for later boots.

### Inside the VM

The translated x86 kernel and applications run at Arm's unprivileged level (EL0).
A privileged runtime (EL1) handles exceptions, system calls and interrupt delivery
without returning to the macOS host process for each event.

![Inside macOS, the EL1 runtime works with the host compiler and virtual devices. The viewer and 3D renderer run in separate processes.](docs/images/natemu-architecture.svg)

- **Memory-mapped I/O (MMIO).** Guests access mapped graphics buffers directly. The runtime
  handles some device registers locally and forwards others to the host.
- **Hyper-V enlightenments.** Guests can use these optional interfaces to set timers and send
  interrupts between virtual CPUs. The Windows 7 template disables them.

[Architecture](docs/design/overview.md) · [Translation](docs/design/translation.md) ·
[Memory](docs/design/memory.md) · [Interrupts](docs/design/interrupts-smp.md) · [Devices](docs/design/devices.md)

## Documentation

[VM settings](docs/guide/configuration.md) · [Running a VM](docs/guide/running.md) ·
[Testing](docs/dev/testing.md#requirements) · [Roadmap](docs/roadmap.md) · [All documentation](docs/README.md)

## Acknowledgments

- **Emulation.** [CAPTIVE](https://tom-spink.com/publications/2016-hwaccel-xarch-virt/) explored hardware-assisted cross-architecture emulation.
  [FEX](https://github.com/FEX-Emu/FEX) powers the optimizing compiler. [iced-x86](https://github.com/icedland/iced) decodes x86 instructions.
- **Devices.** natemu adapts code from [Cloud Hypervisor](third_party/cloud-hypervisor/PROVENANCE),
  [OpenVMM](third_party/openvmm/PROVENANCE), [FreeBSD bhyve](third_party/freebsd-bhyve/PROVENANCE) and
  [QEMU](third_party/qemu/PROVENANCE). libslirp provides networking.
- **Graphics.** The 3D stack builds on [Mesa](https://www.mesa3d.org/), [virglrenderer](https://gitlab.freedesktop.org/virgl/virglrenderer),
  [MoltenVK](https://github.com/KhronosGroup/MoltenVK), [UTM](https://github.com/utmapp), [Venera](docs/design/windows-3d-driver.md#venera),
  [DXMT](https://github.com/3Shain/dxmt) and Apple's D3DMetal.
- **Boot and setup.** [UefiSeven and EDK II](third_party/uefiseven/PROVENANCE) informed Windows 7 video support.
  [Textual](https://github.com/Textualize/textual) powers the setup wizard and VM editor.

## License

natemu is licensed under the [Apache License, Version 2.0](LICENSE); see [NOTICE](NOTICE) for attribution notices.
Adapted source files keep their original copyright and license headers, and submodule forks and separately built
3D components remain under their own licenses.
