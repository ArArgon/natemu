# Test drivers: the next phase of natemu's test framework (design)

December 2, 2026. Branch `test-drivers` (from `main` aa262cc9). Owner direction of December 2, 2026 is binding; the
points this spec had to decide itself are marked **[assumed]** and collected in [section 10](#10-owner-decisions-assumed).
The one open question put to the owner is marked **[owner decision]** ([section 4.7.6](#476-owner-decision-batch-mode-in-this-phase)).

Sources: the code at aa262cc9 (paths below), [testing](../../dev/testing.md) (including "Efficient tests" and "Machines and
resources"), `tests/README.md`, `AGENTS.md`, and the test-efficiency investigation of December 2 (local report
`.superpowers/sdd/mu-cleanup-reports/test-efficiency-report.md`: gate runs on the M2 Max of November 24 and of December 2
at 6f08dcbb, one narrow run on a rented M4). Its numbers are framework runs; the per-program cost split is an
experiment (one case, `i10-faults`, M4 P cores) and is called one below.

## 1. Intent, and why now

A test should be the behaviour it checks and nothing else. Today a runner case is a Python program launched with an
argv, configured through environment variables, finding its inputs by path in a shared "input root", starting its own
natemu-host or natemu processes, writing a results file in one of several shapes, and repeating, per script, the chores
every test needs. That design was right for moving 700 hand-run scripts under one framework unchanged (the November
spec's R13.2). It is wrong for what comes next: the suites grow every day, and each test pays its set-up again.

**Growth** (Dec 2 vs Nov 24 gate, M2 Max): wall 34.3 → 62.8 min (+83%); units 352 → 525; unit time 4 h 36 → 6 h 09;
runner cases declared 200 (Nov 19) → 716 (Dec 2), `system` alone 70 → 237 in 13 days. Cost: the Dec 2 gate spent 353
test-minutes on about 103,500 checks (junit results at 6f08dcbb), **about 0.20 s per check**.

**Where the time goes:**

- **Per-process set-up.** About 66,300 programs (49% of the gate's test time, 173 test-minutes) need only a clean
  guest between programs, yet each runs as Python `subprocess.run` → natemu-host → VM create → resident load →
  `fexc --serve` spawn → teardown. Measured on M4 P cores (experiment): 20 ms median, ~25 ms mean per invocation, of
  which Python spawn 1.5 ms, natemu-host start 4.2 ms, fexc start 2.9 ms, and **12-16 ms VM create/load/teardown**;
  guest execution is microseconds. The static `fexc` suite (82 test-minutes) is the same pattern: one `fexc` process per
  compile (`tools/fexc/verify_precision.py`), although fexc has a serve mode proven byte-identical
  (`tools/fexc/test_serve.py`).
- **Placement.** 87 units, 154 unit-minutes, ran on efficiency cores, where these units were 3.8-4.5x slower; the four
  longest units of the gate (11.6-13.8 min) were all on E cores. The scheduler already prefers P cores for known
  durations (`testkit/sched/policy.py` rule 5), but its slowdown factor is one ~6 s probe per Mac (about 3x on the M2
  Max) and units with no record are estimated from their suite's mean.
- **Serial windows and idle.** 18 exclusive units ran back to back for 9.0 min while cores idled; 4 of them are
  exclusive only because they build natemu in the worktree (`tests/boot/family.toml`); `unit/rust-timed` holds the
  machine 66 s for a 0.04 s wall-clock test, the rest being nextest's build and listing; `k1-c4` is exclusive because a
  kill limit was exceeded under load.
- **Smoke is not a sample.** 108 smoke runner cases cost 58.8 unit-minutes; 11 took over 60 s each (45.6 min), e.g.
  `i7-faults@1`, 3,157 programs.
- **Hand-written sharding and variants.** `faults@1..5`, `faults-1@1..5`, `i7-faults@1..2`, `fexc-precision-0..3`,
  the `-1` (block size 1) and `-m2f`/`-m2a` (AFP hidden) copies are separate TOML entries with argv.

**The chores in the code** (aa262cc9): `tests/**/*.py` is 202 files and 68,820 lines; the 98 `run_*.py` scripts are
50,376. 107 files under `tests/` parse an argv; `os.environ` appears 93 times; `subprocess.` 246 times; 48 scripts start
natemu-host through `testkit.program_harness`. The runner harness hands scripts 15 settings through the environment
(`testkit/harness/runner.py`: `NATEMU_RAW_ROOT`, `NATEMU_STATE_ROOT`, `NATEMU_ANSWERS`, `NATEMU_ANSWERS_LOCK`,
`NATEMU_ANSWERS_USED`, `NATEMU_ANSWERS_LOG`, `NATEMU_PREBUILT`, `NATEMU_VM_LOCK_HELD`, `NATEMU_QEMU_SYSTEM`,
`NATEMU_QEMU_IMG`, `NATEMU_QEMU_PIN`, `NATEMU_REFERENCE_BACKEND`, `NATEMU_FEX_ASM`, `CARGO_TARGET_DIR`, `PATH`), plus
test knobs written into argv (`env NATEMU_TEST_GUEST_STATE_ALIAS=0xffff407abcde0000 python3 ...` in 10 faults cases).
Inputs are addressed by dated paths in the input root (`{raw}/i7-corpus-20261103-01/programs.json`; 43 `{raw}` uses in
family files). Host tools are found by hard-coded Homebrew paths (`/opt/homebrew/opt/e2fsprogs/sbin` in
`tests/io/run_io5.py`, `/opt/homebrew/bin/qemu-img` in `tests/lib/io_common.py`; 20 lines in tests, tools and testkit
name `/opt/homebrew`) and fail at run time, one at a time.

The owner's rule, now in [testing](../../dev/testing.md#efficient-tests): a practice that applies to many tests belongs in
the framework. This phase makes it true in the code.

## 2. Goals, non-goals, anti-goals

**Goals**

1. A test is a Python class with a few hooks; `family.toml` names the class and gives per-case parameters, variants and
   needs. No argv, no environment variable in either direction, no subprocess or path lookup in a test.
2. Everything a selection needs is declared, collected and prepared before any VM starts; one message lists all that is
   missing and how to get it.
3. Efficiency is the framework's: batched program execution in natemu-host with a proof of isolation, fexc serve for
   compile sweeps, automatic sharding and placement from recorded durations, a framework-chosen smoke sample, multi-Mac
   splits, exclusive claims only for wall-clock checks.
4. Statistics are the framework's: `status`, `compare`, `bench compare`, `history`, all with `--json`.
5. One Python environment, managed by uv.
6. Every family converted within the phase; the argv runner harness, the input root, `tools/raw_root.py`,
   `tests/lib/testenv.py`'s bootstrap and the `NATEMU_*` test plumbing deleted at its end.
7. Find the ~50 ms of fixed host-side start-up the MU clean-up added to the `boot-natemu` benchmark.

**Non-goals**

- New tests or wider coverage; changed answers or locks (answer keys stay byte-identical, so nothing is re-seeded).
- Changing what natemu does; the batch mode is a test-driver subcommand (`crates/driver`), and the one library entry
  point it may need (a store/pool reset in `natemu::execution`) is test-only (`#[cfg(feature = "testing")]`, as
  `prepare_with_guest_state_alias` is).
- Rewriting the scheduler's core rules (`testkit/sched/policy.py`); it gets better inputs, not new policy.
- The campaign harness's verdicts (`testkit/harness/campaign.py`): it is already framework-driven and moves to the
  driver form unchanged in what it judges.
- Benchmarks across Macs; drift canary and stored baselines (`tools/bench/canary.py`) beyond what `bench compare` needs.

**Anti-goals** (each a failure of the phase, whatever it saves)

- **A weaker test.** Every case keeps checking exactly what it checks today: same sub-results, same expectations, same
  negative controls. Saving time by checking less (sampling a variant axis in the gate, dropping a probe, loosening a
  bound) is out of scope; it would be a separate, owner-approved decision.
- A long-lived second path: no family half on drivers and half on argv; no harness kept "for later".
- Chores moved from scripts into agents' discipline. If a rule is worth stating, the framework enforces it.
- A pass that came from the batch mode without its isolation proof.

## 3. Approaches considered

### 3.1 The test model

| | A. Scripts with a standard context file | B. Imported driver classes (pick) | C. Declarative cases only |
| --- | --- | --- | --- |
| What a test is | today's `run_*.py`, reading one JSON context file instead of argv and env | a class, subclass of a base driver per shape, hooks called by the framework | TOML data: commands, regexes, expected values |
| Set-up sharing | none: one process per case | per unit (hooks run in the worker), per suite (`setup`) | framework only |
| Expressiveness | full | full | cannot express judges such as `run_slice1_faults.evaluate` (fault records from prefix states) |
| Migration cost | low | high (each script's `main` dissolves) | impossible for most suites |
| Chores left in tests | argv parsing gone, but process start, results writing, path handling stay | none | none |

A keeps the process boundary that costs 1.5 ms per spawn and blocks set-up sharing, and leaves every chore except
argv in place. C would push test logic into the framework. **B**, with C's idea kept where it fits: a base driver whose
cases need only data (a Linux boot whose checks are markers) is used directly from TOML, without a subclass.

### 3.2 Batching program runs

| | What | Saves of ~25 ms per program (M4, experiment) | Risk |
| --- | --- | --- | --- |
| A. Python only | call natemu-host from the driver without a Python wrapper process | ~1.5 ms | none |
| B. One natemu-host per unit, VM rebuilt per program | drop and re-`prepare` the `Backing` per program (`hv_vm_destroy` in its `Drop`, `crates/host/src/vm.rs`); one process, its dyld and binary load paid once | ~8-9 ms (process, fexc and Python spawns) | low: `run()` already builds everything per description; process-wide statics audited (4.7.3) |
| C. VM kept, guest reset | keep the VM and resident mapping; reset RAM, vCPUs, store and pool, devices per program | most of the remaining 12-16 ms | real: needs a reset entry point in `natemu::execution`; leaks possible |
| D. Programs in one guest run | a guest loop over programs | most | changes what is checked (shared tables, warm code store, delivered faults interact): rejected |

The `natemu` CLI already runs the machine again in one process after a guest reset (`crates/cli/src/main.rs`, `boot()`
loops over `run()`: "Everything of the run is gone when this returns"), so B follows an existing pattern. **Pick: B,
then C behind the same protocol**, C landing only when the reset check (4.7.4) passes over every corpus and its gain is
measured. D is out.

## 4. The design

### 4.1 Two levels of drivers

Base drivers live in `testkit/drivers/`, one per shape. Test-specific drivers subclass them in the family folder (or
`tests/lib` when shared) and override hooks. The framework imports and calls them; nothing is launched as a program.

| Shape (base driver) | What the framework does | Hooks a test may override | Today |
| --- | --- | --- | --- |
| `ProgramCorpus` | builds the corpus input, expands cases, shards by recorded time, runs batches through natemu-host's batch mode, fetches answers, writes results | `cases(ctx, programs)`, `judge(ctx, case, result, answer)`, `suite_checks(ctx)` | `testkit/harness/programs.py`; 48 scripts on `program_harness` (faults, system, smp, interp) |
| `LinuxBoot` | builds the guest files, starts natemu per boot from the case's launch, captures serial, enforces timeouts, refuses kernel BUG/Oops/panic lines (`testkit.results.FORBIDDEN`) | `boots(ctx, case)`, `guest_script(ctx, case)`, `check(ctx, case, boot)` | io, devices, diag, system boot cases, `boot-smoke` |
| `Session` (interactive) | a pty console, a transcript, per-step timeouts, snapshots | `steps(ctx, case, console)` (expect/send) | `run_fw_boot.py`, `run_fw_install.py`, `run_fw_shell.py`, `run_fw_gui.py` |
| `Bench` | the whole machine, platform devices off, builds at `--at REV`, per-machine records, noise | `measure(ctx, case)` → metrics | `testkit/harness/bench.py` over `tools/bench/*.py` |
| `Static` | no VM; a served fexc; sharding | `cases(ctx)`, `check(ctx, case)` | `tests/static`, `tools/fexc` checks |
| `Units` | nextest and pytest, as today | none | `testkit/harness/units.py` |
| `Campaign` | as today | `verdict` (already a function) | `testkit/harness/campaign.py` |

### 4.2 Driver API

```python
# tests/faults/slice1_faults.py
from testkit.drivers import ProgramCorpus, Requires, Case, Verdict
from testkit.programs import Program, Result

class Slice1Faults(ProgramCorpus):
    requires = Requires(inputs=['slice1'], artifacts=['natemu', 'fexc'])   # QEMU only when seeding: seed_requires

    @dataclasses.dataclass
    class Params:                    # validated at collection: an unknown or mistyped key fails collection
        corpus: str = 'slice1'
        probes: bool = True
        window: bool = True
        paging: bool = True
        guest_state_alias: str | None = '0xffff407abcde0000'

    def suite_checks(self, ctx):     # once per suite and variant, not per shard (was: `shard.last`)
        ...                          # access_cells: each paging program faults at its own access in some cell

    def cases(self, ctx, programs: list[Program]):
        # today's expectations(programs, probes(...)): page mutations, paging cells, built-in probes; test logic, unchanged
        for name, run, expect in expectations(ctx, programs, ctx.params):
            yield Case(name=name, run=run, expect=expect)

    def judge(self, ctx, case, result: Result, answer) -> Verdict:
        return evaluate(case.expect, result)                       # today's evaluate(), unchanged
```

**Class attributes:** `requires` (4.5), `Params` (a dataclass; per-case `params` in TOML must fit it), `kind`
(deterministic | judged | bench | units: from the base, today's `kind` key), `fresh` (4.7.5: `None` or a reason class),
`answers` (whether the suite looks up locked answers).

**Lifecycle** (all in today's worker subprocess per unit, `testkit/runloop.py`):

1. *Collection* (controller): load `family.toml`, import the class (`tests.<family>.<module>`; `tests/` becomes a
   package, so no `sys.path` bootstrap line), validate `params`, expand variants, gather `requires`.
2. *Preparation* (controller, before any VM): every requirement of the selection (4.5).
3. *Expansion and units* (controller): call `cases()` on the prepared inputs (corpus and static drivers), giving each
   case its node id (`-k` selects among them); pack cases into units by recorded time (4.8); claim cores; start workers.
   Today the programs harness reads its case names from the lock at collection; expansion after preparation is what
   lets a corpus be an input rather than a file the test finds.
4. *Unit* (worker): `driver = Class(); driver.setup(ctx)` once (e.g. the batch host, a prepared disk image),
   per case the shape's run hook and `judge`/`check`, `driver.teardown(ctx)`. A hook that raises fails its case with the
   exception's message, never the unit; a hang is the unit's timeout (the controller kills the worker's group, as today).
5. *Report*: the framework turns `ctx.results` into pytest results (`testkit/collect.py`'s `emit_sub`), drops a passed
   case's `ctx.out`, keeps a failed one's.

### 4.3 family.toml

```toml
[[suite]]
name = "faults"
driver = "slice1_faults.Slice1Faults"     # a module in this folder or tests/lib; a bare name is a base driver
matrix = { "engine.max_block" = [0, 1] }
params = { guest_state_alias = "0xffff407abcde0000" }

[suite.cases.slice1]                       # was faults@1..5 and faults-1@1..5
params = { corpus = "slice1" }
[suite.cases.i7]                           # was i7-faults@1..2 and i7-faults-1@1..2
params = { corpus = "i7", probes = false }
```

- Suite keys: `name`, `driver`, `params`, `matrix`, `variants` (an explicit list of variant tables where the product is
  wrong: `i5c`'s AFP-hidden-fast and AFP-hidden-accurate without AFP-real-accurate), `needs`, `smoke`, `launch` (natemu's
  launch table, as today, `testkit/launchfile.py`), `timeout`. Case keys: `params`, `launch`, `needs`, `smoke`,
  `timeout`. Gone: `argv`, `env`, `harness`, `kind`, `judge`, `builds`, `{raw}` and every path placeholder.
- A family's `rules.py` (`applies`) and `known-bugs.toml` stay as they are.
- `needs` keeps `cores`, `perf`, `mixed`, `network`, `exclusive`; `exclusive` and `perf` take a `why` whose class is
  checked: `wall-clock` (a bound in seconds is the check), `whole-machine` (the check needs every core busy, e.g. 64
  vCPUs), or `tso` (M1 efficiency cores). "Builds natemu", "timed out under load" and speed are not reasons (4.8).

### 4.4 The context object

`ctx` is the only interface a driver uses; everything else the framework does around it.

| Member | What | Replaces |
| --- | --- | --- |
| `ctx.params` | the case's `Params` instance | argv options |
| `ctx.variant` | the variant's values (`ctx.variant['engine.fp']`) | `--max-block`, `-m2f` copies |
| `ctx.launch` | a `LaunchFile` rendered from the suite's and case's tables, the variant and placement (hidden features), with `engine.compile_cache` set; a driver edits a copy | `--launch {launch}` |
| `ctx.natemu(launch=None, name=...)` | a `Natemu` session (`testkit/launch.py`): `start`, `stop`, `wait_for`, `console` (pty), `serial()`, `stop_reason`, `exit_status`; its files under `ctx.out/name` | `{natemu_stub}`, `Natemu(a.natemu, ...)` |
| `ctx.programs()` | the batch client (4.7): `run(description, **options) → Result`; `fresh=True` for a one-shot process | `program_harness.command` + `subprocess.run` |
| `ctx.tool(name)` | a declared host tool (4.5): `ctx.tool('e2fsprogs').bin('mke2fs')` | `/opt/homebrew/...`, `shutil.which` |
| `ctx.input(name)` | a declared input's cache entry (corpus, image, kernel) | `RAW_ROOT / 'io3-block-20261108-01/...'` |
| `ctx.artifact(name)` | a build of this repository: `natemu`, `fexc`, `runtime-perf`, `runtime-page-study`, `host-io-hooks`, `fexc@base` | `{natemu_host}`, `{fexc_base}`, scripts running `cargo build` themselves (`tests/system/run_k1.py`) |
| `ctx.fexc()` | a served compiler (`fexc --serve`) for static drivers | one `fexc` process per compile |
| `ctx.out` | the case's folder | `--out {out}` |
| `ctx.results` | `testkit.results.Results`, the one format | `results.json` in six shapes (`from_groups`, `from_report`, ...) |
| `ctx.answers` | locked reference answers: `get(key)`, `view(...)`, `derive(...)`; seeding, locked and live modes are the framework's | `NATEMU_ANSWERS*`, `ANSWER-MISSING` exit codes |
| `ctx.log` | the case's log | `print` |
| `ctx.deadline` | the case's time budget | per-script `--timeout` |

`tools/reference/answers.py` today reads its mode from `NATEMU_ANSWERS` and is called deep inside test logic
(`answers.view`, `answers.derive` in `tests/faults/run_slice1_faults.py`). It becomes an `Answers` object with the same
key scheme; the framework sets the current one for the duration of a case in a `contextvars.ContextVar` that only
`answers.py` reads, so deep helpers keep their call sites **[assumed]**. Drivers use `ctx.answers`.

Framework user settings that are environment variables today (`TESTKIT_SEED_ANSWERS`, `TESTKIT_BENCH_AT`,
`TESTKIT_BENCH_VCPUS`, `TESTKIT_PART_ARGS`, `TESTKIT_KEEP_OUTPUTS`, `NATEMU_X86_HOST`, `NATEMU_TEST_E_SLOWDOWN`,
`NATEMU_TEST_CACHE_CAP`) become command options (`natemu-test seed`, `run --at REV`, `run --param vcpus=4`, `run
--keep-outputs`) or per-machine configuration (`config.toml`: the x86 host, the cache cap) **[assumed]**.

### 4.5 Resources: declared, prepared, never discovered

Three kinds of requirement, each declared once:

- **Tools** (on the Mac, not built by the framework): `tests/resources.toml` gains `[tool.<name>]`:

  ```toml
  [tool.e2fsprogs]
  brew = "e2fsprogs"            # how to get it; keg-only: the prefix comes from `brew --prefix e2fsprogs`
  bin = ["mke2fs", "e2fsck", "debugfs"]
  version = { cmd = ["mke2fs", "-V"], min = "1.47" }
  [tool.zstd]
  brew = "zstd"
  [tool.container]
  brew = "container"
  check = ["container", "system", "status"]
  ```

  The framework resolves each path once (Homebrew's prefix, then `PATH`), checks version and the `check` command, and
  records what it found in the run. No test names a path.
- **Inputs** (built or fetched into the cache): pinned downloads (`[resource.*]`, as today), corpora (`[input.*]` with
  generator, seed and sources: 4.6) and recipes (today's functions in `testkit/inputs.py`, registered by name). An input
  is a cache entry of its own; the input root (`testkit.inputs.root()`, one folder of hard links with dated names) and
  `tools/raw_root.py` go.
- **Artifacts** (built from this repository): today's `testkit/artifacts.py` builds, plus the variant residents and
  hosts that scripts build themselves (`run_k1.py` builds `perf`, `page-study`, `pcid-study` and `io-test-hooks`
  variants into `target/` with its own cargo calls under `NATEMU_PREBUILT`). The four `boot` cases that are exclusive
  because they "build natemu in the worktree" become artifact requirements, built in preparation.

A driver class declares `requires` (and `seed_requires`, what seeding adds: the pinned QEMU, the x86 host, collected only
by `natemu-test seed`); a case's params may add to it through a `requires(params)` class method (a case
whose corpus is `i7` needs input `i7`). The controller collects the union over the selection and, before any unit:

1. checks every tool, without a claim; then
2. builds or fetches inputs and artifacts (`testkit/prepare.py`, its claims unchanged);
3. on any failure, prints **one** message listing every missing tool with the command that installs it (`brew install
   e2fsprogs zstd acpica`), every input that failed with its reason, and the cases each blocks, and stops: nothing is
   run. (Today a missing tool is a `BuildFailure` of the first input that needs it, or a script's `SystemExit` mid-run.)

`tools/natemu-test prepare` is the same collection and steps 1-3; `tools/check_setup.py` reads the same declarations
**[assumed]**.

### 4.6 Corpora, `Program`, answers

**Corpora are inputs.** `[input.slice1] generator = "tools/reference/gen_slice1.py"`, `args`, `sources` (fingerprinted, as
`testkit/lock.py` does for program suites today), built once into the cache. Today `run_slice1_faults.py` runs
`gen_slice1.py` into `--out` in every one of its 10 cases; `i7` comes from a dated folder of the input root.

**`testkit.programs.Program`** is a typed program description: `name, rip, rflags, gpr[16], code: bytes,
memory: [(addr, bytes)], fsbase, gsbase, cpl, sse, asm, flow annotations, reference_program`; `Program.from_json`,
`description()` (run-program's text format, today `tests/lib/run_slice1_vm.py:description`), `with_(**changes)`.
**`Result`** is the driver's report, typed: `stop, reason, rip, fault, gpr, rflags, memory, pages, stats,
frame_intact`, with `normalize(mask)` and `answer_hash()` (today `testkit/harness/normalize_programs.py`). They replace the
per-script `ref.num`/`ref.hx`/`int(x, 16)` handling of hex strings and dicts. The JSON formats on disk and in the lock do
not change.

**Answers stay locked per program in `tests.lock`**, keys unchanged. The `ProgramCorpus` run of one unit:

1. take the unit's cases (expanded at collection from the corpus input and the `cases` hook; default: one case per
   program; the matrix key `engine.max_block` is run-program's block limit, as in today's programs harness);
2. send them to the batch host in order (4.7), with the variant's options (`engine.max_block`, `engine.fp`, hidden
   features);
3. for each result: a declared limit (`run_slice1_vm.declared_limit`) is `unsupported`; else `judge(ctx, case, result,
   ctx.answers[case])` (default judge: today's `Programs.run`, normalized-state hash against the lock, page checks, the
   `approx` judge);
4. write `ctx.results`; reuse unchanged outputs as today (`reused`).

Seeding (`natemu-test seed FAMILY [SUITE]`) runs the same expansion with `ctx.answers` in seed mode, twice, and keeps
only answers both agree on (today's `lock --from-run` rule).

### 4.7 Batch mode in natemu-host

#### 4.7.1 Protocol

A new subcommand beside `run-program` (`crates/driver/src/drivers/mod.rs`):

```
natemu-host --config LAUNCH [--set K=V ...] RUNTIME serve-programs FEXC
```

It reads one JSON request per line on stdin and writes one JSON line per request on stdout, in order:

```json
{"id": "c0042", "description": "<run-program text>", "work": "/.../c0042",
 "options": {"max_block": 1, "code_shape": true, "guest_state_alias": "0xffff407abcde0000"},
 "set": {"engine.fp": "accurate"}}
{"id": "c0042", "ok": true, "report": { ...exactly run-program's stdout JSON... },
 "teardown": "<the teardown: line>", "ns": {"prepare": 0, "run": 0, "teardown": 0}, "reused_vm": false}
```

`ok: false` carries `error` (what `run-program` would have printed and exited 1 with). `options` is an **allowlist**
of `run-program`'s `Args` that leave no process-wide state: the description, `max_block`, `code_shape`, `strict`,
`entry_ends`, `max_instructions`, `place`, `code_bytes`, `guest_state_alias`, `device_at`, the watchdog; the builder
completes it from the class-(a) scripts' actual calls. Everything else (`--forge-*`, `--tamper*`, `--kill-compiler`,
`--stall-compiler`, `--ignore-kicks`, the `io_*` fixtures, `--mapped-hold`, `debug.run.perf_log`) is refused in batch: such
a case is `fresh` (4.7.5). A process crash ends the batch: the client marks the request in flight as failed with the
crash, restarts the host and continues; that request is rerun once alone, and both outcomes are reported (a crash only
in batch is a failure of the batch mode, never a pass).

`ProgramCorpus` uses it through `ctx.programs()`; a `fresh` case gets today's one-shot `run-program`.

#### 4.7.2 Stage B: one process, VM rebuilt per program

`program::run` builds everything per description already (backing, `Builder`, `Devices`, vCPUs, stop bookkeeping) and
destroys the VM in `Backing`'s `Drop`. Stage B calls it in a loop with the process-wide state handled (4.7.3). The
`fexc --serve` child (`crates/host/src/execution.rs`, `spawn`) is respawned per program in stage B; keeping one server
for the batch is allowed only once the reset check passes with it kept (`tools/fexc/test_serve.py` already shows a served
compiler answers byte-identically in any order, including "same RIPs with other bytes in between").

#### 4.7.3 What must be reset

From the code (aa262cc9), process-wide state in `crates/host` and `crates/driver` (17 top-level statics, 19
function-local):

| State | Where | In batch |
| --- | --- | --- |
| `FORGED_ENTRY` (`OnceLock`, "set twice" error) | `drivers/program.rs:1161` | refused (forging is `fresh`) |
| `perf::LOG` (`OnceLock`), `perf::FAILED` | `host/src/perf.rs` | refused per program (`perf_log` is `fresh`) |
| `GIC` mutex | `host/src/vm.rs:93` | a lock only; no state |
| `sampler::SIGNALS`, `SIGNAL_TOGGLES` | `host/src/sampler.rs` | must read zero at each program's start (checked) |
| `diag::INSPECT`, `INSPECTING` | `host/src/execution/diag.rs` | reset per program |
| `virtio::profile` counters | `host/src/virtio/profile.rs` | not reached by run-program fixtures allowed in batch (checked) |
| `linux.rs` `ASKED`, `TARGET`, `TERMINAL` | `host/src/linux.rs` | boot-linux only |
| the guest-state alias | `execution::prepare_with_firmware` draws a random one per call | as fresh: random per program unless `guest_state_alias` is given |
| VM, guest RAM, resident, code store and pool, answer map | `execution::prepare_with_*` | stage B: rebuilt; stage C: reset |
| `Builder` placement, `Devices` registry, irq/clock install, UART, test devices, mapped regions | `program::run` locals | rebuilt (both stages) |
| per-vCPU state, stop and watchdog bookkeeping, vCPU threads | `program::run` | rebuilt (stage C recreates vCPUs: INIT/SIPI state) |
| `fexc --serve` child | `execution.rs` | respawned (stage B) or kept once proven |

A unit test in `crates/driver` lists every `static` in both crates (by a source scan) against this table; a new static
fails it until it is given a disposition. Stage C adds a test-only `Backing::reset` in `natemu::execution` (RAM pages
the program wrote zeroed, the resident image restored, the store's regions and the pool flushed, the answer map
cleared) and recreates vCPUs per program; a request whose VM shape (`machine.ram`, vCPU count, `shared_code_mib`,
`shadow_pool_pages`, pool on/off) differs from the live VM's rebuilds it (`reused_vm: false`).

#### 4.7.4 The isolation proof (reset check)

The framework, not the tests, proves the batch mode leaks nothing:

- **Every run** (gate, affected, smoke): for each corpus suite and variant, a deterministic sample (seeded by the commit;
  the larger of 20 programs and 1%) runs again in a fresh process each, plus once right after a "dirty neighbour" (the
  previous program in the suite that faulted, wrote most memory, or used most vCPUs). The full reports are compared, not
  just the answer hash: registers, flags, memory, page A/D bits, fault record, `frame_intact`, `stats` (compiles,
  decodes). Fields that may legitimately differ are listed in one table in testkit, each with its reason (initially:
  timings, a random guest-state alias when none is fixed); adding one needs review. A difference fails the suite as
  `batch-leak`, naming both programs.
- **`--reset-check full`**: every program both ways. Required once at the commit that lands stage B, again for stage C,
  and for any change to the reset code or the statics table.
- **The check is shown to fail:** a test-only setting that skips one reset item (the store flush; the RAM zeroing) must
  make the reset check fail in `crates/driver`'s tests and in one framework case.

#### 4.7.5 Suites that need a fresh process

A driver declares `fresh = "<class>"`, one of the investigation's reason classes, and the framework runs each of its
programs in a one-shot process: `cold-store` (cold compile or code-store behaviour: `run_k1`, `run_m3`, `run_pcid`,
`run_s4a`, the slice-3 kill/stall/watchdog modes), `exit-report` (stop, crash, forged-entry reports, exit status:
`run_stop`, `run_nostop`, `slice2_probes`, `run_pic`), `wall-clock` (`run_k2` cost, `x3`, `l3`, `l4a`/`l4b`, kicks,
contain, capacity), `init-sipi` (`run_initsipi`, interp machine cases), `per-process-random` (`run_frame_alias`,
`run_frame_randomization`), `device-lifecycle` (`io_*`, `boot/run_exit_fw`). Together about 5,000 items, ~45 min. Unknown
classes are a collection error. A program-level `fresh` (one probe of a batched suite) is a per-case `fresh`.

#### 4.7.6 [owner decision] Batch mode in this phase

**Recommended: include stage B in this phase, stage C behind its reset check and a measured gain.** Class (a) is 49% of
the gate's test time; `ProgramCorpus`'s protocol is the seam either way, and building it against one-shot processes
first means writing its run path twice; stage B is a loop over an existing function plus the statics audit.
*Framework-first* (drivers, placement, smoke, fexc serve; batch mode in the next phase) carries less natemu-side risk and
still removes the placement, smoke and exclusive-window waste, but leaves the largest item (about 60-140 test-minutes on the
M2 Max by the investigation's 35-80% set-up share) and leaves `ProgramCorpus` to be reworked. If the owner picks
framework-first, `ctx.programs()` ships with the one-shot path only and the protocol of 4.7.1 is kept as its interface.

### 4.8 Scheduling, sharding, smoke, multi-Mac

**Durations per core class.** `testkit/durations.py` records per node id in P-core seconds, dividing E-core times by
the one measured factor. It records instead per node id and core class, and the slowdown per family is learned from
units that ran on both (the probe's factor stays the default until then). A unit with no record runs on P cores only.
With those inputs, policy rule 5 (unchanged) keeps long units off E cores.

**Claims derived from records.** `perf` for speed and `exclusive` for builds or "timed out under load" go: builds are
prepared artifacts; a case's kill limit is its recorded duration times a factor (default 4), never below a declared
`timeout`, instead of a fixed number that load can exceed. Two exclusive claims whose reason is "failed under
load" (`tests/system/family.toml`: `k1-c4`, `l4a-stress`) stay exclusive, listed as open items, because removing them could
hide a real failure (anti-goal). `unit/rust-timed` keeps its wall-clock claim, but nextest builds and lists in
preparation, so the claim covers the timed test alone.

**Sharding.** A driver with a `cases` hook is packed into units by recorded time, longest first, to a target unit length
(default 90 s P-time) **[assumed]**; `--shard`, `shard.take`, `shard.last` and the `@N` cases disappear. One-off checks
are `suite_checks`, run once per suite and variant.

**Smoke** is chosen by the framework: per family, the cheapest case of each suite and variant group and, for corpus
and static drivers, k cases sampled (deterministic, seeded by the commit, stratified over `cases` kinds), within a
per-family budget of recorded time (default 60 s P-time) **[assumed]**; the sample and its seed are printed so a smoke
failure is reproducible (`run --smoke-seed`). A case's `smoke = false` excludes it; `smoke = true` is no longer needed.
The gate runs everything.

**Multi-Mac.** Peers are per-machine configuration (`~/Library/Caches/natemu/testkit/config.toml`, never the repo):

```toml
[peer.m4]
ssh = "user@m4.local"
checkout = "~/natemu"
```

`natemu-test run --gate --across m2max,m4` checks each peer is at the same commit (fetching it there if needed), checks
disk, splits units by family and shard with each Mac's recorded durations (variants needing a feature go to a Mac that
has it, as `--complete` does), starts the parts, and combines verdicts with today's `--with-run` rules into one result
naming the Mac of each item. A benchmark selection is refused. One heavy run per Mac, as the machines page says.

### 4.9 Statistics

All read the run folders and a per-machine `history.jsonl` in the state folder (one line per finished run: commit,
machine, tier, per node id verdict and duration; run folders are pruned to 20, history is not), and all take `--json`.

- `status RUN`: units done / running / queued, results so far, failures with their first line, ETA from the remaining
  units' recorded durations at the run's current concurrency.
- `compare RUN_A RUN_B`: verdict changes (newly failing, newly passing, missing, new), per family and per unit time with
  ratios; warns when the machines differ (verdicts compare across Macs, times do not).
- `bench compare BASE TIP`: AGENTS.md's rules as code: refuses two machines; per case the difference against its recorded
  noise (the spread of repeated runs of one commit on that machine, kept in history); verdicts "within noise", "beyond
  noise", "within about twice the noise: run once more"; finds and reuses baseline runs already in history with the same
  cases, inputs and options; "noise unknown" says which runs to add.
- `history CASE|NODEID [--machine M]`: verdicts and times across runs.

### 4.10 uv

`testkit/pyproject.toml` and `uv.lock` replace `testkit/requirements.in` and `requirements.lock`; `tools/natemu-test`
becomes `exec uv run --locked --project testkit python -m testkit "$@"`, and anything else that runs Python for the
framework goes through `uv run`. Adding a dependency is a line in `pyproject.toml` and a re-lock. uv is added to the
README's Homebrew line and declared as a tool (4.5).

### 4.11 The `boot-natemu` start-up regression

Facts: `boot-natemu` times from `t0` to the end-point line (`tools/bench/boot.py` through `testkit/boot_timing.py`). Since
the MU clean-up, `t0` is taken before `Natemu.start()` (`testkit/launch.py`: the compile-cache check, `mkdir`, the launch
file written with `tomli_w`, two log files opened, `Popen(start_new_session=True)`), where before it preceded a plain
`Popen` of a command line. natemu then parses its CLI, scans the environment (`refuse_removed`), loads and validates the
launch file (`flags::load`), and only then marks `main` in its timing log (`crates/cli/src/main.rs`), so the existing
marks cannot see start-up. The serial file is polled every 50 ms (unchanged), so a fixed cost is quantized.

Method (first task of the phase, one Mac, bench case `boot-natemu` at the pre-clean-up commit and at the tip): mark
`process` as the first statement of `main` and record absolute monotonic times on both sides (the harness's `t0`, just
before `Popen`, the end-point line's arrival; natemu's `process`, `main`, `prepared`, first serial byte); one run of each
side, then a second only where the split is within twice the noise. The ~50 ms then falls in one of: harness before
spawn, exec to `process` (binary size, dyld), `process` to `main` (CLI, launch load), `main` to `prepared`. The fix lands
in that part; the commit carries the A/B. No cause is claimed here.

## 5. Before and after

**Slice-1 faults.** Before: 10 TOML entries like

```toml
[suite.cases."faults-1@3"]
argv = ["env", "NATEMU_TEST_GUEST_STATE_ALIAS=0xffff407abcde0000", "python3", "tests/faults/run_slice1_faults.py",
        "--max-block", "1", "--shard", "3/5", "--launch", "{launch}", "--fexc", "{fexc}", "--out", "{out}"]
```

and in the script: an argparse `main`, `program_harness.release_build()` (`NATEMU_PREBUILT`), the corpus generated
by a `gen_slice1.py` subprocess in every case, `vm.frame_alias_args()` reading the environment variable,
`shard.take`, one `subprocess.run` of natemu-host per case with JSON parsed by hand, `faults.json` and `results.json`
written, `sys.exit(1 if ...)`. After: the TOML of 4.3 (two cases, the block size a matrix key), and the class of 4.2 whose
`cases` and `judge` are today's `expectations`/`evaluate` unchanged; batching, sharding (5+5 fixed shards become units of
~90 s), the corpus build, results and exit status are the framework's. Same sub-result names, same expectations.

**io-coverage (Linux boot + checks).** Before: `argv = ["tests/io/run_io_coverage.py", "--launch", "{launch}", "--natemu",
"{natemu_stub}", "--out", "{out}"]`; the script finds its kernel package as `RAW_ROOT /
'io3-block-20261108-01/prerequisites/...'`, takes the VM lock itself unless `NATEMU_VM_LOCK_HELD`, finds e2fsprogs
through its prepared inputs' manifest (filled by `testkit/inputs.py` from `/opt/homebrew/opt/e2fsprogs`), and carries a `self-check` subcommand (its judge's own test). After:

```python
class IoCoverage(LinuxBoot):
    requires = Requires(tools=['e2fsprogs'], inputs=['io3-block', 'debian-kernel-deb'])
    class Params: cases: list[str] = CASES + CONTROLS
    def boots(self, ctx, case): ...      # write launch, then a fresh verify launch of the same image
    def check(self, ctx, case, boot): ...  # today's judge
```

The VM lock, the 120 s per VM, the serial capture and the forbidden kernel lines are the framework's; `self_check`
becomes a unit test of the judge.

**fexc precision.** Before: `argv = ["env", "FEXC={fexc}", "python3", "tools/fexc/verify_precision.py", "--shard", "2/4"]`
(four cases, one `fexc` process per compile plus its disassembly; `fexc-precision-2` ran 11.6 min on an E core in the Dec 2
gate). After: a `Static` driver whose `cases` are the corpus programs and whose `check` is today's P1-P5 on a compile from
`ctx.fexc()`; units sized by recorded time. The served compiler must return what the checks read (the CLI's
disassembly and dumps, which `--serve --report` drops today): the serve mode gains that output, and `test_serve.py`'s
equivalence is extended to it.

**Programs family.** Already the model (`testkit/harness/programs.py`): it becomes `ProgramCorpus` with its current
`run` as the default judge, gaining only batch execution and typed programs.

## 6. Migration

**Stage 0, foundations** (one stream; nothing converted yet): `testkit/drivers` (base classes, `ctx`, TOML loader with
`driver` beside `harness`, so both load during the phase); `Requires` and the preparation phase; `Program`/`Result`;
`Answers` object; uv; durations per core class; `status`/`compare`/`history`; the 4.11 investigation. Each with unit
tests in `testkit/tests` and checks shown to fail.

**Stages 1-6, one shape each, in this order** (cheapest proof of the API first, biggest gain second):

| Stage | Shape | Families / scripts | Gate |
| --- | --- | --- | --- |
| 1 | `Static` (+ fexc serve output) | `tests/static`, `tools/fexc` checks | static family on one Mac |
| 2 | `ProgramCorpus` + natemu-host stage B (then C) | programs, fp, faults, smp corpora, interp, system class-(a) scripts (`run_cpu_forms`, `run_x1`, `run_maskmovq`, `run_i5b`, ...), then the `fresh` ones (`run_k1`, `run_pcid`, `run_stop`, ...) | `--reset-check full` + the families' gate portion |
| 3 | `LinuxBoot` | io, devices, diag, system boot cases, boot (non-firmware) | families on one Mac |
| 4 | `Session` | `run_fw_boot`, `run_fw_install`, `run_fw_shell`, `run_fw_gui` | boot family |
| 5 | `Bench` + `bench compare` | tests/bench, tools/bench runners | one bench case per runner, then one bench round on the M4 |
| 6 | `Campaign`, `Units` | correctness, unit | their families |

**Fan-out.** Stage 0 is serial. From stage 1 on, shapes are independent streams in separate worktrees on separate Macs
(M2 Max: stage 2, the main runner; M3: stages 3-4; M4: stage 5 and AFP variants, yielding on request; the x86 box for
amd64 inputs), each stacked on the integration head and integrated before its next chunk, under the resource rules:
one heavy run per Mac, disk checked before a worktree starts. Authors and reviewers are separate agents; each driver
design is reviewed before code.

**Verification per conversion** (the anti-goal's guard; a family converts whole, its old scripts deleted in the same
change):

1. *Check parity*: `natemu-test compare OLD_RUN NEW_RUN --checks` on one Mac shows the same set of sub-result names
   (or an explicit, reviewed rename map) and the same outcomes. A check that disappears fails the conversion.
2. *Negative parity*: each judge's existing negative controls and `self_check` mutations still fail; for a family with
   none, one deliberately wrong input per driver (a flipped expected fault, a corrupted answer) fails before and after.
3. *Affected run* of the family, then its gate portion at the integration head; the full gate once per stage.
4. Times recorded (`compare`), in the change notes.

**Stage 7, removal** (when the last family is converted): `testkit/harness/runner.py`, `testkit/program_harness.py`'s
argv path, `testkit.inputs.root()`, `tools/raw_root.py`, `tests/lib/shard.py`, `testenv.require_framework`, the
`results` builders for older shapes, `NATEMU_*`/`TESTKIT_*` reads in tests and tools/reference, `vmlock` use in tests.
`testkit/tests/test_layout.py` then enforces: no `argv`/`env`/`harness` key in any `family.toml`; no `os.environ`,
`subprocess`, `argparse` or `/opt/homebrew` under `tests/` (only `testkit` starts processes); every driver's `requires`
covers the tools it calls. [testing](../../dev/testing.md) and `tests/README.md` are rewritten for drivers in the same
change.

## 7. Risks

| Risk | How it is retired |
| --- | --- |
| Batch mode leaks state between programs; a pass that should fail | statics table test; reset check every run plus `full` at each stage; the check shown to fail; crash-in-batch is a failure |
| A conversion weakens a test | check parity and negative parity per family (6); reviewers separate from authors |
| Driver code hangs or crashes the worker | drivers run in today's per-unit worker subprocess; the controller's unit timeout and group kill are unchanged |
| A stalled migration leaves two paths | order by shape, whole families, scripts deleted with their conversion; stage 7 is part of the phase's definition of done |
| Module name clashes, import side effects | `tests/` as a package (`tests.faults.slice1_faults`); collection imports are checked by a layout test (no process start or file write at import) |
| Answer keys drift and force a re-seed | keys produced by the same `answers.py` code; `check-lock` green and no lock diff is a stage gate |
| Smoke sample misses a regression the old smoke caught | the gate is complete; the sample rotates with the commit and is reproducible; old smoke cases stay eligible |
| Scheduler regressions | `natemu-test replay` on recorded runs before landing the duration and claim changes |
| Multi-Mac splits at mismatched commits or toolchains | peers verified at the exact commit; artifacts keyed as today; benchmarks refused |
| uv unavailable or offline | declared tool with an install hint; `uv run --locked` works from its cache offline |

## 8. What success looks like

Measured by framework runs, each number naming its case or tier, machine and commit:

| Measure | Today | End of phase |
| --- | --- | --- |
| Gate wall, M2 Max | 62.8 min (Dec 2, 6f08dcbb) | ≤ 30 min |
| Gate wall, M4 | no gate measured yet: measured once at the start of stage 0 | ≤ 50% of that |
| Cost per check (gate test time / checks) | ~0.20 s (M2 Max) | ≤ 0.08 s |
| Per-program overhead, batched corpus | ~25 ms mean (M4, `i10-faults`, experiment) | stage B ≤ 17 ms; stage C ≤ 5 ms (bench of the batch host on the M4) |
| Exclusive window, gate | 9.0 min | ≤ 3 min, wall-clock and whole-machine claims only |
| Smoke | 58.8 unit-min, 11 cases over 60 s | ≤ 10 unit-min; no smoke unit over 60 s |
| argv in `family.toml` | 716 runner cases | 0 |
| Environment variables between framework and tests | 15 passed by the runner harness, knobs in argv | 0 (layout test) |
| `os.environ` / `argparse` / `subprocess` under `tests/` | 93 / 107 files / 246 | 0 / 0 / 0 |
| Lines of test code (`tests/**/*.py`) | 68,820 | reported per family; expected lower, never by removing a check |
| Missing prerequisites | found one at a time at run time | all listed before any VM starts |

The phase is done when every family runs on drivers, stage 7 has landed, the gate passes at that commit, and the table
above is filled from runs.

## 9. Left to the builder

- The implementation plan (order inside each stage, chunk sizes), against this spec and the current code.
- Exact JSON field names of the batch protocol beyond 4.7.1, and the final `options` allowlist from the scripts' calls.
- The stage C reset mechanics (which RAM pages to zero, how the store and pool flush) and whether one fexc server per
  batch is kept, each decided by the reset check and a measurement.
- Default numbers: target unit length, smoke budget and sample size, kill-limit factor, reset-check sample size; tuned
  with `replay` and recorded runs.
- `history.jsonl`'s format and retention; how noise is computed from repeated runs (with the benchmark page's method).
- Names: hook names may change where a real driver shows a better one; the shapes and the `ctx` surface may not grow
  without review.

## 10. Owner decisions assumed

- **[owner decision]** Batch mode in this phase: recommended include (4.7.6).
- **[assumed]** Deep helpers in `tools/reference/answers.py` read the current `Answers` from a `ContextVar` the framework
  sets per case; drivers never read it (4.4).
- **[assumed]** Framework user settings now in environment variables become command options or per-machine
  configuration, not only the framework-to-test plumbing (4.4).
- **[assumed]** `tools/check_setup.py` reads the same tool declarations as preparation (4.5).
- **[assumed]** Default target unit length 90 s and smoke budget 60 s per family, smoke sample seeded by the commit (4.8).
- **[assumed]** The two exclusive claims justified by "failed under load" stay exclusive as open items rather than being
  dropped (4.8).
- **[assumed]** Success targets of section 8 (≤ 30 min M2 Max gate, ≤ 0.08 s per check, ≤ 50% of the M4 baseline).
