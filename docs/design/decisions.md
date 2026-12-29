# Decisions

What natemu has decided and why it stays that way: the owner's rulings still in force, the places where natemu
knowingly differs from x86, the CPU it presents, and the work set aside. Mechanism lives on the
[design pages](overview.md); history lives in [retired pages](../retired.md).

## Owner rulings

Quoted as written, with the date and the page that recorded them (many of those pages are retired: read them with
`git show ef308f6d:<path>`). A ruling that a later ruling or the code replaced is left out. Grouped by subject.

### Scope and principles

- "Apple silicon hardware capabilities are admissible. The project should use as many of them as possible."
  (owner, September 5, 2026; `docs/research/reviews/track-01-frame-audit.md`)
- "No App Store or distribution constraint applies. This is an experiment project." (owner, September 5, 2026;
  `docs/research/reviews/track-01-frame-audit.md`)
- A mechanism missing on one chip generation: "narrows applicability, never a kill" (owner, September 5, 2026;
  `docs/research/question-backlog.md`, `Q-00-11`). A second supported macOS release: "dropped" (owner, September 6,
  2026; same page, `Q-00-12`).
- "The owner's September 19 revision admits documented and undocumented Apple capabilities." (owner, September 19,
  2026; `docs/research/README.md`)
- "performance decides component selection, subject to the required guest behavior" (owner, September 20, 2026;
  `docs/research/investigations/INV-03-01.md`, "Owner correction")
- "Rust-first construction, host-side FEX first, ABI/producer/runtime co-development and configured N-vCPU
  ownership." (owner, October 25, 2026; `docs/research/tracks/03-architecture-options.md`)
- "Architecture, not a kernel. Implement x86 and the platform as specified (SDM, ACPI, device datasheets). [...] nothing
  in the emulator recognises, special-cases or patches a kernel. Other kernels and OSes come later. Any exception must
  be shown necessary and approved by the owner." (owner, October 28, 2026; `docs/restructure/boot-features-plan.md` §0)
- "Native exceptions and interrupts where possible. Use Arm/HVF hardware mechanisms [...] in preference to host round
  trips and software polling, subject to precise x86 delivery at instruction boundaries." (owner, October 28, 2026;
  same page §0)
- "where the SDM is underspecified or calls an encoding reserved, match a real x86 processor" (owner rule, November 2,
  2026; `docs/restructure/boot-features-plan.md`). The reference: "Where the Intel SDM defines a behaviour, natemu
  follows the SDM (the profile is GenuineIntel); where the SDM is open or reserved, this AMD machine is the reference,
  accepting vendor differences." (owner, November 2, 2026; same page)
- "every change fixes a generic inefficiency, conditioned only on architectural state (never on program names, guest
  addresses, OS symbols or benchmark binaries)" (owner, November 5, 2026; `docs/restructure/perf-phase2-plan.md`)
