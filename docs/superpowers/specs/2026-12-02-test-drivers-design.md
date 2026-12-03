# Test drivers: the next phase of natemu's test framework (design)

December 2-3, 2026. Branch `test-drivers` (from `main` aa262cc9). Revision 2: adopts the independent review of
revision 1 (f5b8ffc9) and the owner's direction on it. Owner direction is binding; points this spec decided itself are
marked **[assumed]** and listed in [section 10](#10-decisions).

## 0. In plain words

- Today a test is a script. The framework starts it with a command line and environment variables. The script finds
  its files, starts natemu, writes results and exits. Every script does these chores again, its own way.
- After this phase a test is a Python class. You write the part that is the test: which cases exist, how to run one,
  and how to judge what came back.
- `family.toml` names your class and gives each case's parameters. No command lines, no paths, no variables.
- Your class talks to the framework through one object, `ctx`. Ask it for natemu, QEMU, a tool, an input file or a
  locked answer. Write your checks into `ctx.results`.
- You declare what your test needs: tools, inputs, builds. The framework checks all of it before anything runs. If
  something is missing, you get one message listing all of it and how to get it.
- The framework runs many small programs in one natemu-host process, and proves that nothing leaks between them.
- A check is the smallest thing with its own name and verdict: one program, one litmus test, one boot check. Units
  are only how the framework packs checks onto cores; a test never names one, and you write no shards.
- The framework keeps long work off slow cores. Smoke is a named set of checks, each reported under its own name.
- A benchmark is one indivisible run of the whole machine. It reports a few pass/fail checks and named metrics
  (numbers with units, repeats and noise) in one format; `bench compare` says per metric what changed.
- Every number (a metric, a duration) is stored under the machine that produced it, with the conditions that move it.
  Two machines' numbers are never compared by accident.
- The framework answers "how is my run going", "what changed between two runs" and "is this benchmark change real".
  Nobody reads run folders by hand.
- Every test keeps checking exactly what it checks today. Today's check names stay.
- Scripts move over one at a time, each in two small commits, landing on `main` in stages.

## 1. Intent, and why now

A test should be the behaviour it checks. Today a runner case is a program launched with an argv, configured through
environment variables, finding inputs by path in a shared "input root", starting natemu-host or natemu itself, and
writing results in one of six shapes (`testkit/results.py`'s builders). That design moved 700 hand-run scripts under one
framework unchanged. It does not scale: the suites grow daily and each test pays its set-up again.

**Growth** (test-efficiency investigation of December 2, gate runs on the M2 Max): gate wall 34.3 min (Nov 24) → 62.8 min
(Dec 2, 6f08dcbb); unit time 4 h 36 → 6 h 09; runner cases declared 200 (Nov 19) → 716 (Dec 2), `system` 70 → 237 in 13
days. The Dec 2 gate spent 353 test-minutes on about 103,500 checks: about 0.20 s per check (arithmetic).

**Where the time goes** (same investigation; the per-program split is an experiment, case `i10-faults`, rented M4,
P cores):

- About 66,300 programs (173 test-minutes, 49% of the gate's test time) need only a clean guest between programs.
  That is about 157 ms per program in the gate (arithmetic), while the same work costs 42-85 ms on M2 Max P cores and
  210-470 ms on E cores, and about 25 ms on M4 P cores: Python spawn 1.5, natemu-host start 4.2, fexc start 2.9, and an
  unmeasured 12-16 ms that holds VM create and teardown, resident load, the JSON report and the judge. So much of the
  gate's cost is placement and Python-side work (each shard recomputing its whole expansion, judging, lock reads), not
  process start. Nobody has measured the split; the phase starts by measuring it (4.8.1).
- Placement: 87 units, 154 unit-minutes, on E cores; the four longest units of the gate (11.6-13.8 min) all on E.
- 18 exclusive units ran serially for 9.0 min; four only because they build natemu in the worktree.
- 108 smoke runner cases cost 58.8 unit-minutes; 11 of them over 60 s each.
- The static `fexc` suite (82 test-minutes) starts one `fexc` per compile, although `fexc --serve` exists
  (`tools/fexc/test_serve.py`).

**The chores, counted at aa262cc9:** `tests/**/*.py` is 202 files, 68,820 lines; the 98 `run_*.py` scripts 50,376.
107 files under `tests/` parse an argv; `os.environ` appears 93 times, `subprocess.` 246 times. The runner harness
passes 15 settings through the environment (`testkit/harness/runner.py`); 10 faults cases set a test knob with `env
NATEMU_TEST_GUEST_STATE_ALIAS=...` in their argv; 43 family-file uses of `{raw}` name dated input folders; 20 lines in
tests, tools and testkit name `/opt/homebrew`.

The owner's rule ([testing](../../dev/testing.md#efficient-tests)): a practice that applies to many tests belongs in the
framework. This phase makes the code follow it.

## 2. Goals, non-goals, anti-goals

**Goals**

1. A test is a driver class; `family.toml` names it and gives per-case parameters, variants and needs. A driver module
   has no argv, no environment variable, no process start and no path lookup: it uses `ctx`.
2. Every requirement of a selection is declared and prepared before any VM starts; one message lists all that is
   missing.
3. The framework owns efficiency: batched program runs with a proof of isolation, fexc serve for compile sweeps,
   placement and splitting from recorded times, the smoke sample, multi-Mac splits, exclusive claims only where the
   check needs the machine.
4. The framework owns statistics: `status`, `compare`, `bench compare`, `history`, all with `--json`.
5. uv manages testkit's Python environment.
6. Every script converted within the phase; the argv runner harness and its plumbing removed at its end.
7. Find the ~50 ms of fixed host-side start-up the MU clean-up added to the `boot-natemu` benchmark.

**Non-goals**

- **Which checks earn their time** (fewer variants, smaller corpora, merged checks) is a separate stream with its own
  spec, running in parallel. Nothing in this phase removes or thins a check.
- New coverage; changed answers (answer keys stay byte-identical, so nothing is re-seeded).
- Changing what natemu does. The batch mode is a test-driver subcommand in `crates/driver`.
- Keeping the VM between programs (stage C below): it gets its own reviewed design after this phase's measurement.
- Typed judges: judges read the raw report this phase (4.7).
- Renaming checks: check names stay; old case ids stay resolvable (4.4a).
- Remote orchestration of other Macs (4.10).

**Anti-goals** (each a failure of the phase, whatever it saves)

- A weaker test: a dropped assertion, a check that can no longer fail, a loosened bound.
- A long-lived second path: a converted script keeps no argv form; the runner harness is not kept "for later".
- Chores moved from scripts into agents' discipline: a rule worth stating is enforced by the framework.
- A pass that came from the batch mode without its isolation proof.

## 3. Approaches considered

### 3.1 The test model

| | A. Scripts with a context file | B. Driver classes (pick) | C. Declarative cases only |
| --- | --- | --- | --- |
| A test is | today's script, reading one JSON context instead of argv and env | a class under a base driver per shape; the framework calls its hooks | TOML data: commands, patterns, expected values |
| Set-up sharing | none (a process per case) | per unit, and as cached prepared inputs | framework only |
| Expressiveness | full | full: declarative hooks, plus an imperative `run(ctx, case)` for any flow | cannot express judges such as `run_slice1_faults.evaluate` |
| Chores left in tests | process start, results, paths | none | none |

A keeps the per-spawn cost and every chore but argv. C pushes test logic into the framework. **B**, keeping C's idea
where a base driver needs only data.

### 3.2 Making program runs cheaper

| | What | Bound on the saving (M4 experiment, ~25 ms per program) | Risk |
| --- | --- | --- | --- |
| A. Python side | expand once (cached), judge in the worker, no wrapper process | unknown until measured; in the M2 Max gate most of the 157 ms per program is outside natemu-host | none |
| B. One natemu-host per unit, VM rebuilt per program | `program::run` in a loop; `hv_vm_destroy` in `Backing`'s `Drop` (`crates/host/src/vm.rs`) | 5.7 ms (Python spawn and host start) with fexc respawned; 8.6 ms if one fexc server is kept and proven | low, with the statics and process-state checks of 4.8 |
| C. VM kept, guest reset | reset RAM, vCPUs, store, pool, devices | most of the unmeasured 12-16 ms | high: hypervisor-held state (in-kernel GIC, vtimer, stage-2) that no scan of Rust statics sees |
| D. Programs in one guest run | a guest loop | most | changes what is checked: rejected |

**Pick:** A and B in this phase, after the measurement of 4.8.1 (owner direction: batch mode is included, after the
measurement). C is out of this spec.

## 4. The design

### 4.1 Base drivers and the two hook styles

Base drivers live in `testkit/drivers/`, one per shape; test drivers subclass them in the family folder or `tests/lib`.
Every base driver offers two styles:

- **Declarative:** `runs(ctx, case)` yields runs (what to start, with which options, and the check names each run
  produces); `judge(ctx, run, result)` yields one or more checks. The framework batches, splits and retries runs.
- **Imperative:** `run(ctx, case)` does the case its own way with `ctx` only and writes any number of checks to
  `ctx.results`. It is the escape hatch for flows that are not map-then-judge; it still has no argv, env, paths or
  process handling.

The declarative form is a convenience over `run`; a base driver's default `run` drives `runs` and `judge`.

| Base driver | The framework does | Today |
| --- | --- | --- |
| `ProgramCorpus` | builds the corpus, expands cases (a prepared input), runs batches through natemu-host, looks up answers, records checks | `testkit/harness/programs.py`; 48 scripts on `testkit/program_harness.py` |
| `LinuxBoot` | guest files, natemu sessions from the case's launch, serial capture, timeouts, the kernel BUG/Oops/panic refusal (`testkit.results.FORBIDDEN`) | io, devices, diag, system and boot cases |
| `Session` | a pty console, transcript, per-step progress timeouts, snapshots | `run_fw_boot.py`, `run_fw_install.py`, `run_fw_shell.py`, `run_fw_gui.py` |
| `Bench` | one indivisible group on the whole machine, platform devices off, builds at a revision, checks and metrics (4.10a), records per machine (4.10b), noise, one definition of `t0` | `testkit/harness/bench.py` over `tools/bench` |
| `Static` | no VM, a served fexc | `tests/static`, the `tools/fexc` checks |
| `Units` | nextest and pytest | `testkit/harness/units.py` |
| `Campaign` | as today, its `verdict` functions unchanged | `testkit/harness/campaign.py` |

The three family-local harness classes convert like scripts: `tests/boot/built_inputs.py:Runner` (10 suites) becomes a
`LinuxBoot`/`Session` subclass whose inputs are declared recipes; `tests/bench/census_harness.py:Census` and
`tests/bench/fw_boot.py:FwBoot` become `Bench` subclasses.

### 4.2 The hooks, checked against the hardest scripts

| Script | Its flow | How it maps |
| --- | --- | --- |
| `tests/smp/run_slice3_vm.py corpora` | N programs shuffled into one multi-vCPU run; one run yields N checks; `--parallel 2` VMs at once | `runs` yields one run per group with N check names; `judge` yields N checks. Parallel VMs: the case's `needs.cores`, the driver's runs started concurrently by the framework |
| same, `kicks` | oversubscription (P x N above the core count) is the condition under test | `concurrent = P` declared on the case: the framework starts P runs at once and does not lower it to fit; the claim says why (`concurrency` class, 4.9) |
| same, `contain` | per check a run, its wall-clock bound, the `teardown:` stderr line, then a follow-up fresh run; order matters | `run(ctx, case)`: `ctx.programs(fresh=True).run(...)` gives report, stderr, exit status and elapsed time; the follow-up is the next call |
| same, `litmus` | R runs of K iterations per cell, judged by set membership over all | `runs` yields R runs per cell; `judge` receives the cell's results together (`group = cell`, an indivisible group, 4.9) |
| `tests/system/run_k1.py` | counters compared across runs and against a base host and runtime; five variant builds (perf, page-study, pcid-study, link-check, io-test-hooks) built by its own cargo calls; re-entered as a subprocess by `run_s4a.py`, `run_pic.py`, `run_stop.py` (`NATEMU_K1_SUBRUN`) | `run(ctx, case)`, `fresh = "cold-store"`; the builds are artifacts (`ctx.artifact('runtime', features=['perf'])`, `ctx.artifact('host', rev='base')`); the three callers import K1's logic module and call its function, no subprocess |
| `tests/system/run_pcid_mutations.py` | patches resident sources, builds each mutant, runs a `run_pcid.py` case and variant against it, requires red | `run(ctx, case)` with `ctx.artifact('runtime', patch=PATCH)` (built in preparation, keyed by the patch; no source tree is edited in place) and `ctx.run_case('pcid/<case>', variant, artifacts=...)`, which returns that case's checks |
| `tests/io/run_io_coverage.py` | a write launch, host-side fsck, hashes and `qemu-img` check/compare/map, then a verify launch that depends on those facts; refusals that must exit non-zero; `RLIMIT_FSIZE` on natemu; `hdiutil detach` | `run(ctx, case)` with `ctx.natemu(..., rlimits={'fsize': N})` sessions, `ctx.run('e2fsck', ...)`, `ctx.run('qemu-img', ...)`; exit status and stderr from the session |

### 4.3 Lifecycle

1. **Collection** (controller): load `family.toml`, import driver classes (`tests/` is a package: `tests.faults.slice1_faults`;
   no `sys.path` bootstrap), validate `params` against the driver's `Params` dataclass, expand variants, and read each
   suite's **locked check manifest** from `tests.lock`: every check name per suite and variant, grouped by case.
   Collection imports no test logic to list tests, builds nothing, and is instant; `-k`, tiers, known bugs, expected
   failures, reuse and `--collect-only` work on check names (4.4a).
2. **Preparation** (controller, under the prepare claim, before any VM): every requirement (4.6), and **expansion as a
   prepared input**: a driver's `cases(ctx)` runs once in a prepare subprocess (like any other build, never in the
   controller, so its exception or hang fails that suite's preparation, not the run, and its `Answers` are its own),
   keyed by the corpus hash, the driver's logic sources and
   the answers it read. In seed mode this is where QEMU runs. Its output is serialized cases on disk (JSON data, no
   closures; today's case tuples already are). If the expansion's names differ from the lock's manifest, the suite is
   `stale-lock`: a check that disappears is a lock diff, never a quiet pass.
   **Drivers without an expansion** (imperative `run(ctx, case)`) and check names that depend on the variant lock their
   check names from a run, per variant (`natemu-test lock FAMILY --from-run RUN`, as answers are locked today). A locked
   name that does not report is `missing` (the campaign's category, a failure); a reported name that is not locked is
   `stale-lock`. A locked check this Mac cannot run (a variant needing a feature it lacks) reports `not-runnable`, as
   today, never `missing`. Before a script's names are locked they are made order-independent (no `_unique` suffixes that depend on
   order) and reported on pass as well as failure (no `from_failures`-only checks); that is a task of its split commit.
3. **Units** (controller): pack checks into units from recorded per-check durations, cores and core classes (4.9),
   respecting indivisible groups; claim cores; start workers. Selection (`-k`, smoke) takes an indivisible group whole.
4. **Unit** (worker): one process running many checks. The worker receives its ordered check list from the controller
   (it does not re-collect ~100k ids); it loads only its slice of the expansion; `setup(ctx)` once; the run
   hooks for its checks; `teardown`. A hook that raises fails the checks it was running with the message; a hang is
   caught by the progress timeout (4.9).
5. **Report**: each check reports under its own name; a case's verdict is derived from its checks once all its units
   have ended; a passed check's outputs are dropped, a failed one's kept.

A unit's ordered check list is written to the run folder; `run --repro RUN:UNIT` reruns exactly that unit in that order.

### 4.4 family.toml

```toml
[[suite]]
name = "faults"
driver = "slice1_faults.Slice1Faults"      # module in this folder or tests/lib; a bare name is a base driver
params = { guest_state_alias = "0xffff407abcde0000" }

matrix = { "engine.max_block" = [0, 1] }    # was the "-1" copies

[suite.cases.slice1]                         # was faults@1..5 and faults-1@1..5
params = { corpus = "slice1" }
[suite.cases.i7]                             # was i7-faults@1..2 and i7-faults-1@1..2
params = { corpus = "i7", probes = false }
```

- Cases are a grouping (in `family.toml`, reports and the manifest); checks are the identity (4.4a). Hand-made shards
  (`@1`/`@2`, `--shard`) and variant copies are removed at a script's conversion.
- Suite keys: `name`, `driver`, `params`, `matrix`, `needs`, `smoke`, `launch` (natemu's launch table, as today), `tier`,
  `timeout`. Case keys: `params`, `launch`, `needs`, `smoke`, `timeout`, and the kept keys below.
- Kept, with framework meaning: `rerun` (14 cases: the framework reruns a failed case once and reports both),
  `seed_only` (40: runs only under `natemu-test seed`), `remote` (bench: the work runs on the x86 box through
  `ctx.remote`, no exclusive window), `shared_cores` (bench), `reference_overrides` (programs), `judge_on_zero` (becomes
  the driver's own negative-control check). Gone at a script's conversion: `argv`, `env`, `harness`, `builds`, `{raw}`
  and every path placeholder.
- `rules.py` (`applies`) and `known-bugs.toml` are unchanged.

### 4.4a Checks, cases and units (owner decision, December 3)

- **A check is the identity:** the smallest thing with its own name, verdict and duration (one program of a corpus,
  one litmus test, one boot check). Its id is `family/suite/case/check[variant]`. Check names are locked (4.3).
- **A unit is pure scheduling:** the scheduler packs checks into units (for example 500 programs in one natemu-host
  process on one P core). Units are never named by tests and never appear in a verdict.
- **Durations are recorded per check,** per machine and core class (4.9).
- **Smoke is a named subset of checks** (one cheap example per kind of behaviour), each reporting under its own name;
  a case's verdict is derived from its checks, and a smoke run gives no case verdict, only check verdicts.
- `-k`, tiers, known bugs, `[suite.expected]`, reuse and history work on check names.

**How this answers N1** (revision 2's "case = unit this phase"): the concern was a case split across units, or sampled
for smoke, reporting under one name that then covers a partial run. Here no name covers more than one check, so no
name ever stands for a partial run: a case's verdict exists only when every check of it ran, and a run that ran some
checks reports exactly those.

**Costs, stated:**

- **The run loop** changes from one item per unit (`testkit/runloop.py`: `Unit.items`, `done`, `finish`) to a unit
  carrying many checks from one or more cases, with the controller deriving case verdicts. It is the riskiest scheduler
  change of the phase. Staged: (1) the check-level loop lands for `ProgramCorpus` only; every other driver's case runs
  as one indivisible group, so the same loop gives today's behaviour for them; (2) verified first by run-loop tests in `testkit/tests` with a fake driver, each shown to fail before the loop
  supports it: a case spanning units, a killed unit, a partial selection, known-bug folding, `--complete`, `rerun`;
  then by `compare --checks` of the programs and faults families run case-level and check-level at one commit on one
  Mac (same checks, same verdicts). `replay` checks scheduling decisions only and is not evidence for the loop;
  (3) a dead unit: the check in flight is rerun alone and the rest are requeued as one unit. If the in-flight check
  fails alone, it fails; if it passes alone, the run still fails, with "unit died, passed alone" named on that check: a
  batch-isolation or flakiness defect is never green; (4) other drivers opt in to splitting (`runs`-style drivers) after the programs-corpus stage is on `main`.
- **Imperative drivers** (`run(ctx, case)`) yield checks by `ctx.results.add(name, ...)`; their names are locked from a
  run (4.3). The framework cannot split a flow it does not see, so such a case is one indivisible group: its checks are
  recorded and reported individually, but scheduled together.
- **Results volume:** about 100,000 checks per gate (today's junit already holds about 103,500 results). Each run writes
  `checks.jsonl` (id, verdict, duration, unit, core class, message for non-passes; on the order of 10 MB per gate,
  compressed when the run ends); `junit.xml` stays for tools that read it; the terminal and `status` show per-case
  aggregates and every failure, never 100k lines. History keeps per check only the verdict and duration, compressed.
- **Node ids:** today's ids are `case::sub-result` (`faults@3::<name>`); after the swap they are check ids. No alias
  table: each swap commit states its id rule (old case and sub-result to new check id), which `compare --checks` applies
  for that conversion's parity, and the known-bug globs naming a converted case (two at aa262cc9) are rewritten by hand
  in that commit. Durations of renamed checks start from the suite mean; history before the swap stays under the old ids.
- **`rerun`** applies to failed checks; for an indivisible driver, to the failed check's whole group.
- **Quick-wins smoke sampling:** branch `test-quickwins` (6fc611e5) samples a corpus case's items for smoke and reports
  them under the case's name (`NATEMU_TEST_SAMPLE` in the script's environment, `testkit/sample.py`). It is a stop-gap
  until a script converts: a converted script's smoke is named checks, and the variable goes with the rest of the
  plumbing (6.5). Until then such a result is not a full case's verdict, and `compare`/history should treat it as a
  sample.

### 4.5 The context object

| Member | What | Replaces |
| --- | --- | --- |
| `ctx.params`, `ctx.variant` | the case's `Params` instance; the variant's values | argv options |
| `ctx.launch` | the rendered `LaunchFile` (suite and case tables, variant, hidden features, compile cache); drivers edit a copy | `--launch {launch}` |
| `ctx.natemu(launch, name, rlimits=, env=)` | a session (`testkit/launch.py`'s `Natemu`): start, stop, `wait_for`, pty `console`, `serial()`, `stop_reason`, `exit_status`, `stderr()` | `{natemu_stub}`, `preexec_fn` |
| `ctx.qemu(argv-free spec, name)` | a QEMU session like `ctx.natemu`, on the pinned build; QEMU is a live control in 7 boot and 25 bench cases, not only a seeding tool | `NATEMU_QEMU_SYSTEM` |
| `ctx.programs(fresh=False)` | the batch client (4.8): `run(description, options, deadline) → Result` with report, stderr, exit status, elapsed | `program_harness.command` + `subprocess.run` |
| `ctx.run(tool, args, env=, input=, timeout=)` | runs a declared tool, returns status and output | `subprocess.run` of e2fsck, debugfs, qemu-img, ar, sh |
| `ctx.spawn(tool or python callable, ...)` | a helper process the framework reaps (an HTTP server, a fake network peer) | `subprocess.Popen` in scripts |
| `ctx.remote()` | the x86 box from machine configuration: run, copy, KVM boot | `NATEMU_X86_HOST` |
| `ctx.tool(name)`, `ctx.input(name)`, `ctx.artifact(name, features=, rev=, patch=)` | declared tools, inputs and builds (4.6) | `/opt/homebrew/...`, `RAW_ROOT/...`, scripts' cargo calls |
| `ctx.run_case(name, variant, artifacts=)` | runs another suite's case against given artifacts and returns its checks (mutation tests) | a script starting another script |
| `ctx.fexc()` | a served compiler | one `fexc` per compile |
| `ctx.cores` | the granted cores and their class | `--parallel`, `-j` guesses |
| `ctx.out`, `ctx.state` | the case's folder; a per-machine state folder for locks and caches a test keeps | `--out`, `NATEMU_STATE_ROOT` |
| `ctx.results` | `testkit.results.Results`, the one format | six result shapes |
| `ctx.answers` | locked answers: `get`, `view`, `derive`; seed, locked and live modes are the framework's | `NATEMU_ANSWERS*` |
| `ctx.log`, `ctx.deadline` | the case's log; its time budget | `print`, `--timeout` |

`tools/reference/answers.py` reads its mode from the environment today and is called deep in test logic, including from
pool threads (`run_slice3_vm.run_groups`, `run_m3`, `run_interp_natemu`). It becomes an `Answers` object set
**process-wide at unit start** (a worker runs one suite against one lock), with `with answers.scope(case):` around a
case only to attribute used keys. No `ContextVar`: threads do not inherit them.

Framework user settings that are environment variables today (`TESTKIT_SEED_ANSWERS`, `TESTKIT_BENCH_AT`,
`TESTKIT_BENCH_VCPUS`, `TESTKIT_PART_ARGS`, `TESTKIT_KEEP_OUTPUTS`, `NATEMU_X86_HOST`, `NATEMU_TEST_E_SLOWDOWN`,
`NATEMU_TEST_CACHE_CAP`) become command options or per-machine configuration **[assumed]**.

The "no chores" rule applies to **driver modules** and the logic modules they import: no `subprocess`, `os.environ`,
`argparse` or hard-coded path, only `ctx`. Unit tests (`test_*.py`) may patch the environment and start processes.

### 4.6 Resources: declared, prepared, never discovered

- **Tools** (on the Mac): `tests/resources.toml` gains `[tool.<name>]` with how to get it (`brew = "e2fsprogs"`), the
  binaries, an optional version check. Tools are declared **where they are used**: by a driver, and by an input recipe
  (`testkit/inputs.py` recipes use e2fsprogs, `container`, zstd). The selection's tool set is the closure over drivers,
  their inputs and those inputs' recipes, and it is **always checked**, cache hit or miss, so a Mac that loses its cache
  loses only time.
- **Inputs**: pinned downloads (`[resource.*]`), corpora (`[input.*]`: generator, args, sources; 4.7), recipes (today's
  functions, registered by name), and case expansions (4.3). Each is a cache entry; the input root
  (`testkit.inputs.root()`) and `tools/raw_root.py` go.
- **Artifacts**: today's builds plus every variant build scripts make themselves (`run_k1.py`'s five), builds at a
  revision (`rev='base'`), and patched builds for mutation tests. The four boot cases exclusive because they "build
  natemu in the worktree" become artifact requirements.

Before any unit, the controller: checks every tool; estimates the size of missing inputs and artifacts against free
disk; then builds and fetches (`testkit/prepare.py`, claims unchanged). On failure it prints one message: each missing
tool with its install command (`brew install e2fsprogs zstd acpica`), each failed input with its reason, the disk
shortfall, and the cases each blocks; nothing runs. `tools/natemu-test prepare` is the same steps; `seed_requires`
(QEMU, the x86 box) is added only by `natemu-test seed`. `tools/check_setup.py` reads the same declarations
**[assumed]**.

### 4.7 Corpora, `Program`, answers

Corpora are declared inputs built once (today `run_slice1_faults.py` regenerates the slice-1 corpus with a
`gen_slice1.py` subprocess in each of its 10 cases). `testkit.programs.Program` is the typed description (fields,
`from_json`, `description()`, `with_()`); `Result` wraps the report. **This phase judges keep reading the raw report**
(`result.raw`, today's dict of hex strings), so `run_slice1_faults.evaluate` and its peers move unchanged; the types are
used at the framework boundary (corpus loading, descriptions, the batch protocol). Judges move to typed fields later,
one at a time, under the mutant check (6.4). Answers stay locked per program in `tests.lock` with unchanged keys;
seeding (`natemu-test seed`) keeps the two-run agreement rule.

### 4.8 Batch mode in natemu-host

#### 4.8.1 Measure first

Before any batch code: add `perf::mark` for `prepared`, `run` and `destroyed` in `program::run`
(`crates/driver/src/drivers/program.rs`, which marks only `main` today; `drivers/linux.rs` has such marks), and profile
the Python side of one class-(a) unit on the M2 Max (a question case: one unit, one run). The split decides what this
phase builds: the Python-side work (expansion cached, judging in the worker), stage B, whether one fexc server is kept,
and whether a cheap setting change (for example a smaller `machine.ram` for corpus suites, if mapping 2 GiB is the cost)
gets most of the gain. The result is recorded as a framework case and its numbers go in the plan.

**Go/no-go for stage B.** Stage B is built in this phase (owner direction) unless the measurement shows it saves
nothing beyond noise on the M2 Max or the M4; its gain is then reported as measured (by the bound of 3.2, about 5.7 ms
of a program's cost, or 8.6 ms with one proven fexc server), so nobody expects more from it. Larger gains come from the
Python-side work and from placement, and are reported separately.

#### 4.8.2 Protocol (stage B)

`natemu-host --config LAUNCH RUNTIME serve-programs FEXC` reads one JSON request per line and answers each in order:

```json
{"id": "c0042", "description": "<run-program text>", "work": "/.../c0042", "deadline_ms": 30000,
 "options": {"max_block": 1, "code_shape": true, "guest_state_alias": "0xffff407abcde0000"}, "set": {"engine.fp": "accurate"}}
{"id": "c0042", "ok": true, "report": {"...": "run-program's stdout JSON"}, "stderr": "<everything the run wrote>",
 "status": 0, "ns": {"prepare": 0, "run": 0, "destroy": 0}}
```

`stderr` is the run's whole standard error (45 of the 48 `program_harness` scripts read it; several judge by it:
`teardown:` lines, `s3b:` lines). `status` is what `run-program` would have exited with. `options` is an allowlist of
`run-program`'s `Args` that leave no process-wide state; the rest (forging, tampering, compiler kill or stall,
`--ignore-kicks`, the `io_*` fixtures, mapped holds, the perf log) is refused and such a case is `fresh`. A crash ends
the batch: the request in flight fails with the crash, the host restarts, and that request reruns alone; both outcomes
are reported, and a crash only in batch fails the batch mode, never passes.

#### 4.8.3 Proving the reset

Stage B rebuilds the VM per program, so the risk is process-wide state, not guest state. Three checks, all
framework-owned:

1. **Statics, scanned.** A test in `crates/driver` lists every `static` and `thread_local!` in `crates/host`,
   `crates/driver`, `crates/abi` and `crates/qcow` against one table giving each a batch disposition (refused, reset,
   checked zero, harmless). At aa262cc9 that includes `FORGED_ENTRY` (refused), `perf::LOG`/`FAILED` (perf log refused),
   `sampler::SIGNALS`/`SIGNAL_TOGGLES`, `diag::INSPECT`/`INSPECTING`, `execution.rs` `LOGGED` (first 32 refusals per
   process go to stderr: per process, so batch stderr would differ unless reset), two `SAID: Once`, `OUT`,
   `Channel::new`'s `COUNT`, the `PREFIX_HASHES` thread-local, `compile_cache.rs` `SHARED`, `probe.rs`
   `PRINTED`/`VIEW`, `admission.rs` `SCRATCH`, `crates/abi` `fptrap.rs` `PAGE`, `qcow` `WARNED`. A new static fails the
   test until it has a disposition.
2. **State equality with a pristine snapshot.** A test-only verify mode snapshots, at the first prepare, what a fresh
   process would start from (the statics' values, the freshly prepared backing: resident pages, store and pool
   metadata, initial vCPU and system registers, GIC and timer state as Hypervisor.framework reports it) and compares
   every later prepare against it. It runs on the sampled programs of every run and on every program under
   `--reset-check full` (at the change that lands the batch mode, and at any change to the statics table or the reset
   code). State that cannot be read back is recreated, never reset.
3. **Process invariants, in the reset-check mode only** (the sampled programs of every run, and `--reset-check
   full`): after each checked program, thread count, open file descriptors and mapping count equal the baseline, reported
   in that response; a drift recycles the host and is a batch-mode failure. Ordinary batched programs pay nothing for
   it.

Besides these, a differential check compares full reports (not only answer hashes) of sampled programs batched against
fresh, including right after a "dirty neighbour". The sample rotates so the whole corpus is covered over a stated
number of gates, its size set from the check's recorded cost. Each check is shown to fail: a test-only setting that
skips one reset item must turn it red.

Under stage B every program still goes through VM create, resident load, the initial flush and a cold compile, so the
cold path keeps the coverage it has today. Thousands of VM create/destroy cycles in one process are untried: the first
`--reset-check full` run is also that soak.

#### 4.8.4 Programs that need a fresh process

A driver or case declares `fresh = "<reason>"` from an open list kept in one testkit table (adding a reason is a
reviewed one-line change). Initial reasons from the investigation: `cold-store`, `exit-report`, `wall-clock`,
`init-sipi`, `per-process-random`, `device-lifecycle`.

### 4.9 Scheduling and splitting

- **Per-check records.** Durations are recorded per check, machine and core class (today only per case item: 8,832
  entries on the M2 Max, rewritten whole at each unit end by `testkit/durations.py`). The store becomes append-only per
  suite, compacted on read **[assumed]**. A renamed check starts unrecorded (4.4a); a check with no
  record uses its suite's recorded mean, not "P cores only".
- **Placement.** The E-core slowdown is learned per family from units recorded on both core classes; the probe's
  factor is the default until then. Policy rule 5 (`testkit/sched/policy.py`) is unchanged.
- **Packing.** Intent: cores stay busy and set-up stays a small share of each unit. The packer packs checks into
  units, sizing them per run from the selection's recorded time, the cores and each driver's recorded set-up time; a
  driver declares indivisible groups (checks sharing a boot, a litmus cell, an imperative case). Expensive immutable set-up belongs in a prepared input, not
  in `setup`.
- **Claims.** `needs.exclusive` and `needs.perf` take a reason from one open table (initially `wall-clock`,
  `whole-machine`, `concurrency` (vCPUs truly concurrent, e.g. the WB store-buffering control), `tso`). Builds are
  prepared artifacts. `unit/rust-timed` keeps its wall-clock claim, with nextest built and listed in preparation.
  `k1-c4` and `l4a-stress`, exclusive because they failed under load, stay exclusive as open items.
- **Hangs.** Intent: bound what a hang costs without killing slow but progressing work. A case is killed when it makes
  no progress (no batch reply, serial byte or transcript line) for a time derived from its record on that core class;
  the declared `timeout` is the ceiling.
- **Smoke.** Intent: one cheap example of each kind of behaviour. Smoke is a named subset of checks, each
  under its own name: every suite, variant group and expansion kind is represented; `smoke = true` pins stay (on a case:
  its cheapest checks of each kind; on a check: that check). The
  sample's seed changes deliberately (with the corpus hash or the merge base with `main`), not with every commit
  **[assumed]**. Smoke cost per family is reported in `status` and history; growth is explained in change notes as
  [testing](../../dev/testing.md#efficient-tests) asks.

### 4.10 Multi-Mac, by hand first

`natemu-test plan --across m2max,m4 [selection]` writes a split from each Mac's recorded durations (variants needing a
feature go to a Mac that has it). On each Mac, in its own worktree at that commit, someone runs `natemu-test run --gate
--part PLAN:m4`. `natemu-test combine RUN ...` merges with today's `--with-run` rules, checks the runs share the commit,
and names the Mac of each item. A benchmark selection is refused. Starting parts over ssh is a later addition.

### 4.10a Benchmarks: checks and metrics (owner-approved, December 3)

**One benchmark case is one indivisible group, and its claim is the case's own**: usually one boot on the whole machine,
but a case may be several boots (Speedometer's 3; `run_sampler_cost.py`'s alternating rounds), remote (`remote = true`:
no core of this Mac), or on shared cores (`shared_cores = 2`, the firmware-boot accounts); debug-tier profiles are not
timings. Report cases that start `tools/bench/run.py` themselves (`coldtrip_report.py`, `repmicro_report.py`,
`run_census.py`) call the boot logic through its logic module or `ctx.run_case`, never a subprocess. Inside a case are
two kinds of result, both written through `ctx.results`:

- **Checks**, few and pass/fail under the normal check rules: booted, finished, output verified (today's `VERIFY`
  markers in `tools/bench/run.py`, the end-point line in `tools/bench/boot.py`, the native-model GPRs in
  `tools/bench/run_natemu.py`).
- **Metrics**: named numbers with a unit, one per sub-item, `ctx.results.metric(name, value, unit, better='lower')`
  with its repeats: SciMark's fft, sor, monte-carlo, sparse, lu and composite; a browser benchmark's suites and steps
  (`run_speedometer.py`, `run_desktop.py`); guest workload walls and phases (`run.py`'s `wall_s`, `phases`); boot and
  firmware-boot event times (`boot.py`, `fwboot.py`); micro ns per instruction (`run_natemu.py`); glmark2 scenes, Web
  Tooling tools, census counts. The framework stores each with its machine and conditions (4.10b) and the measured
  revision (for a `--at REV` round, that revision, not the checkout's commit).
- **Value kinds:** a measured number (with its direction); a lower bound (a capped run, shown "> cap", from which
  `bench compare` computes no percentage: `run.py`'s `capped`, `at_least_s`); an exact count with no direction and no
  noise (census counts); a wall with bounds (`wall_bounds_s`, the 50 ms polling uncertainty). The QEMU control's
  version, machine type and CPU model are recorded as its conditions, so a control measured under another pin is not
  reused.
- **Repeats and noise are different.** Repeats inside one run (Speedometer's iterations, rounds) are stored as the
  metric's own detail; cold and warm (`run.py`'s run 1 and run 2) are two metrics, not repeats. **Noise** is the spread
  across runs of the same case, commit, machine and conditions, as AGENTS.md defines it. A case declares its aggregate
  (n runs, median, as the page's "median of 3 boots"), and a side of `bench compare` may be several runs.
- **What feeds baselines:** a run with a failed check (a failed `VERIFY`, a contended run, today's exit 3) or with
  foreign load recorded contributes nothing to baselines or noise.

This replaces each runner's own output shape: today `bench.jsonl` (`run.py` and others), `boots.jsonl`, `fwboot.json`
and `fwboot.jsonl`, `result.json` (speedometer, glmark2, desktop, web tooling), `results.json` (`run_natemu.py`) and the
reports' `report.json` all differ, and `tests/bench/speedometer_ab.py` reads two of them. Analyses (`sample_report.py`,
`census_report.py`, the desktop windows) stay where they are and read the metrics file; their reports stay case outputs.

The terminal shows one line per benchmark: its checks' verdict and its headline metrics (declared by the driver).
`bench compare BASE TIP` (4.11) lists per metric old → new, change in %, noise, and `CHANGED` or `within noise`; its
output is what [benchmarks](../../dev/benchmarks.md) is updated from, with case, machine, commit and date. Converting a
runner keeps its numbers: the stage-5 A/B (6.4) compares the old runner's numbers with the new metrics on one machine.

### 4.10b Machines: the key of every recorded number (owner-approved, December 3)

Every recorded number (metrics, check durations, noise) is keyed by the **machine**, never the chip: a stable id from
the hardware UUID (`testkit/host.py` reads `IOPlatformUUID`; the bench folder already uses it,
`<run>/bench/<machine id>/`) plus a readable name from per-machine configuration. Each record also stores the
**conditions** that move numbers: chip, P and E core counts, memory, macOS version, AC power, and other load seen during
the run.

- History and noise are per machine and per metric; durations per machine and core class.
- A remote case's metrics (the real-x86 reference on the x86 box, recorded through `ctx.remote`) are keyed by **that**
  machine's own id and conditions (CPU model, kernel, KVM or native).
- `bench compare` requires one machine id on both sides. Automatic baseline reuse skips records whose conditions differ;
  a comparison across differing conditions on one machine (a macOS update, battery power) runs only on explicit request
  and is flagged.
- The rule: **no A/B and no ratio across machine ids.** A table may carry the declared reference machine's column (the
  real-x86 control group of AGENTS.md), named with its machine and date, as the benchmark page does today; that column is
  never a change's A/B.
- The hardware UUID identifies a machine; docs and commit messages use its readable name. A re-rented Mac has a new id
  and so starts with no baseline and no noise; that is correct.

### 4.11 Statistics

All read run folders and a per-machine `history.jsonl` (one line per finished run: commit, machine, tier, the
selection's and inputs' hashes, per check verdict and duration; run folders are pruned to 20). Retention intent: enough history to find a baseline,
a case's noise and when a check last changed, at a size that never matters on disk; older lines are compacted to per-case
summaries and failures **[assumed]**. Metric records are exempt from compaction: they are few per run, and they are the
baselines and the noise. All take `--json`.

- `status RUN`: units done, running and queued; results so far; failures; ETA from recorded durations.
- `compare RUN_A RUN_B [--checks]`: verdict changes, per family and unit time ratios; `--checks` compares check names
  and outcomes (conversion parity). Times from different Macs are flagged.
- `bench compare BASE TIP`: AGENTS.md's rules in code: same machine only; each case's difference against its recorded
  noise (spread of repeated runs of one commit on that machine); "within noise", "beyond noise", "within about twice the
  noise: run once more"; reuses baseline runs in history only when the inputs and options hashes match.
- `history CASE|NODEID [--machine M]`.

### 4.12 uv

`testkit/pyproject.toml` and `uv.lock` replace `testkit/requirements.in` and `requirements.lock`. `tools/natemu-test`
checks for uv itself (it starts before the framework) with an install hint, then `exec uv run --locked --project testkit
python -m testkit "$@"`. The Python version is pinned (`.python-version`); uv uses an installed interpreter and does not
download one (`python-downloads = "never"`), so no fetch happens outside `tests/resources.toml` **[assumed]**. uv joins the
README's Homebrew line.

### 4.13 The `boot-natemu` start-up regression

Facts: `boot-natemu` times from `t0` to the end-point line (`tools/bench/boot.py` through `testkit/boot_timing.py`).
Since the MU clean-up `t0` is taken before `Natemu.start()` (compile-cache check, `mkdir`, the launch file written with
`tomli_w`, two log files opened, `Popen(start_new_session=True)`), where before it preceded a plain `Popen`. natemu then
parses its CLI, scans the environment (`refuse_removed`), loads the launch (`flags::load`) and only then marks `main`
(`crates/cli/src/main.rs`), so existing marks cannot see start-up. The serial file is polled every 50 ms.

Method (first task, one Mac, `boot-natemu` at the pre-clean-up commit and at the tip): mark `process` first in `main`;
record absolute monotonic times on both sides (harness `t0`, just before `Popen`, end-point arrival; natemu `process`,
`main`, `prepared`, first serial byte); one run each side, a second only where a part is within twice the noise. The fix
goes where the time is; the commit carries the A/B. No cause is claimed here.

## 5. Before and after

**Slice-1 faults.** Before, 10 entries like

```toml
[suite.cases."faults-1@3"]
argv = ["env", "NATEMU_TEST_GUEST_STATE_ALIAS=0xffff407abcde0000", "python3", "tests/faults/run_slice1_faults.py",
        "--max-block", "1", "--shard", "3/5", "--launch", "{launch}", "--fexc", "{fexc}", "--out", "{out}"]
```

and a script with an argparse `main`, `program_harness.release_build()` (`NATEMU_PREBUILT`), the corpus regenerated per
case, the alias read from the environment, the full expansion recomputed in every shard, one `subprocess.run` per
case, results written and `sys.exit`. After: the TOML of 4.4 (two cases, the block size a matrix key, no shards; check names as today) and

```python
class Slice1Faults(ProgramCorpus):
    requires = Requires(inputs=['slice1', 'i7'], artifacts=['natemu', 'fexc'])
    @dataclasses.dataclass
    class Params:
        corpus: str = 'slice1'
        probes: bool = True
        window: bool = True
        paging: bool = True
        max_block: int = 0
        guest_state_alias: str | None = None
    def cases(self, ctx):            # prepared once, cached; today's expectations() and probes(), unchanged
        return expectations(ctx, ctx.input(ctx.params.corpus), ctx.params)
    def runs(self, ctx, case):       # one run per expanded case, one check
        yield Run(case.name, case.description, options(ctx.params))
    def judge(self, ctx, run, result):
        yield evaluate(run.case, result.raw)   # today's evaluate(), unchanged
```

Same check names, same expectations; the expansion runs once instead of ten times, and the scheduler packs its checks into units.

**io-coverage.** Before: an argv with `--launch`, `--natemu`, `--out`; inputs at `RAW_ROOT /
'io3-block-20261108-01/...'`; the VM lock taken unless `NATEMU_VM_LOCK_HELD`; e2fsprogs from a manifest filled from
`/opt/homebrew/opt/e2fsprogs`; a `self-check` subcommand. After: `IoCoverage(LinuxBoot)` with `requires =
Requires(tools=['e2fsprogs', 'qemu-img'], inputs=['io3-block', 'debian-kernel-deb'])` and `run(ctx, case)` holding
today's flow with `ctx.natemu` sessions and `ctx.run`; `self_check` becomes a unit test of the judge.

**fexc precision.** Before: `argv = ["env", "FEXC={fexc}", "python3", "tools/fexc/verify_precision.py", "--shard",
"2/4"]`, one `fexc` per compile plus a disassembly (`fexc-precision-2` ran 11.6 min on an E core). After: a `Static`
driver whose checks compile through `ctx.fexc()`. The served compiler must return what the checks read (the CLI's
disassembly and dumps, which `--serve --report` drops today), and `test_serve.py`'s equivalence is extended to it.

## 6. Migration

### 6.1 Landing

The phase lands on `main` in stages, each verified (6.4) before it merges; there is no long-lived rewrite branch
(decided). From the commit that converts a script, `testkit/tests/test_layout.py` forbids argv cases for that script.
The cut-over order (6.3) is published in the plan so in-flight branches know when their tests must be drivers.

**Mid-phase rule.** A new case of a script not yet converted may still be an argv case; a new script whose shape has a
landed base driver must be a driver; a new case of a converted script is a driver case.

### 6.2 API spike before fan-out

Stage 0 (serial): `testkit/drivers`, `ctx`, the locked check manifest and expansion as input, the check-level run loop
for `ProgramCorpus` (4.4a), declared resources, uv,
per-check records, `status`/`compare`/`history`, the 4.8.1 measurement and the 4.13 investigation. Then one serial spike
converts the hardest script of each shape (`run_slice3_vm` contain and kicks, `run_k1`, `run_pcid_mutations`,
`run_io_coverage`, `run_fw_boot`, one bench runner), throwaway if need be, until the base drivers and `ctx` stop
changing. Only then do streams fan out.

### 6.3 Order and the two-commit conversion

The unit of conversion is one script and every case that uses it, in import-graph order, leaves first:
`tests/lib/run_slice1_vm.py` (imported by 42 scripts), `run_slice1_faults` and the faults scripts, `run_slice3_vm`
(imported by 18 system scripts), then system, then the rest; bench after `run_io5`. During the phase a module is
imported under one name only (the package name; the old bootstrap line is removed per module as it converts), so no
module state exists twice.

Each conversion is two commits:

1. **Split** under the old harness: the script becomes a logic module (expansion, judges, no I/O) and a thin `main`;
   outputs byte-identical, the case runs green.
2. **Swap**: `main` is replaced by the driver; the logic module's diff is empty. One named exception: converting a
   library module (`tests/lib/run_slice1_vm.py`, imported by 42 scripts) also changes its importers' import lines to the
   package name in the same commit; reviewers accept that mechanical edit and nothing else.

Fan-out after the spike: streams by import-graph subtree in separate worktrees on separate Macs (M2 Max main runner,
M3 extra capacity, M4 shared and AFP variants, the x86 box for amd64 inputs), each stacked on the integration head,
one heavy run per Mac, disk checked before a worktree starts. Authors and reviewers are different agents; each base
driver change is reviewed before code.

### 6.4 Verification of each stage

1. The empty logic diff of each swap commit.
2. **Mutated builds:** a standing set of mutated natemu builds (the `run_pcid_mutations.py` table plus a few generic
   mutants). Green parity cannot show a dropped assertion; this can, where mutants bite. Intent: each converted script
   meets at least one mutant that turns some of its checks red, at a cost that never competes with the gate. Steps: a
   mutant runs only against scripts whose checks it can reach; the old form's result per mutant is recorded once and
   reused; each stage runs a sample (every converted script against one mutant that reaches it); the full set runs once
   at the end of the phase. These runs go to idle Macs, in the queue at low priority.
3. `compare --checks` of the same commit on the same Mac, old against new: same check names and outcomes. The old
   side's run is kept (`keep` file) against pruning.
4. The locked check manifest: from conversion on, a lost check is a `stale-lock`.
5. The affected run, and the gate at the stage's merge into `main`.
6. Bench runners: one same-machine A/B of old harness against the new driver per runner kind, against known noise,
   before the stage merges (4.13 shows a harness change can move a benchmark).

### 6.5 Removal

When the last script is converted: `testkit/harness/runner.py`, `program_harness`'s argv path, `testkit.inputs.root()`,
`tools/raw_root.py`, `tests/lib/shard.py`, `testenv.require_framework`, the old result builders and the `NATEMU_*`
plumbing go. Preconditions: the 9 run scripts no family references (`run_fio_admission`, `run_fio_baselines`,
`run_io_quiet`, `run_io_soak`, `run_serial_stress`, `run_virtio_block`, `run_virtio_rng`, `run_i5a_faults`,
`run_fault_around_mutations`) are converted, moved to `tools/` or deleted on purpose; the family-local harness classes
are gone; `--diff`'s live-QEMU rerun has a driver successor (`run --diff` with `ctx.answers` live); `install_signed`
into `target/` is replaced by artifacts; a fast single-case path exists for debugging (`run --repro`, and
`--testkit-inprocess`, which exists today). The layout test then enforces the rules of 4.5 for every driver module.

## 7. Risks

| Risk | How it is retired |
| --- | --- |
| Batch mode leaks process state | statics scan over four crates; pristine-snapshot equality; process invariants per program; differential sample; `--reset-check full`; each check shown to fail |
| A conversion weakens a test | two-commit conversion with an empty logic diff; mutated builds; `compare --checks`; locked check manifest |
| The API does not fit real scripts | `run(ctx, case)` in every base driver; the spike on the hardest scripts before fan-out |
| Expansion cost or seed-mode QEMU in the wrong place | expansion is a prepared input under the prepare claim, cached, loaded per unit slice |
| Records lost at conversion | check names kept where they exist; a per-swap id rule; suite-mean estimate for renamed checks |
| The check-level run loop breaks scheduling | lands for `ProgramCorpus` first; fake-driver loop tests shown to fail first; case-level vs check-level `compare --checks`; a dead unit's in-flight check rerun alone and never green |
| Leaks that move between runs | each unit's order recorded; `run --repro RUN:UNIT` |
| Module loaded twice during the phase | one import name per module; bootstrap removed per converted module |
| Bench numbers move with the harness | `t0` defined once in `Bench`; A/B per runner kind before merging |
| uv absent or offline | checked by `tools/natemu-test` before anything; `uv run --locked` works offline from its cache |

## 8. Success

Measured as ratios on a **fixed selection**, the gate's content at aa262cc9, so tests added during the phase do not
hide gains or losses; each number names its selection, machine and commit, from framework runs. They are reported, not
the definition of done.

- Gate wall and unit time on the fixed selection, end against start, on the M2 Max and the M4 (the M4 baseline is
  measured at the start of stage 0).
- Cost per check (gate test time / checks) on the fixed selection.
- Per-program overhead of class-(a) programs, against the 4.8.1 measurement.
- Serial exclusive time, and the share of exclusive claims whose reason is a check's own need.
- Smoke cost per family against its count of represented behaviours.
- Driver modules: argv, environment reads, process starts, hard-coded paths: none (layout test).
- Lines of test code per family, before and after, with no check removed (mutated builds).
- Missing prerequisites: always all listed before any VM starts.

The phase is done when every script runs as a driver, the removal of 6.5 has landed, and the gate passes at that commit.

## 9. Left to the builder

- The implementation plan: chunking, the published cut-over order, the spike's scope.
- The batch protocol's remaining fields and the final `options` allowlist from the scripts' calls.
- The lock layout of the check manifest (names per suite and variant, or counts and hashes for very large strata).
- The packer's sizing, the reset-check rotation, the progress-timeout derivation, the smoke sample growth: each from
  recorded runs and `replay`.
- `history.jsonl`'s format; noise computation with the benchmark page's method.
- Hook names where a real driver shows a better one; the shapes and the `ctx` surface grow only by review.

## 10. Decisions

Owner direction (December 2-3): driver classes and `ctx`; declared resources; batch mode included this phase, after
the measurement; stage C designed separately later; landing on `main` in stages, each verified; the check is the identity, units are scheduling only, smoke is named
checks, hand-made shards removed (December 3);
judges on the raw report this phase; multi-Mac by plan/run/combine first; test value in its own spec and stream.

**[assumed]**:
- Framework user settings in environment variables become options or per-machine configuration (4.5).
- `tools/check_setup.py` reads the tool declarations (4.6).
- The duration store is append-only per suite (4.9).
- The smoke seed changes with the corpus hash or merge base, not every commit (4.9).
- uv uses an installed, pinned Python and never downloads one (4.12).
