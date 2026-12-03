# Retired pages

Pages and folders that left the repository. Each is in commit `ef308f6d` unless its line names another:
`git show ef308f6d:<path>`. A mention of an old path elsewhere in the repository stays valid while it is listed here.
One line per page, sorted within its section, so that appends from parallel tasks merge cleanly.

## Superpowers
- `docs/superpowers/plans/2026-09-02-research-reset.md`: research reset plan of September 2, 2026; done.
- `docs/superpowers/specs/2026-09-02-research-reset-design.md`: research reset design of September 2, 2026; done.

## Decisions and research tracks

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

## Memory

## Interrupts and SMP

## Interpreter

## Devices

## Boot and UEFI

## Floating point

## Development

## Guide

## Earlier directions

## Experiments