- "Only 64-bit guest operating systems are in scope; 32-bit support means 32-bit *programs* inside a 64-bit OS."
  (the owner's direction, roadmap last revised December 1, 2026; `docs/roadmap.md`)
- "be lazy. Copy what FEX, Box64, VirtualBox, Linux or others already do, unless we have a reason to differ. When we
  copy, still check the choice against our goals: fast by default, no silent failures, faults and interrupts handled
  correctly, Windows later." (owner, November 19, 2026; `docs/restructure/m2-32bit-design.md`)
- Design principle: "the common cases are fast; rare cases [...] take the simplest correct slow path [...] rather than
  new bookkeeping" (owner, November 10, 2026; `docs/restructure/pic-plan.md`)
- natemu is licensed under Apache-2.0; adapted files and submodule forks keep their own licenses ("Okay, let's do Apache
  2.0", owner, December 29, 2026; in chat).

### 3D graphics in Windows guests

- How the routes to Direct3D are judged: "we judge from maturity and performance first" (owner, December 26, 2026; in
  chat).
- Two independent 3D choices, Vulkan (Venus) and Direct3D (Neptune), with no guest system named as a condition, and every
  setting visible: "Your design hides the granularity", then "Yes. The background work can resume. Add in page button to
  attach driver cd" (owner, December 27, 2026; in chat, on the VM window's layout).
- A VM's template only fills in fields, Windows 7 included: "Why are they system-dependent? Shouldn't those os simply
  apply templates?" (owner, December 27, 2026; in chat)
- D3DMetal: natemu is tested with 3.0; 4.0 and later are used only at the user's own risk. The warning: "natemu is tested
  with 3.0. [version] is not supported and will have rendering issues" (owner, December 26, 2026; in chat). "just tell the
  user to install it. once utm connector supports 4.0, we will revisit it later" (owner, December 26, 2026; in chat, on
  Rosetta).
- Venera: "'as is' means we can keep our fixes but no more attempt in this session. we will revisit them later" (owner,
  December 26, 2026; in chat).
- Windows installations as proof: "i did a windows 7 installation and there were no issues. we don't need an installation
  after every update" (owner, December 27, 2026; in chat).

### Working method

- "L0 host split (owner: do it)": `crates/host` is the library `natemu` with one integration entry, `crates/driver`
  holds the test drivers and test devices (October 2026; `docs/research/investigations/INV-03-01.md`)

- The FEX fork: upstream's no-AI rule "does not apply to changes in natemu's fork (owner, November 23, 2026)"; "you can
  even overwrite the CLAUDE.md" (owner; `AGENTS.md`, "The FEX fork").
- References: "every case is checked against correct x86 behavior, from whichever source gives it (QEMU or the x86
  machine; choosing is the test writer's job, R2.13a), except x87: x87 is checked against FEX's result" (owner,
  November 18, 2026; `docs/superpowers/plans/2026-11-18-full-migration.md`)
- "Expectations derived by reasoning (SDM tables, hand-computed values) are code: inline in the test beside the case,
  reviewed as code, no lock and no reproduction steps." (owner, November 18, 2026; same page)
- "Campaign is a tier, not a kind"; "Campaigns use neither QEMU nor the x86 machine, at run time or ever" (owner,
  November 18, 2026; `docs/superpowers/plans/2026-11-18-campaign-onboarding.md`)
- "Record built outputs' hashes, never require them (owner's rule for built binaries)." (November 20, 2026;
  `docs/superpowers/plans/2026-11-20-retire-natemu-raw.md`)
- "for prototyping, prefer the real x86 machine (owner)" (November 19, 2026; `docs/restructure/m2-32bit-design.md`)
- "Correctness tests are fast unless justified" (owner, November 14, 2026; `docs/restructure/io5-perf-notes.md`)
- "a change is kept when its buckets show the work removed; wall time is judged per group" (owner, November 13, 2026;
  same page)
- "Pool them: no A/B per fix; one combined A/B against this page's commit and one profile round over all of them at the
  end, with the gate. Each fix keeps its own kill-test and correctness tests." (owner, November 23, 2026;
  `docs/restructure/el0-sampler-findings.md`)
- "The first priority is a state ready for fast iteration" and "design changes are decided by data and profiling
  results, not by review." (owner, November 30, 2026; `docs/restructure/kde-desktop-plan.md`)
- "Fixes are frozen (owner, December 1) until the measurement method below is agreed" (December 1, 2026;
  `docs/restructure/perf-findings-2026-12.md`)
- "I'd still want the repo to be lean": "delete rather than migrate; no new machinery or files unless they replace more
  than they add." (owner, December 2, 2026; `docs/superpowers/plans/2026-12-02-test-framework-cleanup.md`)
- "The framework owns the shared code" (owner, December 2, 2026;
  `docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md`)
- Tests: "don't compromise safeguard over time saved"; "each long running test should be justified"; flaky tests: "not just
  repeats, systematic fix", "just explicitly signal the flaky ones", "rerun for a preemption" (owner, December 22, 2026;
  `docs/superpowers/specs/2026-12-02-test-drivers-design.md`). The code for the last one was removed on December 23, 2026: it
  could not fire without natemu naming its vCPU threads. The owner was told; a flaky race test is to be fixed in the test itself.

