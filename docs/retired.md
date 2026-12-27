# Retired pages

Pages and folders that left the repository. Each is in commit `ef308f6d` unless its line names another:
`git show ef308f6d:<path>`. A mention of an old path elsewhere in the repository stays valid while it is listed here.
One line per page, sorted within its section, so that appends from parallel tasks merge cleanly.

## Superpowers
- `docs/superpowers/plans/2026-09-02-research-reset.md`: research reset plan of September 2, 2026; done.
- `docs/superpowers/plans/2026-11-20-retire-natemu-raw.md`: retire natemu-raw plan; done in the MU clean-up (in commit dc047a4c).
- `docs/superpowers/plans/2026-12-02-docs-cleanup.md`: MU docs clean-up plan; done (in commit dc047a4c).
- `docs/superpowers/plans/2026-12-02-test-framework-cleanup.md`: MU test-framework clean-up plan; done (in commit dc047a4c).
- `docs/superpowers/plans/2026-12-04-ahci-sata-cdrom.md`: AHCI 1.3.1 SATA hard disks and ATAPI CD-ROMs plan; done (in commit 10bdb7b3).
- `docs/superpowers/plans/2026-12-05-global-tlb-and-frame-sys-perf.md`: O(dirty) global TLB flush and expanded try_frame_sys fast path plan; done (in commit 180848d5).
- `docs/superpowers/plans/2026-12-05-string-mmio.md`: x86 string MMIO completion implementation plan; done (in commit c0cce4c7).
- `docs/superpowers/plans/2026-12-12-tier0-only-migration-plan.md`: Step 1 clean EL1 Tier-0-only migration plan; done (in commit 1e920d12).
- `docs/superpowers/plans/2026-12-13-promotion-foundation.md`: Tier-0 promotion foundation implementation plan; done (in commit 125f2862).
- `docs/superpowers/plans/2026-12-24-live-device-memory-plan.md`: live device memory, phase 1 of 3D, with its experiments; done (in commit e93fd352).
- `docs/superpowers/specs/2026-09-02-research-reset-design.md`: research reset design of September 2, 2026; done.
- `docs/superpowers/specs/2026-12-02-docs-cleanup-design.md`: MU docs clean-up design; done (in commit dc047a4c).
- `docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md`: MU test-framework clean-up design; done (in commit dc047a4c).
- `docs/superpowers/specs/2026-12-02-test-drivers-design.md`: test drivers design; built, how it works is in dev/testing.md (in commit bca89f97).
- `docs/superpowers/specs/2026-12-13-promotion-foundation.md`: promotion in the unified code store design spec; done (in commit 125f2862).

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
- `docs/research/guest-state-protection-survey.md` — survey of guest-state isolation options, October 28
- `docs/research/investigations/INV-01-31.md` — Track01 investigation
- `docs/research/investigations/INV-01-33.md` — Track01 investigation
- `docs/research/investigations/INV-03-02.md` — codegen component study of September; FEX chosen
- `docs/research/reviews/INV-01-31-findings.md` — Track01 review record
- `docs/research/reviews/INV-01-31-pre-execution.md` — Track01 pre-execution review record
- `docs/research/reviews/INV-01-33-findings.md` — Track01 review record
- `docs/research/reviews/INV-01-33-pre-execution.md` — Track01 pre-execution review record
- `docs/research/reviews/INV-03-02-findings.md` — review of the codegen component study
- `docs/research/reviews/INV-03-02-pre-execution.md` — pre-execution review of the codegen component study
- `docs/restructure/answer-cache-cap-plan.md` — plan for the in-memory answer cache's cap; built (in `3d4b7846`)
- `docs/restructure/architecture-review-20261113.md` — architecture review of November 13
- `docs/restructure/bulk-rep-plan.md` — plan for bulk REP strings; first cut built November 24
- `docs/restructure/correctness-cpu-ram.md` — CPU/RAM correctness fix batch of November 7
- `docs/restructure/correctness-instruction-forms.md` — instruction-form repairs COR-02/03/05/06
- `docs/restructure/correctness-nostop.md` — no guest instruction stops the machine; done November 6
- `docs/restructure/cross-vcpu-reuse-plan.md` — cross-vCPU template reuse design; superseded by the unified store
- `docs/restructure/disk-cache-cap-plan.md` — persistent compile cache cap plan; built
- `docs/restructure/fast-miss-plan.md` — dispatcher fast miss path plan; built
- `docs/restructure/gather-fast-path-plan.md` — inline AVX2 gathers plan; built (in `3d4b7846`)
- `docs/restructure/guest-code-review-20261114.md` — guest code profile review of November 14
- `docs/restructure/indirect-cache-plan.md` — indirect branch cache plan; step 1 reverted
- `docs/restructure/io5-perf-notes.md` — IO5 performance round notes
- `docs/restructure/isb-eret.md` — dropping the space switch's last ISB; built
- `docs/restructure/kde-desktop-plan.md` — KDE desktop plan: the unified code store, steps U0-U7 (in `3d4b7846`)
- `docs/restructure/kde-desktop-spec.md` — KDE desktop spec: store requirements R1-R7, decisions D1-D14 (in `3d4b7846`)
- `docs/restructure/l1-two-way-plan.md` — two-way L1 dispatcher tables plan; chunk 1 built
- `docs/restructure/m2-32bit-design.md` — M2 design notes for 32-bit code (in `3d4b7846`)
- `docs/restructure/m2-checkpoint-a-findings.md` — M2 checkpoint A findings (in `3d4b7846`)
- `docs/restructure/m2-checkpoint-b-findings.md` — M2 checkpoint B findings (in `3d4b7846`)
- `docs/restructure/m2-checkpoint-c-findings.md` — M2 checkpoint C findings: mixed-mode processes, FS/GS limits (in `3d4b7846`)
- `docs/restructure/m2-checkpoint-c-fs-gs-forms.md` — snapshot of FS/GS instruction forms for checkpoint C
- `docs/restructure/m2-checkpoint-c-inline-ab.md` — A/B record for checkpoint C's inline limit check
- `docs/restructure/m2-checkpoint-c-plan.md` — M2 checkpoint C plan; built November 23 (in `3d4b7846`)
- `docs/restructure/m2-pic32-findings.md` — sharing 32-bit code position-independent: findings
- `docs/restructure/m2-reuse32-findings.md` — reuse of translated 32-bit code: findings
- `docs/restructure/m2-task0-findings.md` — M2 task 0 findings
- `docs/restructure/m2-task2-findings.md` — M2 task 2 findings
- `docs/restructure/m2-task3a-findings.md` — M2 task 3a findings
- `docs/restructure/m2-task3b-findings.md` — M2 task 3b findings
- `docs/restructure/m2-task4-findings.md` — M2 task 4 findings: x87 in 32-bit code
- `docs/restructure/peer-live-exact.md` — measurement record for the shared store's peer-live share
- `docs/restructure/perf-phase2-plan.md` — performance phase 2 plan of November 3
- `docs/restructure/perf-plan.md` — performance plan of November 3, chunks measured
- `docs/restructure/pic-plan.md` — position-independent code sharing plan; stages 1-3 built
- `docs/restructure/relink-plan.md` — relink design; never built
- `docs/restructure/return-prediction-plan.md` — return prediction plan; removed November 24
- `docs/restructure/s4a-perf-plan.md` — S4a store performance plan; superseded
- `docs/restructure/shared-code-plan.md` — one code copy for all vCPUs: design used by the store (in `3d4b7846`)
- `docs/restructure/slice1-contract.md` — slice 1 contract of October 27; built
- `docs/restructure/slice2-contract.md` — slice 2 contract of October 27; built
- `docs/restructure/split-check-plan.md` — split store check plan; step A built
- `docs/restructure/translated-code-layout.md` — translated-code layout and five speed changes; built November 19
- `docs/restructure/trip-cost-plan.md` — resident trip cost plan; parts built
- `docs/restructure/u2-u3-impl.md` — unified store steps U2-U3 implementation notes
- `docs/restructure/u6-guard.md` — U6 guard stub forwarding review record
- `docs/restructure/u7-compat.md` — U7 record: 1-vCPU compatibility regressions
- `docs/restructure/u7-numbers.md` — U7 numbers of the store's landing (in `3d4b7846`)
- `docs/restructure/u7-scimark.md` — U7 record: SciMark
- `docs/restructure/u7-small.md` — U7 record: small benchmarks
- `docs/restructure/vm-map.md` — code map of October 26
- `docs/work/amx-sme-avx-candidates.md` — AMX/SME/AVX lowering candidate assessment, November 6 (in `1e920d12`)
- `docs/work/flag-words-plan.md` — parked flag-words reduction plan, November 23 (in `1e920d12`)
- `docs/work/perf-findings-2026-12.md` — November 30–December 1 performance findings record; superseded (in `1e920d12`)
- `docs/work/web-perf-directions-2026-12.md` — December 4 web performance directions and Direction-2 execution record; superseded (in `1e920d12`)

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
- `tools/boot/pam-unlock/`: a chainloader that let UefiSeven start Windows 7, put on the Windows disk by hand; `[boot.uefi] legacy_video` needs no change of
  the disk (in commit 617dcb18). Its README has the EFI partition type wrong: it ends in 00A0C93EC93B.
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
- `docs/research/README.md` — research workflow; what still applies is in dev/workflow.md
- `docs/research/notes/2026-11-test-migration-findings.md` — migration findings: reference errors now in dev/workflow.md, open bugs in work/test-migration-findings.md
- `docs/research/notes/cpu-ram-kernel-suite-review.md` — CPU/RAM kernel suite setup review; suites are framework campaigns
- `docs/research/notes/cpu-ram-test-suites.md` — CPU/RAM suite candidates; the chosen ones are campaigns
- `docs/research/reviews/INV-03-01-i4v-coverage.md` — I4-V contract-to-test matrix of October 26
- `docs/research/templates/critique.md` — INV review template; no current procedure uses it
- `docs/research/templates/investigation.md` — INV template; no current procedure uses it
- `docs/restructure/README.md` — index of the restructure pages; replaced by docs/README.md
- `docs/restructure/commit-map-2026-11-05.txt` — commit map of a finished migration
- `docs/restructure/commit-map-2026-11-22.txt` — commit map of a finished migration
- `docs/restructure/commit-map-boot-interp-2026-11-22.txt` — commit map of a finished migration
- `docs/restructure/correctness-cpython-string.md` — CPython and string campaign record; done
- `docs/restructure/correctness-public-kernel.md` — public kernel campaign record; done
- `docs/restructure/correctness-stress.md` — stress campaign record; done
- `docs/restructure/el0-sampler-findings.md` — November 24 profile round; superseded by perf findings
- `docs/restructure/gate-rehearsal.md` — gate rehearsal record of a finished migration
- `docs/restructure/ladder-u1.md` — U1 merge ladder record
- `docs/restructure/smoke-u4.md` — U4 smoke run record
- `docs/restructure/stress-u4.md` — U4 stress run record
- `docs/restructure/u1-tests-removed.md` — U1 record of removed tests
- `docs/restructure/u7-flakes2.md` — U7 flake record
- `docs/superpowers/plans/2026-11-17-test-framework.md` — test framework build plan; built
- `docs/superpowers/plans/2026-11-18-campaign-onboarding.md` — campaign onboarding plan; done
- `docs/superpowers/plans/2026-11-18-full-migration.md` — migration of every test to the framework; done
- `docs/superpowers/specs/2026-11-17-test-framework-design.md` — test framework design; built
- `docs/work/contracts.md` — October 26 validation contract inventory; superseded (in `1e920d12`)
- `docs/work/correctness-backlog.md` — November 7 CPU/RAM correctness backlog; superseded (in `1e920d12`)
- `docs/work/programs.md` — October 26 validation suite program inventory; superseded (in `1e920d12`)
- `docs/work/test-drivers-migration.md` — migration plan of the test drivers; done, open items in work/test-migration-findings.md (in `bca89f97`)

## Guide

## Earlier directions

- `docs/implementation.md`: October 2026 implementation plan, increments I1-I4, setup; built.
- `docs/research/investigations/INV-03-01.md`: combined architecture and build-first direction log, 6,800 lines.
- `docs/restructure/cpu-features-plan.md`: one-source CPU feature and profile plan; built.
- `docs/vm-restructure.md`: October 2026 restructure direction and phase boundary; done.

## Experiments

- `experiments/`: Track01 and Track03 experiment sources and results (last changed November 4, 2026).

## Folders
- `docs/restructure/` — the restructure pages, each listed in the sections above
- `docs/research/` — the research workflow, investigations and tracks, each listed in the sections above
