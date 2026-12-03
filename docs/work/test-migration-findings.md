# Open findings from the test migration (November 2026)

Suspected natemu bugs and unfinished checks that the migration of every test to the framework (docs/dev/testing.md)
turned up. Each was seen once or intermittently and is not settled; the known-bugs files under `tests/` hold the ones the
framework tracks. Reference errors found in the same work are in docs/dev/workflow.md. The rest of the page (litmus
campaign, QEMU against the AMD box, fixed test defects) is retired.

## natemu: suspected bugs

| Step / case | Host | Observed | Reproduce |
| --- | --- | --- | --- |
| RCPPS/RCPSS/RSQRTPS/RSQRTSS on SDM-fixed inputs: i8 `i8-forms-057`; i8b `i8-forms-031`, `i8-random-097`, `-103`, `-111` (fp family, both FP modes where not excluded) | M2 Max | natemu returns QEMU's correctly rounded value where the SDM fixes the result: a denormal source gives a finite number (RSQRT of 0x00000001 gives 0x64b504f3, RCP of 0x0000004e gives 0x7f7fffff) where the SDM treats it as 0.0 and gives infinity, and RCP of 0x7f7fffff gives the denormal 0x00200001 where the SDM flushes the tiny result to 0.0. The Ryzen follows the SDM in all of them. Found by the approximation judge (tools/models/afp_fp/approx.py); the hardcoded `approx-special` test (tools/run_approx_special.py) adds RSQRT of a negative denormal, which gives the default NaN where the SDM gives -infinity (both modes). **Fixed** in 124f9003 (branch `claude/rcp-rsqrt-sdm-fc43e0`): integer words around FEX's exact op in the fexc shim (tools/fexc/shim/fexc_sites.inc, FexcApproxScalar) give the SDM's results in both FP modes, with and without AFP and under every DAZ/FTZ/rounding control; `approx-special` also runs every form with one register as source and destination, and the known-bug entry `rcp-rsqrt-sdm-fixed-results` is gone. Cost on the M2 Max: about 2 ns more per RCPPS (14.4 to 16.5 ns in a dependent chain, most of it the FPSR save/restore that was already there); the guest benchmarks `cray`, `cray-strict` and `avx` (x264, the only one with RCP: 4 sites) are unchanged within noise (testkit bench tier, two runs each). | `tools/natemu-test run tests/fp --fresh -k "i8-forms-057 or i8-forms-031 or i8-random-097 or i8-random-103 or i8-random-111"` |
| `i8-faults-m2a`, case `chain3-movaps-mis` | M2 Max (no AFP), accurate FP | "cut run did not reach its hlt: watchdog resident pc=0x8000400cf210 shadows_asked=[] retries=0"; xmm and ymmh changed at the fault. 845 of 846 cases pass. | `NATEMU_FP=accurate tools/with-env python3 tools/run_i8_faults.py --fexc FEXC --out OUT` (the step's argv in tools/run_suite.py) |

The same stop, "watchdog resident pc=0x8000400cf210 shadows_asked=[] retries=0", before the guest reached its code page
(0x100000 not accessed), failed four fp cases on the M3 (AFP), accurate FP, while a campaign smoke run shared its four
performance cores (load average about 30): `i8-addr-05`, `i8-random-040`, `i8-flags-29` and `i8-forms-053`, all
`[afp=True,fp=accurate,max_block=0]` (run 20261119-014037-fecb; 2,966 passed). All four passed at once on the idle M3
(run 20261119-020538-6ffe).

Load-sensitive, not settled as bugs: both failed only while several agents loaded the M2 Max, and both passed on the first
attempt in the full gate on the idle machine (run 20261118-045129-009e). A test that needs an idle machine should say
so in its claims; whether either also hides a missing natemu path is open.

- `kicks` (`run_slice3_vm.py kicks --kicks 1000 --cpus 1 2 4`), check `adversarial`: "no stop at ['resident']" (once
  also 'rearms'): the per-place stop counter for `resident` stayed 0 (entry 14,550, exit 19,361, irq_sgis 28,678). Failed
  in every seeding attempt (4 of 4, plus 2 earlier), passed on the rerun of the locked run. The case holds an exclusive
  claim, but other agents' QEMU reference containers and builds ran outside the scheduler. The check needs a peer's
  doorbell pending exactly as a vCPU enters the resident; with `--reps 1` it gets two multi-vCPU runs.
  On November 19 it passed in two full gates on the M2 Max (runs 20261119-010547-87de and 20261119-014037-79f5), then
  failed in the next one (20261119-021407-57b8, with Spotlight's mds at 48%) and on three reruns on the idle machine,
  at the head under test and at the earlier head where it had passed: stop counts 'resident' 0 and 'rearms' 0 over
  18,459 stops. Recorded as the known bug `kicks-adversarial-no-resident-stop` (tests/smp/known-bugs.toml): it keeps
  running and reports `known-bug-passed` when it passes.
- `rust` unit tests, `virtio::block::tests::abandoned_blocked_worker_retains_only_owned_resources_until_it_retires`:
  "called `Result::unwrap()` on an `Err` value: Timeout" at crates/host/src/virtio/block.rs:2158, the test's 1 s wait
  for the abandoned worker to retire, in the gate of run 20261119-031719-c15f (M2 Max, 4.2 units at once). The suite
  passed alone twice right after (786 passed) and in the three gates before. Known bug
  `block-abandoned-worker-retire-timeout` (tests/unit/known-bugs.toml).
- `r1a`, program `r1-serial`: its TSC-masked answer differed from the locked one in the gate of run
  20261119-040602-88e4 (repetition 2 at block size None, and at max-block 1) and once in 17 runs of r1a alone on the
  idle M2 Max (run 20261119-045238-dc5d, block size None); every other r1 program and repetition passed. r1a runs in an
  exclusive window, so other VMs do not explain it. What differs is not known: the lock keeps only the hash, and
  `--diff` reseeds only programs-harness cases. Known bug `r1-serial-intermittent` (tests/system/known-bugs.toml).
- `l4b`, case `cases/frozen` (a 100 µs PIT/IRR window over 20,000 trials): "reached rbx=1, want 0" on both attempts of
  one seeding run with all 8 performance cores busy; passed in the other seeding run and in the locked run.

## M1 performance check, set D not run (November 18)

`m1-perf` (tests/bench, `tools/run_m1_perf.py full`, every input built on the M2 Max) ran once, 1 h 04 min. Set A
(baseline `ecec5d77` against the current build, raw disk, 5 against 5): PASS, aim met, geometric mean 1.00 (1.02
uncorrected), every job inside its noise. Set B (raw against preallocated qcow2): PASS, aim met, 1.00 (1.04). Set C
(overlay, reported only): 0.995 (1.02); precondition/bw 0.949 is outside its 4.3% noise, fsync-4k-q1/fsynclat 0.769
inside its 52%. Set D (IO5) has no numbers: the raw run failed on a framework bug (a read-only clone of the IO5
inputs, fixed), the overlay run on the guest's CPython `test_timerfd_ns_TFD_TIMER_ABSTIME` (1.28 ms against 1 ms, the
timing-sensitive timerfd case; every disk check passed). The verdict reads FAIL for those two runs only. Not rerun
(30 min of exclusive machine time); the case resumes from its kept results folder, so finishing D runs only those two.

## CPython timerfd on the M3

- CPython's timerfd cases on the M3 (same smoke run, cpyb part-0 at 4 vCPUs): `test_timerfd_TFD_TIMER_ABSTIME`,
  `_initval` and `_ns_TFD_TIMER_ABSTIME` failed on both boots (the second also `_interval`), so the flaky entry does
  not cover it and the case fails. The assertion allows under 1 ms between arming and reading the timer; on the
  M3's four performance cores, with four vCPUs, that margin is not met. Timing of natemu under load, not settled as a
  bug; the flaky entry came from M2 Max runs where a timerfd case failed on one boot only (e905c405).