### Dependencies

- "The crates come from crates.io (not vendored, owner, November 5), every version pinned in `Cargo.lock`" (November 5,
  2026; `docs/restructure/boot-handoff.md`)
- "New dependencies are allowed when judicious (owner, November 24): name each, with its reason, in the commit that adds
  it; never a project's internal workspace crates." (November 24, 2026; `docs/restructure/mapped-device-memory-plan.md`)
- "natemu's command lines move to clap with named arguments, reversing the Oct 28 "no registry dependency" stance for
  host binaries only [...] the resident and abi stay dependency-free" (owner decision, November 5, 2026;
  `docs/research/investigations/INV-03-01.md`)
- "At the owner's request natemu no longer depends on rust-vmm." (November 12, 2026;
  `docs/restructure/rust-vmm-reuse.md`)
- "the owner chose libslirp with hand-written bindings as the network backend (no crate)" (November 12, 2026;
  `docs/restructure/boot-handoff.md`)
- "iced-x86 as an ordinary crates.io dependency in the host crate only: decoder feature only, Intel decoder behaviour,
  exact version pinned in the lockfile. No fork" (owner, November 19, 2026; `docs/restructure/m2-32bit-design.md`)
- "The base is Cloud Hypervisor's qcow code (owner decision; Apache-2.0 and BSD-3-Clause)." (November 2026;
  `docs/m1-config-and-qcow2-design.md`)
- Reading zlib and zstd compressed qcow2 images: "i am fine with extra library" (owner, December 26, 2026), the zstd one
  being the C library, under its BSD license, compiled into natemu by its crate.

### CPU profile and guest features

- "Host features determine guest features [...] There is no per-launch selection: no user picks guest features, and
  nothing cherry-picks them." (owner, November 15, 2026; `docs/restructure/cpu-features-plan.md`)
- "Guest CPU: x86-64-v3, plus the x86 extensions that translate easily onto Arm features." Extensions: "they are
  optional and dependent on host's cpu features unless they are universally supported" (owner, November 15, 2026; same
  page §6)
- "Host floor: [...] the features common to the M1, the M2 and the M4." The M1: "first best-effort, then part of the
  floor" (owner, November 15, 2026; same page)
- (SMAP was not built) "add SHA-NI (in progress); also ADX, CLFLUSHOPT/CLWB, XSAVEOPT/XSAVEC, SMEP, SMAP, UMIP — each implemented exactly,
  tested against the reference AMD machine, only with adequate Arm-side support and no severe regression (measured)"
  (owner, November 3, 2026; `docs/research/investigations/INV-03-01.md`)
- "natemu does not claim MDS_NO in IA32_ARCH_CAPABILITIES." (owner, November 5, 2026; same page). RSBA and RRSBA:
  "Not evaluated (owner, November 5: out of scope)." (`docs/restructure/pcid-plan.md`)
- "Default reversed (owner, December 2): the `natemu` CLI turns the switch on where the host has FEAT_SB and FEAT_CSV3"
  (the speculation barriers, off by default since November 5; `docs/restructure/pcid-plan.md`;
  `Boot::speculation_barriers_by_default` in `crates/host/src/linux.rs`)
- "INCSSP without CET follows the SDM (#UD), not QEMU" and "CR0.NE = 0 (x87 external-error mode) stays a named stop
  (`unsupported_ferr`)" (owner, November 2, 2026; `docs/restructure/boot-features-plan.md`)
- "CS/DS/ES/SS prefixes on a memory operand in 64-bit mode are ignored"; "Of two or more FS/GS prefixes the last
  applies"; "An FS/GS prefix on an instruction with no memory operand is ignored" (owner, November 3, 2026; same page)
- "#UD for reserved and unadvertised encodings (owner: architecture, not a choice)" (October 30, 2026; same page)

### Translation and execution

