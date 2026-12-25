# Open findings from the test migrations (November and December 2026)

Suspected natemu bugs and unfinished checks that the migration of every test to the framework (docs/dev/testing.md)
turned up. Each was seen once or intermittently and is not settled; the known-bugs files under `tests/` hold the ones the
framework tracks. Reference errors found in the same work are in docs/dev/workflow.md. The rest of the page (litmus
campaign, QEMU against the AMD box, fixed test defects) is retired.

## natemu: suspected bugs

| Case | Host | Observed | Reproduce |
| --- | --- | --- | --- |
| RCPPS/RCPSS/RSQRTPS/RSQRTSS on SDM-fixed inputs: i8 `i8-forms-057`; i8b `i8-forms-031`, `i8-random-097`, `-103`, `-111` (fp family, both FP modes where not excluded) | M2 Max | natemu returns QEMU's correctly rounded value where the SDM fixes the result: a denormal source gives a finite number (RSQRT of 0x00000001 gives 0x64b504f3, RCP of 0x0000004e gives 0x7f7fffff) where the SDM treats it as 0.0 and gives infinity, and RCP of 0x7f7fffff gives the denormal 0x00200001 where the SDM flushes the tiny result to 0.0. The Ryzen follows the SDM in all of them. Found by the approximation judge (tools/models/afp_fp/approx.py); the hardcoded `approx-special` test (tests/fp/run_approx_special.py) adds RSQRT of a negative denormal, which gives the default NaN where the SDM gives -infinity (both modes). **Fixed** in 124f9003 (branch `claude/rcp-rsqrt-sdm-fc43e0`): integer words around FEX's exact op in the fexc shim (tools/fexc/shim/fexc_sites.inc, FexcApproxScalar) give the SDM's results in both FP modes, with and without AFP and under every DAZ/FTZ/rounding control; `approx-special` also runs every form with one register as source and destination, and the known-bug entry `rcp-rsqrt-sdm-fixed-results` is gone. Cost on the M2 Max: about 2 ns more per RCPPS (14.4 to 16.5 ns in a dependent chain, most of it the FPSR save/restore that was already there); the guest benchmarks `cray`, `cray-strict` and `avx` (x264, the only one with RCP: 4 sites) are unchanged within noise (testkit bench tier, two runs each). | `tools/natemu-test run tests/fp --fresh -k "i8-forms-057 or i8-forms-031 or i8-random-097 or i8-random-103 or i8-random-111"` |
| `i8-faults-m2a`, case `chain3-movaps-mis` | M2 Max (no AFP), accurate FP | "cut run did not reach its hlt: watchdog resident pc=0x8000400cf210 shadows_asked=[] retries=0"; xmm and ymmh changed at the fault. 845 of 846 cases pass. | `tools/natemu-test run 'tests/faults/family.toml::i8-faults/i8-faults-m2a::chain3-movaps-mis'` |

The same stop, "watchdog resident pc=0x8000400cf210 shadows_asked=[] retries=0", before the guest reached its code page
(0x100000 not accessed), failed four fp cases on the M3 (AFP), accurate FP, while a campaign smoke run shared its four
performance cores (load average about 30): `i8-addr-05`, `i8-random-040`, `i8-flags-29` and `i8-forms-053`, all
`[afp=True,fp=accurate,max_block=0]` (run 20261119-014037-fecb; 2,966 passed). All four passed at once on the idle M3
(run 20261119-020538-6ffe).

Load-sensitive, not settled as bugs: both failed only while several agents loaded the M2 Max, and both passed on the first
attempt in the full gate on the idle machine (run 20261118-045129-009e). A test that needs an idle machine should say
so in its claims; whether either also hides a missing natemu path is open.

- `smp/kicks` (1000 kicks at 1, 2 and 4 vCPUs), check `adversarial`: "no stop at ['resident']" (once
  also 'rearms'): the per-place stop counter for `resident` stayed 0 (entry 14,550, exit 19,361, irq_sgis 28,678). Failed
  in every seeding attempt (4 of 4, plus 2 earlier), passed on the rerun of the locked run. The case holds an exclusive
  claim, but other agents' QEMU reference containers and builds ran outside the scheduler. The check needs a peer's
  doorbell pending exactly as a vCPU enters the resident; with one repetition it gets two multi-vCPU runs.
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
  exclusive window, so other VMs do not explain it. What differs is not known: the lock keeps only the hash
  (`--diff` now reruns a failed check against live QEMU). Its known-bug entry was dropped on
  November 30 (35208116), and it still fails: on the M3 Air under load in 4 of 12 runs of the old form and 3 of 12 of the
  new, idle in none of 6 each, and in two of the full runs of December 23, where it passed in the third.
