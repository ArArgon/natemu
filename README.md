<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/natemu-stack-dark.webp">
  <img src="docs/images/natemu-stack-light.webp" alt="natemu running Linux and Windows on Apple Silicon" width="100%">
</picture>

**natemu** runs x86-64 OSes on Apple Silicon fast, with Direct3D and Vulkan GPU acceleration.

## [Set up natemu →](docs/guide/setup.md)

Experimental. Requires macOS 15+. **M3 or newer on macOS 26+** is recommended for the best experience.

[Create or edit a VM](docs/guide/vms.md) · [Performance](#performance) ·
[Compatibility](#compatibility) · [How it works](#how-it-works)

## Full x86-64, not just apps

App translators like Rosetta 2 and [Prism](https://learn.microsoft.com/en-us/windows/arm/apps-on-arm-x86-emulation)
need an Arm OS underneath — they can’t boot an x86 Linux kernel or an old Windows 7 disk.
natemu boots the entire unmodified x86-64 OS at nearly the same speed, with multiple virtual CPUs
and optional GPU acceleration.

![](docs/images/natemu-scope.svg)

## Performance

On an Apple M4 (4 virtual CPUs, cold translation cache), natemu runs unmodified Debian 13 at
roughly **half of native VM speed** in Geekbench, **72%** in 7-Zip, and **1.3× faster than
Rosetta 2** on a Linux kernel build.

![](docs/images/natemu-benchmarks-m4.svg)

With GPU acceleration on an Apple M2 Max (30-core GPU), Linux Vulkan reaches **51%** of native
Metal in Geekbench 6 GPU, and Windows 10 runs validated **DirectX 11 and DirectX 12** 3DMark
workloads via D3DMetal.

![](docs/images/natemu-benchmarks-gpu.svg)

[All benchmark tables, Geekbench links and methodology →](docs/dev/benchmarks.md)

## Compatibility

| x86-64 guest | Start from | GPU acceleration |
| --- | --- | --- |
| [Linux](docs/guide/uefi-and-installers.md#debian-and-fedora) · Debian 13, Fedora 45 | ISO, disk or kernel | [Vulkan and OpenGL](docs/guide/graphics.md) |
| [Windows 10](docs/guide/uefi-and-installers.md#windows-10) | ISO or disk | [Direct3D 9–12](docs/guide/windows-3d.md#choosing-and-building) |
| [Windows 7 SP1](docs/guide/uefi-and-installers.md#windows-7) | ISO or disk | [Direct3D 10–11 and Aero](docs/guide/windows-3d.md#windows-7) |
| [Windows Vista](docs/guide/uefi-and-installers.md#windows-vista) | ISO or disk | WIP |

32-bit apps run inside 64-bit guests. Windows 11 is untested.

Windows 3D backends currently target macOS 26+. **Enable Direct3D only for trusted guests and apps.**
[Known renderer vulnerabilities](docs/guide/windows-3d.md) put files on your Mac at risk.

## How it works

Instead of emulating memory and ordering in software like QEMU TCG, natemu runs translated x86-64
code inside an Apple Silicon Arm VM (`Hypervisor.framework`) — letting the Mac’s own MMU and
hardware TSO do the heavy lifting.

![](docs/images/natemu-comparison.svg)

**Hardware-assisted emulation.** With [shadow paging](https://en.wikipedia.org/wiki/Shadow_page_table),
natemu mirrors x86 memory mappings in Arm page tables.
The CPU translates addresses and enforces permissions. Arm address space identifiers (ASIDs)
keep cached mappings distinct across guest processes, avoiding unnecessary flushes.
Apple’s Total Store Ordering (TSO) mode preserves x86 memory ordering.

**Tiered compilation.** A baseline compiler inside the VM translates common instructions on first use.
The host compiler handles complex instructions and optimizes frequently executed code.
It compiles eligible control-flow graphs (CFGs), including loops, as a unit.

**Efficient ARM64 code.** Thanks to [FEX](https://github.com/FEX-Emu/FEX), natemu uses native
Arm instructions for x86 vector math, arithmetic flags and atomic operations. For example, an x86
memory swap (`XCHG`) becomes a single Arm instruction (`SWPAL`).

**Shared code cache.** Virtual CPUs reuse the same translations. natemu links compiled blocks
with direct Arm branches so execution skips the dispatcher, and a disk cache saves translations
of application code for later boots.

### Inside the VM

The translated x86 kernel and applications run at Arm’s unprivileged level (EL0).
A privileged runtime (EL1) handles exceptions, system calls and interrupt delivery
without returning to the macOS host process for each event.

![](docs/images/natemu-architecture.svg)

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
  [DXMT](https://github.com/3Shain/dxmt) and Apple’s D3DMetal.
- **Boot and setup.** [UefiSeven and EDK II](third_party/uefiseven/PROVENANCE) informed Windows 7 video support.
  [Textual](https://github.com/Textualize/textual) powers the setup wizard and VM editor.
- **Related projects.** Other ways to boot an x86 guest on Apple Silicon include [UTM with QEMU](https://github.com/utmapp/UTM),
  [Parallels’ x86 preview](https://kb.parallels.com/en/130217) and, for Linux,
  [Lima’s experimental Hybrid Hypervisor](https://github.com/lima-vm/lima-hybrid-hypervisor).

## License

natemu is licensed under the [Apache License, Version 2.0](LICENSE); see [NOTICE](NOTICE) for attribution notices.
Adapted source files keep their original copyright and license headers, and submodule forks and separately built
3D components remain under their own licenses.