- "adopt hardware-only checking first. Translated code runs at EL0 and touches no emulator data; every non-canonical
  access faults in hardware and becomes an exact #GP/#SS" (owner, October 28, 2026;
  `docs/restructure/boot-features-plan.md`)
- "one EL0 guest-state page per vCPU (FEX's layout at x28)." (owner, October 28, 2026; same page)
- "Translations stay valid across CR3 loads and INVLPG" (owner, October 28, 2026; same page)
- "an edge between two blocks of the same guest page holds for every vCPU and every process that runs the source; only
  lookup and branching *between* pages are per vCPU" (owner, November 26, 2026; `docs/restructure/shared-code-plan.md`)
- "one code path, the store, with no private fallback" (owner, November 30, 2026; `docs/restructure/kde-desktop-plan.md`)
- "return prediction is removed from natemu" (owner, November 24, 2026; `docs/research/investigations/INV-03-01.md`)
- Translation caches sized by the guest: "The sizing was then redone at the owner's request, proportional to the guest's
  RAM" (`docs/restructure/answer-cache-cap-plan.md`); the disk cache's default cap "redone at the owner's request, as
  the guest's RAM, provisional" (`docs/restructure/disk-cache-cap-plan.md`)

### Memory and the platform

- "uncached RAM keeps x86 strong ordering." (owner, November 2, 2026; `docs/restructure/boot-features-plan.md`)
- "MTRRs enabled by the virtual firmware, RAM write-back, device ranges uncached" (owner, October 28, 2026; same page)
- "unassigned I/O ports and device addresses behave as on a PC." Amendment: "unassigned memory pages (including the
  legacy hole 0xA0000–0x100000) are mapped read-only and non-executable onto one shared all-ones page" (owner,
  October 29, 2026; same page)
- "0xA0000-0xFFFFF is not RAM; the reserved ranges that are RAM on a PC stay RAM" (owner, October 29, 2026; same page)

### Interrupts, timers and SMP

- "Hypervisor.framework's in-kernel GIC (macOS 15+) is the doorbell for every asynchronous x86 event" (owner,
  October 28, 2026; `docs/restructure/boot-features-plan.md`)
- "both remedies for ticks lost while a vCPU is held in the host: a per-device lost-tick policy for periodic timer
  modes" (owner, October 30, 2026; same page)
- "`machine.mailbox` stays on by default" (owner, December 1, 2026; `docs/restructure/distro-boot-design.md`)
- Tier-0 and multiblock promotion default: "variant c will be the only promotion implementation", direct transition
  `fexc-only -> promotion` (no Tier-0-only intermediate default), two orthogonal booleans
  `debug.translation.tier0 = true` and `debug.translation.promotion = true` by default ("okay, let's have 2 booleans"),
  and broken implementation-coupled tests fixed or decoupled (owner, December 20, 2026).

### 32-bit code and the boot-time interpreter

- 32-bit user code: "this comes first, built for performance, with acceptable inaccuracy, mostly what FEX gives us."
  (owner, November 19, 2026; `docs/restructure/m2-32bit-design.md`)
- "Non-flat default segments: deferred (owner), on workload demand" (November 19, 2026; same page)
- "do everything in software ... i just want it to be simpler": the interpreter runs at EL1 with the software memory
  path (owner, November 21, 2026; `docs/restructure/m2-boot-interpreter-plan.md`)
- "Far transfers in interpreted modes are the interpreter's own code" and "User-mode far transfers and the other
  user-mode gaps are outside this work" (owner, November 22, 2026; same page)

### Floating point

- "I5c unmasked floating-point exceptions (owner: build)": exact #XM and x87 #MF; "CR0.NE=0 is a typed stop [...]
  owner informed" (October 2026; `docs/research/investigations/INV-03-01.md`)

- "natemu gets two floating-point modes": "fast, the default"; "accurate, opt-in at launch. It is part of the compile
  key, so fast-mode code is not changed by its existence." "Accurate mode's cost is measured and documented, not gated."
  (owner, November 16, 2026; `docs/restructure/afp-accurate-plan.md`)
