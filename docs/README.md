# Documentation map

Every page, one line each. Keep each section sorted; add a page as one line.

## Guide
- [guide/configuration.md](guide/configuration.md): the VM configuration file.
- [guide/control-api.md](guide/control-api.md): control API client reference.
- [guide/floating-point.md](guide/floating-point.md): fast vs accurate floating-point mode, M1/M2 vs M4.
- [guide/performance.md](guide/performance.md): what speed to expect, Meltdown mitigations.
- [guide/uefi-and-installers.md](guide/uefi-and-installers.md): boot a disk through UEFI, install Debian or Fedora from an ISO.
- [guide/running.md](guide/running.md): what natemu prints, exit statuses, a stuck guest (Ctrl-T, watchdog), port forwarding to the guest.
- [guide/viewer.md](guide/viewer.md): the display viewer.

## Design
- [design/arm64-execution-abi.md](design/arm64-execution-abi.md): the September ABI draft the execution mode grew from (historical; the code is the contract).
- [design/boot.md](design/boot.md): direct Linux boot, firmware mode, UEFI/OVMF, persistent variables.
- [design/decisions.md](design/decisions.md): owner rulings in force, accepted deviations from x86, the CPU presented, parked work.
- [design/devices.md](design/devices.md): PCI, virtio, disks and qcow2, network, console, display, PS/2, control API internals.
- [design/floating-point.md](design/floating-point.md): x87 and SSE deviations, accurate-mode mechanism, open items.
- [design/interpreter.md](design/interpreter.md): the boot-time 16/32-bit interpreter: forms, stops, mode transitions.
- [design/interrupts-smp.md](design/interrupts-smp.md): interrupt controllers, boundary delivery, INIT/SIPI, vCPU limits, memory ordering.
- [design/memory.md](design/memory.md): shadow paging, page currency, PCID, mapped device memory, open items.
- [design/overview.md](design/overview.md): the whole system in a page, with a link per subsystem.
- [design/translation.md](design/translation.md): how x86 code becomes ARM64 blocks: fexc, admission, the unified code store, dispatch, 32-bit code.

## Development
- [dev/benchmarks.md](dev/benchmarks.md): the latest benchmark numbers.
- [dev/el0-sampler.md](dev/el0-sampler.md): contract of the EL0 sampler cases.
- [dev/fexc-compile-cost.md](dev/fexc-compile-cost.md): method for measuring fexc compile cost.
- [dev/interp-cases.md](dev/interp-cases.md): contract of the tests/interp per-instruction cases.
- [dev/orchestration.md](dev/orchestration.md): how an agent drives a goal through other agents (`/orchestrate`, in Claude Code).
- [dev/real-code-suites.md](dev/real-code-suites.md): contract of the kvm-unit-tests and OVMF suites.
- [dev/retrospectives/README.md](dev/retrospectives/README.md): how to write error and learning records.
- [dev/retrospectives/track03-architecture-drift.md](dev/retrospectives/track03-architecture-drift.md): learning record: architecture framing drift.
- [dev/retrospectives/track03-decision-displacement.md](dev/retrospectives/track03-decision-displacement.md): learning record: decision displacement.
- [dev/retrospectives/track03-handoff-checkpoint-pc.md](dev/retrospectives/track03-handoff-checkpoint-pc.md): learning record: handoff checkpoint PC.
- [dev/testing.md](dev/testing.md): how to run the tests.
- [dev/u-baselines.md](dev/u-baselines.md): stored benchmark baselines and noise to reuse.
- [dev/workflow.md](dev/workflow.md): how plans, reviews and findings are done.

## Work in flight
Pages not yet confirmed or retired; treat as unreviewed.
- [work/amx-sme-avx-candidates.md](work/amx-sme-avx-candidates.md): AMX/SME/AVX lowering candidates (uncertain).
- [work/contracts.md](work/contracts.md): contract inventory (uncertain).
- [work/correctness-backlog.md](work/correctness-backlog.md): CPU/RAM correctness backlog (uncertain).
- [work/flag-words-plan.md](work/flag-words-plan.md): parked flag-words design (uncertain).
- [work/flush-policy-plan.md](work/flush-policy-plan.md): parked flush-policy design (uncertain).
- [work/frame-keyed-plan.md](work/frame-keyed-plan.md): frame-keyed user code design, not built (uncertain).
- [work/m2-x87-int64-survey.md](work/m2-x87-int64-survey.md): x87 64-bit integer copy survey, awaiting owner.
- [work/perf-findings-2026-12.md](work/perf-findings-2026-12.md): December 2026 performance findings and leads.
- [work/programs.md](work/programs.md): October program inventory of the validation suite (uncertain).
- [work/questions.md](work/questions.md): open questions.
- [work/root-retention-plan.md](work/root-retention-plan.md): parked CR3 root retention plan (no Speedometer gain).
- [work/shadow-fault-cost.md](work/shadow-fault-cost.md): December 1 shadow fault cost experiment and leads.
- [work/test-migration-findings.md](work/test-migration-findings.md): open bugs from the test migration.
- [work/web-perf-directions-2026-12.md](work/web-perf-directions-2026-12.md): December 2026 web performance directions and Direction-2 execution record.

## Roadmap
- [roadmap.md](roadmap.md): what comes next.

## Retired pages
- [retired.md](retired.md): pages that left the repository, and the commit that still has them.

## Plans and specs
New work's design specs and implementation plans go in `superpowers/specs/` and `superpowers/plans/` under `docs/` (created with the first one); they are
retired (listed in retired.md) when the work lands.
- [superpowers/plans/2026-12-12-tier0-only-migration-plan.md](superpowers/plans/2026-12-12-tier0-only-migration-plan.md): Step 1 clean EL1 Tier-0-only migration plan (no promotion).
- [Tier-0 promotion implementation plan](superpowers/plans/2026-12-13-promotion-foundation.md) covers the first end-to-end build, M4 comparison and SMP checks.
- [Promotion in the unified code store](superpowers/specs/2026-12-13-promotion-foundation.md) proposes promotion of absolute and shared PIC entries and a future compiler contract for multiblock execution and precise stops.