- `l4b`, case `cases/frozen` (a 100 µs PIT/IRR window over 20,000 trials): "reached rbx=1, want 0" on both attempts of
  one seeding run with all 8 performance cores busy; passed in the other seeding run and in the locked run.

### A Hyper-V TLB flush is acknowledged while the target still holds an older page walk (December 23)

Open, not assigned. A correctness bug that was in main before December 23; no real crash has been linked to it.

**What goes wrong.** vCPU A walks an address and then waits. vCPU B changes the PTE and flushes by hypercall
(`HvCallFlushVirtualAddressSpace` or `List`), which returns once A has acknowledged, or at once if A is away in the host
(`flush_targets` in crates/runtime/src/execution/hv.rs skips a target for which `cache::is_host_away` holds). During or at the
end of its wait A applies the flush (`serve_in_barrier`, `finish_invalidations`), and then goes on with the walk it made before.
B has been told that the old translation is gone, and A still uses it; where A records it, nothing stays pending that would
remove it. An example that no order of the two vCPUs explains: B remaps, flushes and sets a flag; A reads the flag as set and
then runs code through the old translation. A shootdown by IPI is not affected on the fetch path: A takes the interrupt
at the next boundary, after the translation was recorded, and B waits for that.

**Reproduced: instruction fetch.** `find_from` (crates/runtime/src/execution.rs) walks the fetch address, leaves for the host's
compile, applies the flush on return (`barrier_return_host`) and then fills L1 and the code TLB from the old walk. The
flush's own doorbell usually hides it, by stopping the vCPU at the block's first word; a block that begins with a REP string is
not stopped there. The case `pcid-hv-flush-ask` (24 rounds, two vCPUs) shows it: on the Mac mini M4, without a fix, five of
its six variants failed in 6 of 6 runs and the sixth in 1 of 6. The case is not in the tree, since it would fail; it is in
commit bf6ea775 on the local branch `fix-flush-during-ask` (not pushed). It takes about 0.6 s. It has run only on an idle M4,
and it depends on timing: it waits a fixed 1 to 8 us and fails if fewer than 4 of 24 rounds hit the window. Its whole-space
variants do not check whether the old code ran during the first call, because of the data-abort case below.

**Observed once in a trace.** A data abort inside a block applies and acknowledges a pending flush (`finish_invalidations` in the
abort entry) and resumes the old block. It failed an earlier, stricter form of the case in 3 of 20 runs.

**From reading the code only, each confirmed by a second reader, none reproduced:**

| Place | Effect |
| --- | --- |
| `readable_pages` and `install_ones` (execution/mmio.rs, execution.rs): a read of an unassigned page, across `REQUEST_PAGE` | recorded: later reads return all ones, though the address now maps to RAM, until another invalidation |
| `install_with_old` and, for mapped device memory, `install_mapped` (execution.rs), across `split_wait` | recorded: a data shadow of the old frame |
| `split_lock` and `split_atomic` (execution.rs), across `split_begin` | one locked read-modify-write goes to the old frame |
| INS, MOVS from device memory and `Span::copy` (execution/ports.rs, strings.rs, segments/span.rs), across a host exit or `split_wait` | one store goes to the old frame |
| a single-step answer (`step`, `step_here`), if the code page is unmapped, rewritten and mapped again during the request | one old instruction runs |

The list is not known to be complete. The boot interpreter's use of `split_begin` was not followed.

**Tried, neither accepted.** (1) bf6ea775 compares the flush counters (`Control::epoch`, `invlpg_serial`) after each wait and walks
again. Its case then passed in 25 of 25 runs, but the review found the places above that it does not cover, and a retry in
`find_from` that has no bound while a peer flushes without pause. (2) Acknowledging only between instructions was not
built. From reading the code, one wait would deadlock under it as it stands: a vCPU that waits for all others to join a store flush barrier (`peer_flush`,
`flush_with_preclaim`), while a sender in `flush_targets` does not join it. The other waits were not worked through.

## M1 performance check, set D not run (November 18)

`m1-perf` (a case of tests/bench, since retired; every input built on the M2 Max) ran once, 1 h 04 min. Set A
(baseline `ecec5d77` against the current build, raw disk, 5 against 5): PASS, aim met, geometric mean 1.00 (1.02
uncorrected), every job inside its noise. Set B (raw against preallocated qcow2): PASS, aim met, 1.00 (1.04). Set C
(overlay, reported only): 0.995 (1.02); precondition/bw 0.949 is outside its 4.3% noise, fsync-4k-q1/fsynclat 0.769
inside its 52%. Set D (IO5) has no numbers: the raw run failed on a framework bug (a read-only clone of the IO5
inputs, fixed), the overlay run on the guest's CPython `test_timerfd_ns_TFD_TIMER_ABSTIME` (1.28 ms against 1 ms, the
timing-sensitive timerfd case; every disk check passed). The verdict reads FAIL for those two runs only. Not rerun.

