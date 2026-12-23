# Test drivers: the migration plan

How every test script moves to [the design](../superpowers/specs/2026-12-02-test-drivers-design.md). Work in flight:
this page goes when the last script has moved. Sizes and defects come from an inventory of 131 scripts made by reading,
December 22, 2026.

## 1. One sweep

The owner, December 22: "no middle state, like a full sweep". `main` goes from all old to all new in one landing: every
script is a driver and the old harnesses are gone. Until then the work lives on one integration branch, and nothing is
built only to serve a half-moved suite.

1. **A throwaway trial: done, December 22.** `run_slice1_faults`, `run_stop` (`rep-entry`, `d5-guard`) and one sub-case of
   `run_io_coverage` fit the driver class, and old and new were shown equal on real and on damaged results. The proof was
   too weak to catch a loosened judge; section 8 of the design now says what it takes. Not shown: K1 programs whose judge
   starts further runs, and boots that are driven through the console, the control socket or the network.
2. **Foundations,** on the integration branch: the driver, `ctx`, `checks.lock`, the run loop, `testkit/settings.py`,
   the outcome `flaky`, the known-bug message, declared builds, records, metrics and the commands of section 7 of the
   design. Also: `status` names the test and its expected end; an unknown test name is refused when a run is submitted,
   with the closest names; one page of everyday commands before the reference in `docs/dev/testing.md`. The shared
   libraries (`ref.py`, `answers.py`, `tests/lib`, `smp.py`, `run_slice3_vm`, the input recipes, `tools/bench/run.py`,
   `sample_report`) are split.
3. **First wave,** in parallel, one script of each hard kind; nothing else starts until it has settled the two points the
   trial left open: `run_slice1_faults`; `run_stop` with `run_k1`;
   `run_io_coverage`; `run_desktop`; `verify_precision`. The `ctx` list is frozen after it.
4. **Everything else,** all batches of section 3 in parallel, each with its defects (section 4) fixed first, in their
   own commits.
5. **The old path is deleted** (section 6), the gate runs on the final commit, an independent review reads the whole,
   the owner approves, and it lands.

After the landing: flaky causes still open, long tests, the measurement of Tier-0 and promotion, then section 7. The two
natemu-host fixes on `run-program-teardown` change natemu, so they land by themselves, with their own gate. Batching
small programs in one process is [separate](batched-programs.md).

## 2. Rules while it runs

- **The old form stays available for the proof** as a checkout of the commit the branch started from, with recording
  added.
- **`main` keeps moving.** It is merged into the branch at least at each step above. A test changed on `main` after its
  script moved is carried over by the script's converter, and the proof repeated. For the last step, from the start of
  the gate to the landing, nobody else changes `tests/` or `testkit/`; the owner is asked before that pause begins.
- Each script is still converted, proven and reviewed by itself: author and reviewer are different agents, and each swap
  is one commit that can be reverted alone. One landing does not mean one big unproven change.
- If a script cannot be shown equal, the landing waits for it. It is not left behind in the old form.
- Each agent that runs tests on another Mac has its own checkout and scratch folder there; two collided in the trial.
- One owner per shared file: one integrator per family (`family.toml`, locks, `known-bugs.toml`), one for the input
  recipes, one for the framework, who also takes over `tests/lib` and `tools/reference`.
- Module globals (`set_ram` in m2, `EXPECT_STOP` in k1, replaced functions in i9, options in `check_sites`) become
  arguments in the split; each batch runs once in reversed order.
- The `units` harness learns to list test files and declared builds, before batch K. That also puts `testkit/tests` into
  every run: no tier runs them today, and two were failing on `main` unnoticed.

## 3. Batches

Of the examples in the last column, those that lose coverage or can pass wrongly are fixed already (section 4).