- "Can you disable the expected discrepancies or test them only in accurate mode? We need test hygiene." (owner,
  November 16, 2026; same page)
- "The owner made trapped FP exceptions a Required host item: startup refuses a host whose FPCR trap-enable bits read
  back 0." (November 16, 2026; same page)
- "we have no immediate plan to make x87 exact. In the fast mode, x87 stays fast." (owner, November 19, 2026;
  `docs/restructure/m2-32bit-design.md`)
- "on such a Mac, fast mode (the default) runs x87 with task 4's machinery and takes documented deviations, as SSE code
  already does there; accurate mode keeps the exact behaviour and the wrapper" (owner, November 21, 2026;
  `docs/restructure/m2-fast-x87-findings.md`)

### Devices, disks, network and configuration

- "guest flushes and write-through syncs use `fsync`; only the power-off drain uses `F_FULLFSYNC`" (owner, November 10,
  2026; `docs/research/investigations/INV-03-03.md`)
- "PCI interrupt lines (owner decision: shared, as real PCI)." (`docs/m1-config-and-qcow2-design.md`)
- "On a writable image detected as raw, a guest write that would make the first four bytes the qcow2 magic fails with
  an I/O error, as QEMU does." (owner decision; same page)
- "A top image's embedded backing name is followed only when it is the file the config's `backing` names" (owner
  decision; same page)
- Throw-away overlays: "we can have it if it is simple" (owner, November 17, 2026; same page)
- "The owner selected explicit `--net-host-loopback` as a requirement for UDP forwarding."
  (`docs/restructure/slirp-usability-plan.md`)
- Display: "mapped device memory first, then a Bochs-style display on it; no VNC; frames for tests and debugging are PNG
  snapshots made with an existing crate; virtio-gpu is deferred" (owner direction, November 24, 2026;
  `docs/restructure/bochs-display-plan.md`)
- "natemu reads no environment variables" ("get rid of them and put those knobs to debug params"); debug keys grouped
  ("make it organized: debug.xx"); "Debug settings are hidden from users" (owner, December 2, 2026, being implemented by the MU clean-up, December 2026;
  `docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md`)

### Boot and UEFI

- "kernel = Debian 6.12"; "mitigations are booted off on the command line (`mitigations=off`), while VERW and CR3
  switches are still implemented correctly" (owner, October 28, 2026; `docs/restructure/boot-features-plan.md`)
- Other distributions' kernels and userlands: "not in the suite; a failure there becomes a minimal reproducer, not the
  userland" (owner, December 1, 2026; `docs/restructure/distro-boot-design.md`)
- UEFI (owner, December 2, 2026; `docs/restructure/ovmf-plan.md`, "Owner decisions"): "The named installers are Debian
  and Fedora"; "Secure Boot: not in M3; revisit with Windows (M4)"; "The firmware image: a path the user gives to
  `[boot.uefi]`"; "Persistent variables: build the minimal version now"; installer ISOs run in `campaign`, being "too
  expensive for the required list".
- "stock OVMF (`OvmfPkgX64`) on natemu's i440FX identity, not Cloud Hypervisor's build, microvm, bhyve or
  UefiPayloadPkg; Q35 later as a second machine type if a need appears, so nothing here bakes i440FX in" (owner
  direction, December 1, 2026; `docs/restructure/ovmf-plan.md`)
- "L2 (ACPI tables from a Rust builder with QEMU's values — owner accepted over reusing QEMU's builder" (October 2026;
  `docs/research/investigations/INV-03-01.md`)

### Benchmarks

- "All comparisons boot with `mitigations=off nokaslr` (owner decision" (`docs/restructure/perf-phase2-plan.md`)
- "QEMU runs once per workload/version and its numbers are reused (owner)." (`docs/restructure/io5-perf-notes.md`)
- More benchmarks: "use existing implementations, not our own" (owner, November 4, 2026;
  `docs/restructure/perf-phase2-plan.md`)