## Console output lost at power-off

- `poweroff -f` drops what the guest's kernel has queued for the serial port. `public/part-18` lost its last 1,353 bytes this
  way once (M3 Air, December 23); `tools/correctness/public-init.sh` now waits for the queue, as `init` beside it does.
- `tools/bench/image/scripts/init:178` needs the same wait when that image is next rebuilt.

## CPython timerfd on the M3

- CPython's timerfd cases on the M3 (same smoke run, cpyb part-0 at 4 vCPUs): `test_timerfd_TFD_TIMER_ABSTIME`,
  `_initval` and `_ns_TFD_TIMER_ABSTIME` failed on both boots (the second also `_interval`).
- Cause (December 23): CPython 3.13.5 asks for the time left on a timer to three decimals, which is 0.5 ms (1 ms in the
  `_ns_` case), and counts the run time of the calls before the reading against it. The first case takes about 0.6 ms on
  the M3 Air, in every boot, and QEMU took 0.7 ms; the timer itself was right in every earlier measurement. Likely the
  cost of code that runs for the first time; how much of it is natemu's translation was not measured.
- CPython 3.13.6 raised the limits (gh-126112), and the image now takes that change
  (`tools/correctness/recipes/cpy/timerfd-resolution.patch`): 5 ms for the time left, 10 ms in the `_ns_` cases and for a
  timer that fires early. A timerfd case that fails now fails the run at once, with no second boot.

## Move to test drivers (December 22)

**Failures seen, not looked into yet.** None has an entry as a known bug:

| Check | What it said | On the commit the move started from |
| --- | --- | --- |
| `ltp/part-3`: `clock_gettime03` | `TBROK: Failed to close FILE '/proc/self/timens_offsets': ERANGE (34)` | the same |
| `ltp/part-0`: `prctl10`, once | `TFAIL: rdtsc works incorrectly`: two reads gave the same value, on a busy Mac | passed |
| `system/stop/shared-stop-d5` | `spurious-resume`: `spurious guard: irqs=0 merged=0 stops_entry=0 oh=354` (1 of 10 runs on the M3 Air); `step-dispatch-merge`: no stop during a step (3 of 5 on the idle Air, 0 of 5 busy) | failed too, in `step-dispatch-merge` |
| `io/io-coverage/pci`: `fs-full`, once | `write: file contents differ` (a data check) | passed |

**Flaky cases.** Each `rerun` in a `family.toml` gives its reason. An investigation by reading found:

- Can lose the rerun once runs under load have shown it: `x3-stress`, `l4a-stress`, `boot-smoke`, `contain` (causes fixed),
  `vector-split-smp` (must first prove that the vCPUs overlapped).
- Need a fix or an experiment: `io-pending-compiler`, `kicks`, `m2-litmus-cost`, `virtio-lifecycle-timed`, `k2-sysfast`,
  `x3-timers`, `l4b`.
- Shared pieces that would help: one timer judge that uses the guest's own records, not wall time; a recorder of host pauses,
  tried in an experiment first; claimed cores checked against vCPUs times VMs.

**Not run by any case:** the two mutation scripts (`tests/system/run_pcid_mutations.py`, `run_fault_around_mutations.py`), started by
hand. The 454 fault cases of `tests/lib/run_i5a_faults.py` never ran and were deleted (`git show 6d80edfb:tests/lib/run_i5a_faults.py`).

**Later improvements** (owner, December 22: "leave them open but keep them in record"):

- A feature's own tests must fail when they do not reach it. Nothing marks a test as a feature's own yet; the mark comes before
  the first family that needs it.
- Small changes select many tests: any change under `crates/` selects whole families. First compare a finer choice with recorded
  full runs and see which failures it would have missed. The gate stays complete.
- A full gate needs a second Mac when the first lacks a feature (the M2 has no AFP). Joining two runs exists (`--complete`,
  `--with-run`); copying the run folder and starting the second run is manual.
- Runs wait for each other in one queue per Mac: on December 22, 1 min 55 s of a run of about 4 min 20 s passed before its first
  test started. Part of it is lack of cores; spreading work over Macs helps more than a smarter queue.
- The Geekbench case uploads every result to a public site: keep it or drop it (owner's decision).
