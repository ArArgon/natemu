# Retired pages

Pages and folders that left the repository. Each is in commit `ef308f6d` unless its line names another:
`git show ef308f6d:<path>`. A mention of an old path elsewhere in the repository stays valid while it is listed here.
One line per page, sorted within its section, so that appends from parallel tasks merge cleanly.

## Superpowers
- `docs/superpowers/plans/2026-09-02-research-reset.md`: research reset plan of September 2, 2026; done.
- `docs/superpowers/specs/2026-09-02-research-reset-design.md`: research reset design of September 2, 2026; done.

## Decisions and research tracks
- `docs/research/notes/architecture-candidates.md` — September architecture candidates, superseded by the built design
- `docs/research/notes/track02-evidence-audit.md` — Track02 evidence audit; Track02 folded into Track03
- `docs/research/notes/track02-external-sources-2026-09-17.md` — Track02 external source triage, September 17
- `docs/research/notes/track03-design-obligations-sources-2026-09-19.md` — Track03 design-obligation source audit, September 19
- `docs/research/question-backlog.md` — research question backlog; open rows now in work/questions.md
- `docs/research/reviews/INV-03-01-findings.md` — INV-03-01 review record
- `docs/research/reviews/INV-03-01-pre-execution.md` — INV-03-01 pre-execution review record
- `docs/research/reviews/track-01-frame-audit.md` — Track01 frame audit and the September 5 owner rulings
- `docs/research/reviews/track-03-charter-review.md` — review of the Track03 charter revision
- `docs/research/tracks/00-scope-and-success.md` — research track charter: scope and success
- `docs/research/tracks/01-feasibility.md` — research track charter: feasibility (closed)
- `docs/research/tracks/02-correctness.md` — research track charter: correctness (retired into Track03)
- `docs/research/tracks/03-architecture-options.md` — research track charter: architecture and implementation direction
- `docs/research/tracks/04-performance-estimation.md` — research track charter: performance estimation
- `docs/research/tracks/05-benchmarking-and-validation.md` — research track charter: benchmarking and validation
- `docs/research/tracks/06-research-synthesis.md` — research track charter: research synthesis

## Translation

## Memory
- `docs/research/investigations/INV-01-30.md` — Track01 investigation; conclusions kept in the feasibility charter
- `docs/research/investigations/INV-03-04.md` — shadow memory, atomicity and code lifetime study
- `docs/research/reviews/INV-01-30-findings.md` — Track01 review record
- `docs/research/reviews/INV-01-30-pre-execution.md` — Track01 review record
- `docs/research/reviews/INV-03-04-findings.md` — Track03 review record
- `docs/research/reviews/INV-03-04-pre-execution.md` — Track03 review record
- `docs/restructure/fault-around-plan.md` — shadow fault-around plan; built, now in design/memory.md
- `docs/restructure/m2-pfchain-findings.md` — #PF walks only current blocks; built
- `docs/restructure/mapped-device-memory-plan.md` — mapped device memory plan; built
- `docs/restructure/page-currency-plan.md` — page-level currency record plan; built
- `docs/restructure/pcid-plan.md` — November PCID plan; superseded by the built stages
- `docs/restructure/pcid-stage0.md` — PCID stage 0 experiment record
- `docs/restructure/pcid-stage1.md` — PCID stage 1: presented, exact, nothing kept
- `docs/restructure/pcid-stage2.md` — PCID stage 2: shadows kept per PCID
- `docs/restructure/pcid-stage3.md` — PCID stage 3a: code TLB kept per PCID
- `docs/restructure/u7-cr3.md` — U7 record: the cost of a CR3 load
- `docs/writable-drop.md` — targeted writable-shadow drop on a code mark; built

## Interrupts and SMP

- `docs/research/investigations/INV-01-32.md`: Track01 investigation, interrupts/SMP
- `docs/research/investigations/INV-01-34.md`: Track01 investigation, interrupts/SMP
- `docs/research/reviews/INV-01-32-findings.md`: Track01 review record
- `docs/research/reviews/INV-01-32-pre-execution.md`: Track01 review record
- `docs/research/reviews/INV-01-34-findings.md`: Track01 review record
- `docs/research/reviews/INV-01-34-pre-execution.md`: Track01 review record
- `docs/restructure/capacity.md`: 64-vCPU and 34 GiB capacity increment record
- `docs/restructure/correctness-x86-litmus.md`: kernel x86 selftests and x86-TSO litmus campaign, Nov 6
- `docs/restructure/initsipi-resident.md`: INIT/SIPI in the resident, built Nov 22
- `docs/restructure/slice3-contract.md`: slice 3 contract: four vCPUs on the general path
- `docs/restructure/u6-locks.md`: U6 record: guest-locks at 4 vCPUs