- 32-bit work: "There is no speed bar (the owner's decision)" (`docs/restructure/m2-checkpoint-b-findings.md`)
- The desktop target: "Bottom line (owner, November 26): clearly better than `main`." "Aspiration (owner): above a
  third of native speed, or above five times QEMU, on the same rows." (`docs/restructure/kde-desktop-spec.md`)

## Accepted deviations from x86

Each one is known and kept; the code or test named pins it. The floating-point list, case by case, is in
[floating point](floating-point.md).

- **x87 registers hold doubles** (`x87-doubles`, every Mac, both modes): 80-bit `long double` loses precision. Named in
  `tests/lib/fp_deviations.py` (checked by `tests/lib/test_fp_deviations.py`); listed in `docs/design/floating-point.md`.
- **Fast mode on a Mac without FEAT_AFP** (M1, M2): eight named SSE/AVX and x87 corner cases (NaN results, masked DE,
  results in the band just below the smallest normal) differ; accurate mode makes them exact. Same files.
- **The guest-state page**: a translated guest access to its vCPU's guest-state page (one random page in the
  non-canonical hole, bit 63 set) reaches that page instead of faulting. `crates/abi/src/execution.rs`
  (`GUEST_STATE_SLOT`); `tests/system/run_frame_alias.py`.
- **CPL-3 compatibility-mode code under non-flat CS/SS/DS/ES** ends in #GP at the selector; x86 runs it.
  `Cpu::compat_refused` in `crates/abi/src/execution.rs`.
- **An operand overrunning the end of a based 4 GiB FS/GS segment** wraps instead of #GP, as on `main` and QEMU.
  Case `fs-generic-flat-limit-offset-overrun-deviation` (`tests/smp/compat_limits.py`).
- **CR0.NE = 0** (x87 external-error mode): a pending x87 exception stops the VM (`unsupported_ferr`); the board wires
  no FERR#/IGNNE#. `tests/faults/run_i5c.py`.
- **Async-IRQ `RFLAGS` snapshot at block boundaries** (same-page cross-block flag lookahead; owner, December 28, 2026:
  *"prefer \"debug.translation.flag_lookahead\". note it in the deviation"*):
  both Tier-0 (`crates/abi/src/tier0/liveness.rs`) and `fexc` (`LookaheadExitFlags` in `tools/fexc/fexc.cpp`) look up to
  16 instructions ahead on the same 4 KiB page and elide flag updates provably overwritten before any read or faulting
  site. Synchronous faults, `INT3`, `TF=1`, `stop_at`, and normal execution after `iretq` are unaffected (the
  resumed block overwrites the elided flags before reading them; Tier-0 also disables lookahead whenever any `DR7`
  breakpoint is enabled), but an asynchronous IRQ/signal handler (or a `DR7` breakpoint landing inside a `fexc`
  same-page lookahead window) inspecting `pt_regs->flags` at a block boundary may observe stale values in those dead
  arithmetic flags. Disable with `--set debug.translation.flag_lookahead=false`.

## The CPU natemu presents

Source: `tools/models/cpu_profile.json` (generated into `crates/abi/src/cpu_profile.rs`); the guest features a host gets
come from the feature table in `crates/host/src/admission.rs` (`FEATURES`, each with its Arm needs and `floor` flag).

- **Identity:** GenuineIntel, family 6 model 0x3c stepping 3 (Haswell-class), brand "Natemu Virtual x86-64 CPU" (with `machine.host_info` on, default in the `natemu` CLI: `"<host brand> (natemu)"`, CPUID leaf `0x16` P-core MHz, leaf `0x4`/`0x80000006` P-core cache sizes at 64-byte lines, and SMBIOS types 1/4/7 host model/brand/MHz/caches),
  hypervisor leaf "Microsoft Hv"; 40-bit physical and 48-bit linear addresses; TSC 1 GHz (crystal 24 MHz, leaf `0x15` always unchanged).