| Batch | Order inside | Defects to fix first (examples) |
| --- | --- | --- |
| A faults | i8, then i9, i10, maskmovq; i6, i6b; slice2; the rest free | duplicate names in i6 and i9; XADD's register result unchecked |
| B K1 group | k1, k2; pic, s4a, k1_reference, fault_around_mutations | pic's forge modes ignore crashes; s4a writes no results |
| C paging | u4, pcid, cpu_model, pcid_mutations | a missing counter becomes a skip; 5 stale patterns |
| D delivery | x3, l4a, then l4b, r1; x1, x4, l3, s4, i5b, initsipi, promotion, tier0, mapped, m3 | l4b loses a failed run and passes without deliveries; r1 counts a crash as a caught negative; l3 `f3-in` passes on any error |
| E other system | m1, m2, cpu_forms, icebp, frame_alias, frame_randomization, instruction_gaps, nostop, shadow_pool | `--only` matching nothing passes |
| F smp | modes, capacity, capacity_apic, vector tests, compat_kvm | the flow corpus is silently missing; coherence failures carry another name |
| G boot, diag | fwboot, then fw_install; the rest free | fw_install accepts a crash as "no login"; ovmf dies on a timeout; fwboot ignores a failed cache fill |
| H io programs | io_windows, then window_cases, pending_compiler, virtio_net; virtio_lifecycle, then lifecycle_stress; quiet, then stress | `must_fail` accepts any error |
| I io Linux | virtio_rng, net_linux; virtio_block, fio_admission, fio_baselines, io_matrix, io_soak; serial_stress | CPU-time checks that cannot fail |
| J devices | platform, control; then display, audio, console | platform does not refuse kernel BUG lines |
| K static, fexc | check_sites, scan_skips; the rest free | scan_skips only counts refused forms; smoke.py judges nothing |
| L bench | io5, guest_userland; web_tooling; the rest | `run_natemu` prints a ratio to QEMU times typed in from an old run, on any machine: the constants, the column and the stored field go; QEMU controls use Homebrew's build |
| M interp, fp | free | approx_special accepts any NaN |

B and C share names through `run_u4`; those names stay until B has landed. `run_virtio_net`, `run_virtio_lifecycle` and
`run_net_linux` go early in their batches (files beside a program; a fixed port, 15201, which becomes a free one).
Before the fan-out the batches are checked against every `argv`, so that no script is left out. The two mutation scripts
become cases outside gate and smoke, run after B and C and at the end. Their patterns match today's sources again (a unit
test keeps it so), and a mutation counts as caught only if the named check fails.

## 4. Defects

By reading, 109 defects were confirmed, 59 of which weaken a test: 17 lose coverage, 42 can pass wrongly. None was
reproduced. They are fixed on the integration branch, before their script moves, those that can pass wrongly first, each
fix with a check shown to fail. If a test turns red, the commit says whether natemu or the test was wrong and how that
was shown.

The defects that lose coverage or can pass wrongly are fixed on the integration branch, one commit each. Left: the 454
cases of `tests/lib/run_i5a_faults.py` and the guests of `run_virtio_rng` and `run_virtio_block`, which no case runs (to be
decided), and the two mutation scripts, which are not cases yet. The defects of other kinds (a wrong name or report,
clean-up, timing) are fixed as each script moves.

**Failures seen on December 22, not looked into yet.** The gate at the end judges them; none has an entry as a known bug:

| Check | What it said | On the commit the branch started from |
| --- | --- | --- |
| `cpyt/part-5`, `cpyb/part-0`: `test_os` | `TimerfdTests.test_timerfd_TFD_TIMER_ABSTIME fail` in both boots | the same; the verdict then was `flaky`, which passed |
| `ltp/part-3`: `clock_gettime03` | `TBROK: Failed to close FILE '/proc/self/timens_offsets': ERANGE (34)` | the same |
| `ltp/part-0`: `prctl10`, once | `TFAIL: rdtsc works incorrectly`: two reads gave the same value, on a busy Mac | passed |
| `system/shared-stop-d5`, once | `spurious guard: irqs=0 merged=0 stops_entry=0 oh=354` | failed too, in another sub-check (`step-dispatch-merge`) |
| `io/io-coverage-pci`: `fs-full`, once | `write: file contents differ` (a data check) | passed |

## 5. Flaky and long tests

The 14 cases with a rerun on `main` (each entry left now gives its reason, in `rerun = "..."`):

| Family | Cases |
| --- | --- |
| boot, io | `boot-smoke`; `virtio-lifecycle-timed`, `io-pending-compiler` |
| smp | `vector-split-smp`, `kicks`, `contain` |
| system | `k2-cost`, `k2-sysfast`, `x3-timers`, `x3-stress`, `k1-c4`, `l4a-stress`, `l4b`, `m2-litmus-cost` |

An independent investigation (reading only, December 22) found shared causes and these fixes:

- **Can leave the list now, once the runs under load have shown it:** `x3-stress`, `l4a-stress` (a start-up race, fixed
  since), `boot-smoke`, `vector-split-smp` (must first prove that the vCPUs overlapped), `contain` (its cause was fixed
  in 3ae96537).
- **Done on this branch:** `k1-c4`. Its failing program, `link-full`, was deleted in ecf8c6a7; it runs on four cores,
  without a rerun, and passed first time in both runs beside `k1-c3`. The gate still has to show it under full load.
  `k2-cost`: its times are only printed; what it judges, that each loop ends and how often it is decoded, does not depend
  on them. 12 are left.
- **After a fix or an experiment:** `io-pending-compiler`, `kicks`, `m2-litmus-cost`, `virtio-lifecycle-timed`,
  `k2-sysfast`, `x3-timers`, `l4b`.