## Interpreter

- `docs/restructure/interp-integration.md` — the boot interpreter in the resident, built Nov 22
- `docs/restructure/interp-transitions.md` — interpreter's far transfers, CR moves, mode transitions, built Nov 22
- `docs/restructure/m2-boot-interpreter-plan.md` — M2 Part 2 boot interpreter plan and results, built Nov 22
- `docs/restructure/s3g-plan.md` — 32-bit boot survey, superseded by the boot interpreter

## Devices

- `docs/m1-config-and-qcow2-design.md` — M1 config file, device placement, qcow2 design; built
- `docs/research/investigations/INV-03-03.md` — Track03 machine, device placement, clocks, containment study
- `docs/research/reviews/INV-03-03-findings.md` — review record of INV-03-03
- `docs/research/reviews/INV-03-03-pre-execution.md` — pre-execution review record of INV-03-03
- `docs/restructure/bochs-display-plan.md` — Bochs display plan; built
- `docs/restructure/control-api-plan.md` — control API plan; built Nov 24
- `docs/restructure/io-atomic-access-census.md` — Nov 8 source census of atomic guest accesses by I/O
- `docs/restructure/io-benchmarks.md` — I/O benchmark record and per-request profiles
- `docs/restructure/io-native-backends.md` — Nov 7 evaluation of native I/O backends
- `docs/restructure/io-plan.md` — copy-first virtio plan and windowless copies; built
- `docs/restructure/pci-handoff.md` — PCI branch handoff note; merged
- `docs/restructure/pci-multibar-plan.md` — multi-BAR, multi-function PCI plan; built
- `docs/restructure/pci-plan.md` — PCI bus plan; built
- `docs/restructure/platform-devices-plan.md` — pvpanic, SMBIOS and PS/2 plan; built Nov 24
- `docs/restructure/rust-vmm-assessment.md` — rust-vmm reuse assessment; dropped Nov 12
- `docs/restructure/rust-vmm-reuse.md` — rust-vmm reuse notes; dropped Nov 12
- `docs/restructure/slirp-usability-plan.md` — libslirp forwarding and usability plan; built
- `docs/restructure/u7-io5.md` — U7 I/O5 task record
- `docs/restructure/virtio-device-interface-plan.md` — virtio device interface plan; built

## Boot and UEFI

- `docs/restructure/boot-features-plan.md` — direct Linux boot features plan, phase done November 2
- `docs/restructure/boot-handoff.md` — boot-features phase handoff; its fexc pin is now in tests/io/run_io5.py
- `docs/restructure/distro-boot-design.md` — other distributions' kernels boot; landed on main a899956a
- `docs/restructure/distro-boot-review.md` — review of the distro-boot design
- `docs/restructure/firmware-mode.md` — M2 firmware boot mode design, built November 22
- `docs/restructure/m2-exit-firmware.md` — M2 exit-test firmware and AP part, built
- `docs/restructure/ovmf-installers.md` — UEFI installer runs, QEMU comparison; user steps in guide/uefi-and-installers.md
- `docs/restructure/ovmf-plan.md` — M3 UEFI/OVMF plan, closed December 2
- `docs/restructure/ovmf-prototype-findings.md` — OVMF prototype stage P findings
- `tools/correctness/campaign.sh` — queue runner for correctness boots, no callers
- `tools/correctness/vm.sh` — one-boot wrapper under the shared VM lock, no callers

## Floating point
- `docs/floating-point.md`: split into `docs/guide/floating-point.md` and `docs/design/floating-point.md`.
- `docs/restructure/afp-accurate-plan.md`: accurate floating-point mode plan; built.
- `docs/restructure/afp-fallback-plan.md`: fast-mode floating-point fixes plan; built.
- `docs/restructure/afp-inventory.md`: November 15 floating-point research inventory.
- `docs/restructure/correctness-userspace.md`: userspace correctness campaign; done, x87 finding in design page.
- `docs/restructure/m2-fast-x87-findings.md`: M2 fast-mode x87 findings.

## Development

## Guide

## Earlier directions

## Experiments