- **CPUID leaves:** 0x0-0x2, 0x4 (caches), 0x6, 0x7.0, 0xB, 0xD.0-2, 0x15 (and 0x16 when `machine.host_info` provides host frequency), 0x40000000-0x40000005 (`Microsoft Hv`,
  interface `Hv#1`: `0x40000003` EAX `0xa7e` / EDX `0x80100`, `0x40000004` EAX `0x62c` / EBX `0xfff`, up to 64
  vCPUs), 0x80000000-0x80000008. Leaves 0x40000006-0x4fffffff return zero; above basic/extended maxima, a leaf
  returns the highest basic leaf's data. Leaf 7 adds SHA, ADX, CLFLUSHOPT, CLWB, SMEP, UMIP to the Haswell set;
  0xD.1 EAX = 3 (XSAVEOPT, XSAVEC); XCR0 = x87 | SSE | AVX.
- **MSRs:** the 54 entries of `msrs` (TSC, APIC_BASE, FEATURE_CONTROL, TSC_ADJUST, microcode, MTRRs, PAT,
  ARCH_CAPABILITIES, SYSENTER, MISC_ENABLE, EFER and the syscall MSRs, FS/GS bases, TSC_AUX, x2APIC) plus the synthetic
  Hyper-V MSRs handled by the resident (`0x40000000`-`0x40000002`, `0x40000020`-`0x40000023`, `0x40000070`-`0x40000073`,
  `0x40000080`-`0x40000084`, `0x40000090`-`0x4000009f`, `0x400000b0`-`0x400000b7`); every other index
  raises #GP, including the `absent_msrs` list (SPEC_CTRL, DEBUGCTL, CET, TSC_DEADLINE, XSS, the PMU).
- **IA32_ARCH_CAPABILITIES:** the not-vulnerable bits confirmed against Intel's documents; MDS_NO and MD_CLEAR 0;
  RSBA/RRSBA 0; RDCL_NO only with the speculation barriers on and host FEAT_CSV3.
- **MCE/MCA:** CPUID.1:EDX MCE and MCA set (Windows needs them); IA32_MCG_CAP 0 (no banks, read-only); IA32_MCG_STATUS
  0 with RIPV/EIPV/MCIP writable; MCG_CTL, MCG_EXT_CTL and the banks absent. natemu never delivers a machine check.
  Pinned by `machine_check_and_windows_registers_follow_the_sdm` in `crates/abi/src/cpu.rs`.

## Parked work

Set aside, with the reason; each can return when its reason changes.

- Return prediction: removed November 24 (a measured slowdown); a redesign needs one shared push address per return.
- Indirect-jump inline cache, step 1: reverted November 24 (7-12% slower on `guest-luajit-interp`).
- Compile-ahead (compiling a block's exits before they run): prototyped, no wall-time gain.
- Carrying the hot set across a capacity flush: `docs/restructure/flush-policy-plan.md`, not built (prototype 1-4% slower).
- Keeping translation state per CR3 root without PCID: `docs/work/root-retention-plan.md`, not built (no gain).
- Frame-keyed user code with a per-vCPU code TLB: `docs/restructure/frame-keyed-plan.md`, designed, not built.
- Page-crossing stores, step B: `docs/restructure/split-check-plan.md`, not built.
- Position-independent translations, stage 4: `docs/restructure/pic-plan.md`, not started.
- Exact 80-bit x87 (an opt-in accurate mode): later, its own plan.
- Non-flat default 32-bit segments and the CPL-3 non-flat fallback: on workload demand.
- Secure Boot: with Windows (M4).
- A PAC-protected return-address cache for CALL/RET: backlog only, not investigated (owner, November 5).
- A FEX code-quality track: not for now (owner, November 23).

## Research history

- September 2026: a research phase (tracks 00-06) asked whether a Hypervisor.framework design could beat QEMU TCG.
- September 5-20: the owner admitted Apple hardware controls and set performance as the selection rule.
- October 25: build-first; Rust, host-side FEX and the execution ABI grew together (INV-03-01).
- October 28 to November 2: the boot phase built what a stock kernel needs; Debian 6.12 booted.
- Since November: milestones M1-M3 on the [roadmap](../roadmap.md); natemu itself is now the evidence.
