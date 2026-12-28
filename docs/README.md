# Documentation map

Every page, one line each. Keep each section sorted; add a page as one line.

## Guide
- [guide/configuration.md](guide/configuration.md): the VM configuration file.
- [guide/control-api.md](guide/control-api.md): control API client reference.
- [guide/floating-point.md](guide/floating-point.md): fast vs accurate floating-point mode, M1/M2 vs M4.
- [guide/graphics.md](guide/graphics.md): 3D on the Mac's GPU: turning it on, setting up a Linux guest, what works.
- [guide/performance.md](guide/performance.md): what speed to expect, Meltdown mitigations.
- [guide/running.md](guide/running.md): what natemu prints, exit statuses, a stuck guest (Ctrl-T, watchdog), port forwarding to the guest.
- [guide/setup.md](guide/setup.md): set up natemu, change workspace settings and update the build.
- [guide/uefi-and-installers.md](guide/uefi-and-installers.md): install Windows or Linux, set up networking and fix boot problems.
- [guide/viewer.md](guide/viewer.md): the display viewer.
- [guide/vms.md](guide/vms.md): create, start and edit virtual machines with the wizard or command line.
- [guide/windows-3d.md](guide/windows-3d.md): 3D in Windows 10 and Windows 7: choosing and building the parts, the VM, installing and updating the driver.

## Design
- [design/arm64-execution-abi.md](design/arm64-execution-abi.md): the September ABI draft the execution mode grew from (historical; the code is the contract).
- [design/boot.md](design/boot.md): direct Linux boot, firmware mode, UEFI/OVMF, persistent variables.
- [design/decisions.md](design/decisions.md): owner rulings in force, accepted deviations from x86, the CPU presented, parked work.
- [design/devices.md](design/devices.md): PCI, virtio, disks and qcow2, network, console, display, PS/2, control API internals.
- [design/floating-point.md](design/floating-point.md): x87 and SSE deviations, accurate-mode mechanism, open items.
- [design/interpreter.md](design/interpreter.md): the boot-time 16/32-bit interpreter: forms, stops, mode transitions.
- [design/interrupts-smp.md](design/interrupts-smp.md): interrupt controllers, boundary delivery, INIT/SIPI, vCPU limits, memory ordering.
- [design/memory.md](design/memory.md): shadow paging, page currency, PCID, mapped and live device memory, open items.
- [design/overview.md](design/overview.md): the whole system in a page, with a link per subsystem.
- [design/translation.md](design/translation.md): how x86 code becomes ARM64 blocks: fexc, admission, the unified code store, dispatch, 32-bit code, EL1 Tier-0, promotion and Variant C regions.
- [design/windows-3d-driver.md](design/windows-3d-driver.md): the Windows drivers for Neptune and Venera: how the discs are built, versions, the installer.

## Development
- [dev/benchmarks.md](dev/benchmarks.md): the latest benchmark numbers.
- [dev/el0-sampler.md](dev/el0-sampler.md): contract of the EL0 sampler cases.
- [dev/fexc-compile-cost.md](dev/fexc-compile-cost.md): method for measuring fexc compile cost.
- [dev/interp-cases.md](dev/interp-cases.md): contract of the tests/interp per-instruction cases.
- [dev/microbenchmarks.md](dev/microbenchmarks.md): diagnostic and synthetic microbenchmark numbers.
- [dev/orchestration.md](dev/orchestration.md): how an agent drives a goal through other agents (`/orchestrate`, in Claude Code).
- [dev/real-code-suites.md](dev/real-code-suites.md): contract of the kvm-unit-tests and OVMF suites.
- [dev/retrospectives/README.md](dev/retrospectives/README.md): how to write error and learning records.
- [dev/retrospectives/track03-architecture-drift.md](dev/retrospectives/track03-architecture-drift.md): learning record: architecture framing drift.
- [dev/retrospectives/track03-decision-displacement.md](dev/retrospectives/track03-decision-displacement.md): learning record: decision displacement.
- [dev/retrospectives/track03-handoff-checkpoint-pc.md](dev/retrospectives/track03-handoff-checkpoint-pc.md): learning record: handoff checkpoint PC.
- [dev/testing.md](dev/testing.md): how to run and write the tests.
- [dev/u-baselines.md](dev/u-baselines.md): stored benchmark baselines and noise to reuse.
- [dev/workflow.md](dev/workflow.md): how plans, reviews and findings are done.

## Work in flight
Pages not yet confirmed or retired; treat as unreviewed.
- [work/address-space-switching.md](work/address-space-switching.md): CR3 switching, HVF and ASID experiments on M4 and M2 Max, Linux and Windows findings, and open design choices.
- [work/assessment-2026-12-24.md](work/assessment-2026-12-24.md): what the December 24 assessment of the core found, reproduced or read; nothing fixed.
- [work/batched-programs.md](work/batched-programs.md): proposal to run many small test programs in one natemu-host process.
- [work/code-cache-lifecycle.md](work/code-cache-lifecycle.md): draft code store requirements for retention, safe reclamation and performance under pressure.
- [work/flush-policy-plan.md](work/flush-policy-plan.md): parked flush-policy design (uncertain).
- [work/frame-keyed-plan.md](work/frame-keyed-plan.md): frame-keyed user code design, not built (uncertain).
- [work/m2-x87-int64-survey.md](work/m2-x87-int64-survey.md): x87 64-bit integer copy survey, awaiting owner.
- [work/multiblock-v2-findings-2026-12.md](work/multiblock-v2-findings-2026-12.md): December 2026 Stage 1 hot-page promotion and Stage 2 Variant C experimental findings.
- [work/questions.md](work/questions.md): open questions.
- [work/root-retention-plan.md](work/root-retention-plan.md): parked CR3 root retention plan (no Speedometer gain).
- [work/shadow-fault-cost.md](work/shadow-fault-cost.md): December 1 shadow fault cost experiment and leads.
- [work/test-migration-findings.md](work/test-migration-findings.md): open bugs, flaky causes and later improvements from the test migrations.
- [Windows performance investigation](work/windows-performance.md) covers desktop pacing, CR3 refills, application startup and CPU workloads on the M2 Max.

## Roadmap
- [roadmap.md](roadmap.md): what comes next.

## Retired pages
- [retired.md](retired.md): pages that left the repository, and the commit that still has them.

## Plans and specs
New work's design specs and implementation plans go in `superpowers/specs/` and `superpowers/plans/` under `docs/` (created with the first one); they are
retired (listed in retired.md) when the work lands.
- [Multiblock optimization implementation plan](superpowers/plans/2026-12-14-multiblock-optimization-plan.md) starts with ordinary promotion, compares five loop variants and integrates the selected approach.
- [Multiblock optimization for promoted code](superpowers/specs/2026-12-14-multiblock-optimization-design.md) compares five loop variants before choosing a compiler and recovery design for Step 3.
- [Multiblock optimization amendment (hot-page tiering + Variant C)](superpowers/specs/2026-12-15-multiblock-optimization-amendment.md): Phase 1–4 evidence on why the December 14 design fell short on web/desktop, offline rate/page sizing data, and the proposed two-stage redesign.