- **Shared pieces:** one timer judge that uses the guest's own records, not wall time; a recorder of host pauses, tried
  in an experiment first; claimed cores checked against vCPUs times VMs; a known-bug entry that matches its failure
  message.
- **Possible natemu defects** found on the way are tracked apart from this work and never excused by a looser check.

**Long tests.** 137 recorded cases take 100 s or more, 62 of them in the gate (197 of its 337 recorded minutes). Each is
handled after its script's swap, so that the swap's proof stays exact. Savings that the investigation marked as needing
a proof keep that status; the eight it rejected stay rejected.

## 6. Removed at the end

- **Harnesses:** `testkit/harness/runner.py` and `bench.py` (their launch and platform rules and `--diff` move first);
  `tests/boot/built_inputs.py`'s `Runner`; `tests/bench/census_harness.py`; `tests/bench/fw_boot.py`.
- **Script plumbing:** `testkit/program_harness.py`'s options, build and command helpers; `testkit.inputs.root()`;
  `tools/raw_root.py`; `tests/lib/shard.py`; `tests/lib/testenv.py` (the framework sets the import paths);
  `testkit/boot_timing.py`, once sessions time boots; the signed copy into `target/` (`install_signed`, `build_lock`).
- **Results:** `from_failures`, `from_report`, `from_groups`, `from_rows`, `from_entries`, `from_errors`,
  `program_cases` and `_unique` in `testkit/results.py`; `per_case`; `judge` and `judge_on_zero` with
  `tests/io/judges.py`; each benchmark's own file format (`bench.jsonl`, `boots.jsonl`, `fwboot.json`,
  `result.json` as a number store).
- **Builds inside cases:** none are left under `tests/` (the case names them in `uses`). Still in unit tests and
  benchmarks: `cargo test` and small C programs in `tools/fexc/test_*.py`, and `tools/bench/build_bench.py`'s model.
- **Environment variables** scripts or runs use as options: `NATEMU_PREBUILT`, `NATEMU_VM_LOCK_HELD`, `NATEMU_RAW_ROOT`,
  `NATEMU_STATE_ROOT`, `NATEMU_ANSWERS*`, `NATEMU_QEMU_*`, `NATEMU_FEX_ASM`, `NATEMU_K1_SUBRUN`, `NATEMU_TEST_SAMPLE`,
  `NATEMU_TEST_GUEST_STATE_ALIAS`, `NATEMU_X86_HOST`, `TESTKIT_BENCH_AT`,
  `TESTKIT_SEED_ANSWERS`, `TESTKIT_KEEP_OUTPUTS`. They become options
  or per-machine configuration.
- **Scripts:** `run_io_campaign.py` (its steps become cases); `tools/bench/canary.py` (replaced by `bench compare`); `upstream_tests/run_icount.py`; the linux-user half
  of `run_qemu.py`; every `main`. `admission_corpus.py` becomes a recipe. Each deletion is its own commit with the
  reason.
- **The proof's switch** in the old `execute`. Recording and damaging results stay: they show that a new check can fail.
- **Docs:** the "Runner families" part and the environment settings in `docs/dev/testing.md`; `tests/README.md`; the
  rules in AGENTS.md that name `{launch}` in an argv. The layout test then forbids `argv` in every `family.toml`.

Not dead, although no case names them: `run_virtio_block`, `run_virtio_rng`, `run_io_matrix`,
`run_fio_admission`, `run_fio_baselines`. They are libraries or recipes. Their unused modes, and 454 fault cases in
`tests/lib/run_i5a_faults.py` that never run, are decided with the long tests (section 5): conversion neither revives
nor drops them.

## 7. Open, not part of the sweep (owner, December 22: "leave them open but keep them in record")

None of these needs a change to a test or to the design's model.

- **A feature's own tests must fail when they do not reach it** (design, section 5), and nothing marks a test as a feature's
  own yet. `not reached` and `unknown` are notes, also for a profile in a matrix. No family has such a matrix today; the mark
  comes before the first one.
- **Small changes select many tests.** Any change under `crates/` selects whole families (`covers` in `family.toml`,
  `testkit/select.py`). Choosing by what a check really runs would save time and could miss something. First: compare
  such a choice with recorded full runs and see which failures it would have missed. The gate stays complete.
- **A full gate needs a second Mac when the first lacks a feature** (the M2 has no AFP). Joining two runs exists
  (`--complete`, `--with-run`); copying the run folder and starting the second run is manual. Splitting one run over
  several Macs would automate that.
- **Runs wait for each other** in one queue per Mac. In one run on December 22, 1 min 55 s of about 4 min 20 s passed
  before the first test started. Part of it is plain lack of cores; spreading work over Macs helps more than a smarter
  queue.
