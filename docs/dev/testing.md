# Testing natemu

`tools/natemu-test` runs natemu's tests on any Apple Silicon Mac. The first run on a machine builds or downloads what
the tests need (natemu itself, the fexc compiler, test programs, pinned tools) into a cache shared by all your
checkouts; later runs reuse it. Nothing has to be copied from another machine.

## Requirements

Install the [natemu build tools](../guide/setup.md#without-the-wizard) and Python 3.11 or later.
If `python3 --version` reports an older version, put the newer Python first on your PATH.
Install the additional tools for the test suite.

```sh
brew install glib pixman zstd nasm e2fsprogs acpica dtc
```

Tests that build Linux inputs or seed reference answers locally also use Apple's `container`.
For local builds, run `brew install container` and `container system start`.

Run `tools/workspace check --tests` from the checkout to check prerequisites. Each test run
also reports missing tools for the selected cases before it starts work.

## Everyday commands

This section is enough for most work; the ones after it are the reference.

```sh
tools/natemu-test run                        # what your change concerns: natemu's unit tests, every family's smoke
                                             # cases, and the families whose paths you changed since main
tools/natemu-test run tests/fp               # one family
tools/natemu-test run tests/fp -k i8-shifts  # the tests in it whose name matches
tools/natemu-test run 'tests/system/family.toml::k2/k2-cost'           # one case
tools/natemu-test run --tier smoke           # a small sample of every family
tools/natemu-test run --gate                 # everything but campaigns, benchmarks and debug cases
tools/natemu-test run --tier bench -k guest-zstd                       # the benchmarks whose name matches
tools/natemu-test run tests/unit -k framework  # the framework's own tests; else run only if it changed

tools/natemu-test submit [as for run]        # the same in the background: prints the run's id
tools/natemu-test status                     # each run's passed and failed so far, the test it is in, when it ends
tools/natemu-test status RUN                 # one run
tools/natemu-test wait RUN                   # wait for it; exits with its status

tools/natemu-test lock tests/fp              # after changing its checks or a locked answer; commit the locks
tools/natemu-test run --help                 # every option
```

- **What to run.** While iterating, the narrowest selection that shows your change works. Before a change that can alter
  what natemu does is merged, the gate ([when](#when-the-gate-is-needed)); say which tier ran.
- **Failures** exit with status 1. The run's folder is `.natemu/runs/<id>/`: `junit.xml`, logs under `units/`,
  a failed check's files under `out/<family>-<suite>-<case>/<group>/` (benchmarks: `bench/`, campaigns: `campaign/`).
  [Other results](#what-a-result-means) than passed and failed are listed below.
- **A mistyped** test id, path or `-k` is refused at once, with the closest names that exist.
- **Waiting is normal:** runs from every checkout share the machine through one queue.
- **Over ssh**, start the command with `eval "$(/opt/homebrew/bin/brew shellenv)"; ulimit -n 61440;`.

## Running tests

`run` without a tier or a path looks at what you changed since `main`, committed or not. Files no family claims are
listed so you can decide whether to widen the run. On a branch far from `main`, `--base COMMIT` diffs against that
commit instead (for example the commit your previous run tested), so only what you changed since then is selected. Any
pytest selection works (`-k`, node ids). `run`, `submit` and `prepare` first collect a named selection (a few seconds);
one that matches nothing exits with status 4 before anything is queued or built.

**Running on another Mac over ssh.** A login over ssh gets a soft open-file limit of 256, too few for a natemu boot
(it fails with `fexc channel: shm_open: Too many open files`): `ulimit -n 61440` is macOS's per-process maximum
(`kern.maxfilesperproc`). For non-interactive ssh, set up Homebrew on PATH as shown above.
A clone there also needs a local `main` branch: `run` diffs against it, and the
`fexc-replay` case builds the compiler at the checkout's merge base with `main` (without one it fails with "no merge
base with main").

Runs from different checkouts and agents share the machine safely: each test asks the machine's queue before it
starts. Tests that need the machine to themselves (timing bounds) run in *exclusive windows*: queued exclusive tests
from every run go back to back once the machine is idle, then shared work gets its turn again. A quick run waits at
most for the window in progress. Between runs of the same priority the queue is fair: the run that has had the least
machine time goes first, so a one-test run is not held behind a six-thousand-test one, and a run that has had nothing
for 30 minutes goes to the front. VMs started outside the framework through `tools/vmlock.py` queue the same way.
`tools/natemu-test replay` replays recorded runs through these rules, without running anything: use it to check a
scheduling change.

`status` shows the queue and, for each running unit, the test it is in (cases that run as one batch are named by the
first) with the time left of its recorded duration. For each run it shows the tests passed and failed so far (known
bugs are not failures) and the soonest it can end: its queued work with the machine to itself, from the durations
recorded here. A run started by an older checkout records no progress.

`tools/natemu-test prepare --tier bench` builds and fetches what a selection needs (the same selection as `run`) and
runs nothing. Preparation only claims the machine when something is missing; what is already in the cache is just looked
up.

A driver's output is deleted as soon as its group of checks passes (`run --keep-outputs` keeps it all, benchmarks always
keep theirs); a flaky one keeps both attempts'. The 20 newest runs are kept, and any run folder with a file named `keep`
in it.

At the end of every run a `times` section says where the time went: start-up and collection, preparation (what was
built and what came from the cache), the tests themselves, and the report, with each family's share and its longest
unit. `tools/natemu-test times [RUN] --detail` shows it again later with the cleanup after the run, every unit split
into queue, start-up and test time, and the slowest requirements to prepare.

Every result, of a case and of each check in it, is also a line of the run's `checks.jsonl`, written as it arrives, so a
run that is still going can be read: id, outcome, seconds, attempts and message. `tools/natemu-test compare OLD NEW
[--json]` (run ids or run folders) names the checks lost, gained and with another verdict, and gives each family's time
when one machine ran both; it exits with 0 only when both runs have the same checks with the same verdicts.

## When the gate is needed

The full gate (`--gate`, passing at that exact commit) is for changes that can alter what natemu does, before they
merge into `main` or an integration branch:

- code on a shared path: code identity, dispatcher and lookup tables, resident entry and exit, register save,
  admission, the FEX fork or fexc's output;
- the build: toolchain or dependency pins, build flags, the FEX submodule;
- a change set that closes a plan's task or checkpoint.

A change confined to one area the framework attributes to its families gets `tools/natemu-test run` (the affected
families plus every family's smoke cases). If `run` lists files no family claims, attribute them or run the gate.

**Test-only changes.** A change only to tests and the test framework (nothing under `crates/`, `tools/fexc/` or
`third_party/FEX`, and nothing natemu or fexc is built from) needs no gate. It re-runs instead:

- every test it adds or changes, and each new check shown to fail when it should (run it once against a deliberately
  wrong input or a reverted fix), so a check that cannot fail does not pass for one that works;
- every test that uses changed framework code, a changed recipe, script or image, or a changed expectation. An
  expectation is anything that decides a verdict without being the test itself: expected-failure and flaky lists,
  recorded answers, fingerprints and locks, timeouts, verdict rules. Changing one counts as changing every test it
  applies to, because it can make a failing test pass.

`tools/natemu-test run` selects the first and most of the second, but not the campaign suites: for a campaign suite
whose recipe, driver or expectations changed, add `--tier campaign -k SUITE`. A shared script counts for every suite
that uses it: `tools/correctness/run-libm.sh` is in both the `libm` and `libm32` recipes, so a change to it re-runs
both. Where a change reaches testkit's core (the scheduler, the run loop, collection, the lock format), every test uses
it: that is the gate.

No gate at all for docs, comments, plans and READMEs, or for pushing a work branch; its gate comes when it merges.

**Exception:** the user may explicitly bypass the gate for a given merge or push. Record the bypass (in the commit
message or the merge description) and the tier that did run.

## How much to run

Build and prove prototypes fast; enforce quality and performance guarantees once, pooled at checkpoints:

- **While prototyping or iterating:** run only what you need to check that the change reaches its goal and doesn't
  break the path you are touching (for example a target workload or a narrow `tools/natemu-test run tests/fp -k ...`).
  Do not pay for broad test suites or per-fix benchmarks before the change set achieves its goal.
- **At a checkpoint** (when a pooled change set is ready to keep, review or merge): once for the whole change set, run
  `tools/natemu-test run`, or `--gate` where [When the gate is needed](#when-the-gate-is-needed) requires it, plus the
  other heavy runs (multi-vCPU stress, campaign boots, benchmarks that decide or update numbers), in the queue, not
  between fixes.
- **A failure at a checkpoint** sends the work back to quick iteration, with the failing case added to the narrow set.
- **Report which tier ran.** A narrow or affected pass never stands in for the gate.

## Machines and resources

- **Spread large runs across Macs.** A gate can be split by family across Macs at one commit and the verdicts
  combined (AFP variants on a Mac with AFP, `--complete` and `--with-run`: [What a result means](#what-a-result-means)).
  Benchmarks never combine Macs. Split it by recorded time, with work for efficiency cores on every Mac: the full run of
  December 23 took 12 min on two M4s and an M3 Air together, against 39 min with all of `system` on the Air.
  Nothing joins the parts: check that their `coverage.json` items together are the list of `--gate --collect-only`.
- **Check disk before starting parallel worktrees.** Each builds its own `target/` (several GB); delete it once the work
  is merged. A Mac low on space: `NATEMU_TEST_CACHE_CAP=10G tools/natemu-test gc`.

## Efficient tests

The suites grow with every feature; that is expected. What stays low is the cost of each check: a test's time goes
into the behaviour it checks, not into setting it up.

A practice that applies to many tests belongs in the framework, not in each test: the framework shares set-up,
shards, places long units by their recorded time, and reports where the time went; a test only declares what it needs.

- **See where a new test's time goes** (`tools/natemu-test times RUN --detail`) and give its cost, and the Mac, in the
  commit.
- **Share expensive set-up.** Many small programs share one process and many checks one boot, unless start-up itself is
  what is tested (cold compile and code store, stop and crash reports, exit status, watchdog, INIT/SIPI start state,
  device lifecycle); a suite that needs a fresh process per program says which of these it checks.
- **Spread the work.** Shard long suites across cores and Macs; claim the machine exclusively only for wall-clock
  checks.
- **Smoke is a quick sample** of each family (a case's `smoke`: some checks, or all); whole corpora belong in the gate.
- **Run a variant** (block size, AFP, floating-point mode) over a whole corpus only where it changes what is checked.
- **Say in the change notes** how much a change adds to the gate's unit time, and why.

## What a result means

Besides passed and failed (a failure fails every run, exit status 1):

| Result | Meaning | Fails the run |
| --- | --- | --- |
| excluded | the family's rule says this case does not apply to this variant (the reason is shown) | no |
| not-runnable | this machine cannot run it, for example a variant that needs AFP on a Mac without it | a gate, unless covered or accepted by a person (below) |
| stale-lock | the test's locked answer no longer fits its inputs, or the case has no answer yet: re-seed; for a driver, `checks.lock` does not list exactly the checks it makes | yes |
| build-failure | an input built here differs from the locked one, or a build failed | yes |
| unpreparable | a download or other preparation failed (no network, upstream gone) | yes |
| exclusion-changed | the family's rule now excludes other cases than its lock records | yes |
| unsupported | natemu stopped at a declared limit of the program harness, or a driver's check says why it could not judge | no |
| flaky | a check failed, then passed on the one rerun its case may have ([flaky tests](#flaky-tests)); shown first in the summary | no |
| missing | a check that was due but not reported, or that only one of two attempts reported | yes |
| measured | a benchmark passed, but the machine was not idle: its numbers are recorded as invalid | no |
| unlocked, duplicate | a [driver](#a-test-driver) reported a check that is not in `checks.lock`, or one twice | yes |
| known-bug | a check failed as a known natemu bug says it does ([known bugs](#known-bugs)) | no |
| known-bug-passed | a check a known bug names passed: remove the entry if the bug is fixed | no |
| reused | an identical earlier run's output, checked again against the current lock | no |

A run that fails exits with status 1, and so does `tools/natemu-test wait RUN` for it; a gate also fails when it
selected nothing.

A campaign (`--tier campaign`, `tests/correctness`) judges each test it runs by that test's own verdict, and adds:

| Result | Meaning | Fails the run |
| --- | --- | --- |
| expected-fail | the test failed and its suite lists it in `expected`, with the reason | no |
| unexpected-pass | the test passed although `expected` lists it: remove the entry | yes |
| flaky | the test is listed in `flaky`, failed, and passed when its part was rerun; one that fails twice is failed | no |
| missing | the image lists the test, but the run never reported it (the guest crashed or hung) | yes |
| stale-entry | an `expected` or `flaky` entry names a test the image does not have (renamed or removed?) | yes |
| changed | the test failed otherwise than its recorded failure (`libm32`) | yes |
| unverified | the test ran to the end, but nothing checks that its output is right | no, and never a pass |

A suite's `part_args` are options of the campaign's own runner, added to each part's `part=` word on the kernel command
line; the stress suite uses them to run a small smoke size (`scale=0.05,timeout=20`). `--set param.part_args=...`
replaces them for one run: `SUITE:ARGS` for one suite, several separated by `;`, an empty ARGS meaning none (the
runner's defaults). `tools/natemu-test run --tier campaign tests/correctness/family.toml -k stress --set
param.part_args=stress:scale=1,timeout=240` is the original full-size stress-ng campaign, and
`--set 'param.part_args=stress:scale=1,timeout=240;litmus:'` runs both at full size. A value without `SUITE:` applies to
every suite of the run that no entry names.

Each part boots its own VM and claims as many cores as that VM has vCPUs, at most the suite's `needs.cores`: public's
1-vCPU parts claim one core each, so they run side by side. A suite whose runner starts one mostly single-threaded
program at a time (libm, OpenSSL and the like) claims at most two, about what its VM keeps busy.

A Mac with every feature (an M4) runs everything alone. On a Mac without one, a gate in which everything that ran passed
ends not passed, under a red line such as `ALL TESTS PASSED, BUT 8 TESTS DID NOT RUN ON THIS MACHINE`, the list of them
and three ways to close it, each a later command. Nothing is asked while the run goes (a prompt would block a run nobody
watches); an agent that ran the gate hands the choice to the user and then runs the command for it:

1. **Ignore those tests (risk: high).** Nothing has checked them on this commit.
   `tools/natemu-test run --gate --complete RUN --accept-not-runnable` on the same machine runs nothing again and passes
   the gate without them; the flag records a person's decision and is never a default.
2. **Run only those tests on a machine that can (risk: medium-low).** There, on the same commit:
   `tools/natemu-test run --gate --complete RUN` (RUN being the first machine's run folder, copied over) runs only what
   that run reported not-runnable, or has no result for, and gives the verdict of both runs together. RUN must be a gate
   that ran to its end.
3. **Run the whole gate again on that machine (risk: low).**

The other way round, a gate can count another machine's run of the same commit:
`--gate --with-run .natemu/runs/<id-from-the-M4>` counts the variants this Mac cannot run as covered where they passed
in that run. `--require-real afp` places "AFP absent" variants only on a Mac that really lacks AFP instead of hiding it
on one that has it. Such a mosaic is for correctness runs only, whose pass and fail do not depend on the machine.

## Writing tests

A family is a folder under `tests/` with a `family.toml`. It declares its inputs, its suites, the variants to run, what
each suite needs from the machine, and the source paths it covers:

```toml
[family]
name = "fp"
covers = ["crates/runtime/src/fp/**"]          # changes here select this family

[input.i8]
generator = "tools/reference/gen_i8.py"         # builds the corpus on any machine
args = ["--seed", "20261030", "--random", "60"]

[[suite]]
name = "i8"
kind = "deterministic"                          # compared with a locked answer; "judged" for code that decides
harness = "programs"                            # small programs; most suites name a `driver` instead (below)
input = "i8"
reference = "qemu"                              # what produces the answers when seeding: qemu or x86
matrix = { "engine.fp" = ["fast", "accurate"], "host.afp" = [true, false] }
needs = { cores = 1 }                           # or exclusive = true + why, perf = true, mixed = true
smoke = ["i8-forms-000"]                        # the cases of the smoke tier, or true for all
batch = 256                                     # cases per worker process
```

`mixed = true` beside `perf = true` lets a case that claims more cores than the Mac has performance cores take the whole
machine instead, so its vCPU threads also run on efficiency cores (`smp` and `litmus`: two 4-vCPU VMs at once). Not on
an M1, whose efficiency cores have no TSO: there such a case is not-runnable unless the Mac has that many performance
cores.

A unit without `perf` runs on an efficiency core when no performance core is free, but only if it ends sooner there than
by waiting for one. How much slower efficiency cores are (about 3x on an M2 Max) is measured once per Mac and macOS
version, in about 6 s at the first `natemu-test` start with nothing else running, and cached; `tools/natemu-test status`
shows it. `NATEMU_TEST_E_SLOWDOWN` overrides the factor (1 turns this off). So a long unit is not started on a slow core
near the end of a run, and recorded durations are kept in performance-core time.

Each combination of matrix values is its own test, named like `i8-forms-000[afp=False,fp=fast]`. `engine.*` and
`machine.*` keys are natemu settings (a driver's launch table takes them [as placeholders](#a-cases-launch)), `param.*`
keys parameters of the driver; `host.<feature>` keys are requirements on the Mac (features are listed in
`tests/features.toml`). A machine with a feature also runs the variants that need it absent by hiding it: the feature's
`hide` settings reach every natemu the variant starts ([A case's launch](#a-cases-launch)).

Where x86 leaves a result to the processor, a locked answer would pin one processor's choice. A programs suite with
`judge = "approx"` judges RCPPS, RCPSS, RSQRTPS and RSQRTSS by the Intel SDM's rules instead
(tools/models/afp_fp/approx.py): any result within the SDM's error bound passes, the results the SDM fixes are
required, and the rest of the program is still checked against the locked answer.

### A test driver

A test is a class, its *driver* ([`testkit/driver.py`](../../testkit/driver.py)). `family.toml` names it; the framework
imports it, calls its methods and turns the checks it reports into results. A driver has no `main` and no options, and
it is never started by hand. [tests/README.md](../../tests/README.md#adding-a-test) lists the steps to add one.

Two methods are enough: `groups` says what there is to check, `judge` (or `run`) gives the verdicts. This one, shortened
from `tests/system/icebp.py`, runs small programs, each in a natemu-host of its own:

```python
import sys, pathlib; sys.path.insert(0, ...); import testenv   # the first line of every file here: copy it whole
import run_icebp as logic                                     # this test's programs and what each must show
from testkit.driver import Check, Driver, Group, Run

class Icebp(Driver):
    def groups(self, ctx, case):
        for variant in ('icebp', 'watch-nop'):
            text, labels = logic.program(0, variant)          # the program, and labels the verdict needs
            yield Group(variant, runs=(Run(variant, text, deadline=30),), data=(0, variant, labels))

    def judge(self, ctx, case, group, results):               # `results`: {run name: Result}
        r = results[group.name]                               # r.status, r.report, r.stdout, r.stderr, r.elapsed
        errors = logic.judge(r.report if r.status == 0 else None, *group.data)
        yield Check(group.name, 'fail' if errors else 'match', errors)
```

A test that boots a guest, or reacts to one, writes `run` instead of `judge` and reports with `ctx.check`:

```python
class Banner(Driver):
    def groups(self, ctx, case):
        yield Group('banner')                                 # no `checks` given: one check, named like the group

    def run(self, ctx, case, group):
        launch = case.launch.set('boot.kernel.image', str(ctx.need('debian-netboot-linux')))
        with ctx.natemu(launch) as vm:                        # the VM is stopped when the block ends
            seen = vm.wait_for(r'Linux version', timeout=60)  # searches the serial output, vm.serial()
        ctx.check(Check(group.name, 'match' if seen else 'fail', [] if seen else ['no kernel banner']))
```

`tests/devices/control_socket.py` is a real one.

A small program is text, one item a line: `rip ADDR`, `gpr` and 16 values (rax rcx rdx rbx rsp rbp rsi rdi r8 to r15),
`code HEX`, and where needed `memory ADDR HEX`, `region ADDR SIZE`, `rflags N`, `cpl 0` and others
(`crates/driver/src/drivers/program.rs`). It ends where its code ends. `r.report` is its end state: `stop` (`reached`
when it got there), `reason`, `rip`, `rflags`, `gpr` in the same order, `memory`, `xmm` and more. `assemble` in
`tools/reference/ref.py` turns Intel syntax into bytes. `family.toml` names the class and gives each case its parameters
(`tests/faults`):

```toml
[[suite]]
name   = "slice1"
driver = "slice1_faults:Slice1Faults"           # MODULE:CLASS, a module of this folder or another family's; no harness
uses   = ["natemu", "fexc"]                     # all it needs from outside ("What a case uses" below)
matrix = { "param.max_block" = [0, 1] }         # `param.x` sets a parameter of the driver
launch = { machine = { ram = "2G" } }           # natemu's settings ("A case's launch" below)
batch  = 500                                    # groups per worker process
[suite.cases.i7]
uses   = ["corpus-i7"]                          # added to the suite's
params = { corpus = "corpus-i7", probes = false }   # fields of the driver's `Params`; an unknown name is an error
smoke  = 32                                     # that many checks spread over the list, or true for all
```

`Params` is a dataclass inside the driver; its values are `case.params`, and a field without a default must be given. A
case may name its own `driver` where one suite's cases are run by different classes.

- **A check** is the smallest thing with a verdict and has one name, `SUITE/CASE::CHECK[VARIANT]`, for selection, known
  bugs and results. Its outcome is `match` or `fail`, more rarely `unsupported`, `not-runnable` (not judged, with the
  reason), `excluded` or `deviated` (both count as passed). Checks that share runs or a judgement are one **group**,
  which lists them in `checks`. Naming one check runs, and reports, its whole group.
- **`groups(ctx, case)`** runs once per case in each run, in a process of its own before any test starts, and gives the
  same answer on every Mac: it cannot start a VM or ask about the machine. What it puts in a group's `data` is pickled
  for `judge` and `run`.
- **`ctx`** is the only way to the outside, and gives only what `uses` names: `out` (the group's folder, kept when it
  fails), `need(NAME)` (the path of a build, input or download), `run(TOOL, ...)`, `program` and `programs` (one or
  several `Run`s), `natemu` (a VM), `check`, `metric` (a number of a benchmark). `groups` has only `out`, `need` and
  `run`. A new driver's module does not import `argparse` or `subprocess`, read environment variables or name a fixed
  path; `testkit/tests/test_layout.py` checks it.
- **A failed or timed-out run is a result**, not an exception: `status` is the exit status, or `'timeout'`. Another
  failure must not pass for the one a negative control is about: judge that it failed at the intended check, for the
  intended reason, and that no run of it timed out or died.
- **Other keys of a case:** `timeout` is the seconds one group may take (3600 unless given). `needs`, `launch` and
  `rerun` ([flaky tests](#flaky-tests)) are as for a suite; `seed_only` cases run only when
  [seeding](#seeding-and-locks). `why_long` says what the time buys; the end of a run names the cases over 100 s that
  lack it. In a suite with `kind = "bench"` a case has the machine to itself, unless it names its `needs`, and keeps its
  files.

**Not drivers:** program lists (`harness = "programs"`), the campaigns (`campaign`), the unit suites (`units`) and
`tests/system/hvf_asid.py`, which has a harness of its own.

**A check cannot vanish.** `tests/<family>/checks.lock` lists every check;
`tools/natemu-test lock tests/<family> [SUITE]` writes it, and a lost check is a deleted line in review. A case or
variant that is in the lock but no longer in `family.toml` stops every run of the family. If `groups` and the lock
differ, nothing of the case runs (`stale-lock`). A check that is locked but not reported is `missing`, one reported
under an unknown name `unlocked`, one reported twice `duplicate`. An exception, clean-up included, is one more failing
result, `GROUP(error)`; so is a worker that died or ran out of time, `GROUP(worker)`: the group it was in fails, and the
groups it had not started run once more. Known bugs and reruns excuse none of these.

### Known bugs

A natemu bug a test catches never blocks a run: list it in the family's `known-bugs.toml` as `[bug.<id>]` with a `note`,
`cases` (patterns over the test's id after `family.toml::`, `*` and `?` wildcards) and `message`, a regular expression
that every line of the failure must match as a whole. The test keeps running; that failure is reported as `known-bug`,
grouped by bug, and a pass as `known-bug-passed` (remove the entry). Neither fails the gate. Any other failure of the
same check still fails, and an entry never excuses a missing check, an error (an exception, a crash) or a dead worker
(testkit/known_bugs.py).

### Flaky tests

A flaky test is fixed at its cause. Until then a case may say `rerun = "<the reason, and the work that tracks it>"`: a
group of it that fails runs once more. A check that failed and then passed is `flaky`: shown first in the summary, both
outputs kept (`<group>.first` and `<group>` in the case's `out/` folder), and not a failure of the run or the gate. A
check that failed twice failed. Only checks that ran and failed are rerun: an exception, a crash or a check reported
twice or under an unknown name fails at once, and a check that only one attempt reported is `missing`. So a driver
reports every check of the group in every run and does not stop at the first failure (testkit/flaky.py). Campaign suites
follow the same rule with their `flaky` list.

### Adding a test for an instruction

A test for one x86 instruction is a small straight-line program in one of the program corpora. Each corpus is produced
by a generator under `tools/reference/`, named in the family's `[input.*]` entry (the boot-time interpreter's by
`tests/interp/interp_cases.py`): add the program to the generator whose subject fits, then seed (below) and commit the
generator and the lock together.

| Subject | Family, suite | Generator |
| --- | --- | --- |
| integer, flags, addressing, branches in general | `tests/programs`: `fix` (fixed forms), `seed` (random) | `gen_slice1.py` |
| structured control flow | `tests/programs`: `flow` | `gen_slice2.py` |
| MOVBE, MMX, AES-NI, PCLMULQDQ, PDEP/PEXT | `tests/programs`: `i9`, `i9-big` | `gen_i9.py` |
| string instructions (MOVS, STOS, LODS, SCAS, CMPS; REP forms, overlapping REP MOVS) | `tests/programs`: `i2`; their mid-string faults `tests/faults`: `loopfaults`, cases `loopfaults-i2-*` | `gen_i2.py` |
| the 0x67 address-size prefix, XLAT | `tests/programs`: `i10` | `gen_i10.py` |
| several REX prefixes | `tests/programs`: `rex` | `gen_rex.py` |
| FS/GS segment overrides | `tests/programs`: `i7` | `gen_i7.py` |
| SHA, ADX, XSAVEOPT/XSAVEC | `tests/programs`: `sha`, `adx`, `xsave` | `gen_sha.py`, `gen_adx.py`, `gen_xsave.py` |
| the 66 prefix on near branches | `tests/programs`: `br66` | `gen_br66.py` |
| string compares (PCMPxSTRx), x87 transcendentals | `tests/programs`: `i6b` | `gen_i6b.py` |
| SSE, AVX, AVX2, FMA, F16C (floating point) | `tests/fp`: `i8`, `i8b` | `gen_i8.py` |
| 16- and 32-bit boot code (real mode, 16- and 32-bit protected mode, compatibility mode at CPL 0: the boot-time interpreter's) | `tests/interp`: cases `references` (QEMU's and KVM's answers) and `natemu` ([format](interp-cases.md)) | `tests/interp/interp_cases.py` |

An instruction none of these fits gets its own generator, `[input.<name>]` and `[[suite]]` in `tests/programs` (or
`tests/fp` when its result depends on the floating-point mode or on AFP). Faults, paging, interrupts and several vCPUs
are not program corpora: those are cases of the drivers in the `faults`, `system` and `smp` families.

A family's `rules.py` may define `applies(suite, case, variant, met)` returning a reason to exclude a case from a
variant. A variant only ever checks correct behavior; testing a documented wrong behavior belongs in its own test.

### What a case uses

`uses` names what a case needs from outside its test. A suite's list holds for all its cases, and a case adds its own.
A name is one of:

| Kind | Declared in | Before the run |
| --- | --- | --- |
| tool, such as `nasm` or `iasl` | `[tool.NAME]` in `tests/resources.toml`: how to install it and how to find it | checked, never installed |
| build, such as `hooks` or `perf-runtime` | `RESOLVERS` in `testkit/artifacts.py` | built, or taken from the cache |
| input, such as `io5-inputs` | `RESOLVERS` in `testkit/inputs.py` | built, or taken from the cache |
| download, such as `debian-kernel` | `[resource.NAME]` in `tests/resources.toml` | fetched, or taken from the cache |

- **Tools are checked first, in every run,** also when everything they make is in the cache. If one is missing, nothing
  starts: one message lists every missing tool, how to install it and which cases need it. A tool's `used_by` names the
  builds and inputs the framework makes with it, so a case that needs such a build needs the tool without naming it.
- **No test builds natemu or signs a program.** A driver's `Run` names its build (`build='hooks'`; without it, natemu as
  shipped), and a launch table names it by a placeholder; both only when `uses` names the build:

| Build | Placeholders | What it is |
| --- | --- | --- |
| `hooks` | `{hooks_host}`, `{hooks_runtime}` | natemu-host and the resident with `io-test-hooks`, which can hold a vCPU at a chosen point |
| `perf-runtime`, `profile-runtime`, `pcid-runtime` | `{runtime_perf}`, `{runtime_profile}`, `{runtime_pcid}` | measuring residents |
| `page-study-runtime`, `link-check-runtime` | `{runtime_page_study}`, `{runtime_link_check}` | residents that check the page record and the links |
| `fexc-base` | `{fexc_base}` | fexc as the checkout's merge base with `main` has it |
| `renderer`, `renderer-moltenvk` | none: `ctx.need` gives the folder | the 3D renderer ([3D](#3d)) with KosmicKrisp and MoltenVK's release, or with MoltenVK alone |

- A build or input that **fails** to build fails only the cases that need it; the others run.
- `run_pcid_mutations.py` and `run_fault_around_mutations.py` break natemu on purpose. `artifacts.patched_runtime`
  builds each broken resident from a copy of the sources; the checkout is not touched. They run by hand, each script's
  first lines say how, through `tools/vmlock.py`, which queues them and gives them the framework's Python.

`testkit/tests/test_layout.py` checks that a case's code starts no tool the framework does not check for it, and that
nothing under `tests/` calls cargo, codesign or the compiler driver.

### A case's launch

natemu and natemu-host read their settings from a launch file and `--set KEY=VALUE` only, never from environment
variables (debug settings are keys too: `natemu --help-debug` lists them). A case that starts natemu
declares its launch in `family.toml`, in natemu's own format ([configuration](../guide/configuration.md)):

```toml
[[suite]]
name = "banner"
driver = "banner:Banner"
uses = ["natemu", "fexc", "debian-netboot-linux"]
matrix = { "engine.fp" = ["fast", "accurate"], "host.afp" = [true, false] }

[suite.launch]                                  # every case of the suite
machine = { ram = "2G" }
engine = { fp = "{fp}" }                        # the variant's value
boot.kernel = { cmdline = "console=ttyS0" }

[suite.cases.one-cpu]

[suite.cases.four-cpus]
launch = { machine = { vcpus = 4 } }            # this case's, over the suite's
```

- The case's table is merged over the suite's key by key; an array (`[[disk]]`) is replaced whole, and a case cannot
  remove a suite key. Under both the framework puts `engine.compile_cache = "{compile_cache}"`, its own cache; a table
  that says `"off"` keeps it off.
- Placeholders are `{fexc}`, `{natemu_runtime}`, those of the builds above, `{compile_cache}` and the matrix parameters
  by the last part of their key (`{fp}`, `{vcpus}`). A matrix key `engine.*` or `machine.*` has no effect on a driver's
  VMs unless the table uses its placeholder. A string that is exactly one matrix placeholder takes the parameter's type
  (`vcpus = "{vcpus}"` is a number); any other use is text.
- A variant that hides a host feature (`host.afp = false` on a Mac with AFP) adds its setting
  (`debug.translation.hide_features = ["afp"]`) last; a case whose table sets that key itself is refused.
- The framework renders the table for each group just before it runs, writes it to `launch.toml` in the group's folder
  (`ctx.launch_file`) and gives it to the driver as `case.launch`. What only the test knows (paths of inputs, disks) the
  driver sets on it.
- A table the framework cannot render fails its case at once, naming it: an unknown placeholder, a hidden feature on a
  case without a table, or a bench case in a `TESTKIT_BENCH_AT` round whose revision predates `crates/launch/`, which
  cannot read the format.

A driver starts a VM with `ctx.natemu(launch)`, for a `with` block:

```python
launch = case.launch.set('boot.kernel.cmdline', cmdline).set('disk.root.path', str(overlay))   # disk.<id>.<field>
with ctx.natemu(launch, 'boot-1') as vm:                # its files in ctx.out / 'boot-1'; its own process group
    vm.wait_for(r'login: ', timeout=300)                # None if it never came; the serial output is vm.serial()
print(vm.exit_status, vm.stop_reason)                   # stop_reason: natemu's last `natemu: <Stop>` line, `Power(1)`
```

It needs `natemu` and `fexc` in `uses`, runs the framework's fexc and resident unless the launch names others, puts COM1
in the VM's folder unless the launch names a file, keeps standard output and error there, and stops the whole group
(SIGTERM, then SIGKILL) when the block ends. `ctx.program` and `ctx.programs` start natemu-host's `run-program` from the
same launch file; a `Run`'s `sets` are settings of that run alone. A driver never builds a launch from nothing, and none
sets a `NATEMU_*` variable to configure natemu or natemu-host: they read none. Under `ctx` are `testkit.launch` (natemu)
and `testkit.program_harness` (natemu-host), the only places that start them.

What tests share lives in `testkit/`, not in `tests/lib` (which keeps only test logic and starts no natemu): `launch`,
`launchfile` and `settings` (the process, the launch file, the layers it comes from), `program_harness`, `results` (a
check's outcomes, the kernel lines no boot may show), `control_client` (natemu's control socket), `guest_userland` (the
guest benchmarks' initramfs), `boot_timing` (one timed boot), `guest_boot`, `cloud_image`, `pty_session` and
`control_vm` (guests booted and driven). `testkit/tests/test_layout.py` checks that natemu starts only from a launch
file and that `tests/lib` starts none.

### Settings

`testkit/settings.py` puts the settings of every natemu together. Later wins:

1. the framework's defaults: its compile cache, the benchmarks' platform devices off
2. the suite's `launch` in `family.toml`
3. the case's `launch`
4. what the driver sets for one VM: `case.launch.set`, the `sets` of one `Run`
5. `run --set KEY=VALUE`

**One setting for a run.** `run --set debug.pcid.slots=2 tests/system` tries a value in every natemu the selection
starts, also where the test sets that key itself. VALUE is written as in a launch file; what is no TOML boolean, number,
string or list is text. `param.NAME=VALUE` is a parameter of the test: a field of the driver's `Params`, such as
`param.sample_us` (the sampler), or `param.part_args` (campaigns). One that changes which checks a case makes stops it
as `stale-lock`. `machine.vcpus` also reaches the guest benchmarks that run on QEMU, so their numbers carry the right
count.

**What is refused**, before the test starts: a `--set` that is not `KEY=VALUE` or names a key twice; one that would
change what the variant or a hidden host feature fixes; a parameter the test does not have; and a natemu setting for a
test that starts no natemu from a launch. The rest fails when the VM starts: a device (`disk.root.bus`) that the launch
does not have, a key that `natemu-host` does not read (`machine.vcpus` for `run-program`), and Tier-0 or promotion turned
on together with a block cap, or the reuse check off with `--code-shape`.

**What a run ran with.** A natemu VM's folder has the `launch.toml` it started from, the run's `--set` included.
`natemu-host` (`run-program`, `boot-linux`) starts from the group's `launch.toml` or one that the driver wrote from it, and
gets the `sets` of a `Run` and then the run's `--set` on its command line, which is not kept; a program suite has no
launch file, only the command line. `--keep-outputs` keeps the files of tests that passed. A key that a program reads but
that has no effect on the test is not noticed.

Runs with `--set` are experiments, and their summary says so: `--gate`, `lock` and runs that record answers refuse
`--set`, stored results are neither used nor made to stand for a shipped one, and `--with-run` and `--complete` do not
take such a run.

## Seeding and locks

Deterministic tests never need QEMU or the x86 machine when they run. Whoever adds or changes one seeds it once:

```sh
tools/natemu-test lock tests/fp           # build inputs, run the reference, write tests/fp/tests.lock
tools/natemu-test check-lock              # stale entries, suspicious answers, cases without an answer
```

The same command writes `checks.lock`, the list of a family's [driver](#a-test-driver) checks; that needs no reference.

The lock holds only hashes: of each built input and of each case's answer (the normalized final state). Commit it
with the change. Seeding uses Apple's `container` for QEMU (`container system start` once per boot); cases whose
reference is `x86` need `NATEMU_X86_HOST=user@host` and are left without an answer otherwise, so they report
stale-lock rather than pass.

### A changed static-expectation program

Some tests no longer ask QEMU: they judge by an expectation written from the program (K1:
`tests/system/k1_expected.py`), and a unit test shows the expectation equals QEMU's answer, whose hash is kept in
`tools/reference/crosscheck/<row>.json` (`tools/reference/crosscheck.py`). When a program changes, its answer key
changes and the unit test fails with "no QEMU answer recorded for ..." until QEMU answers the new program. For K1 the
seed-only cases `k1-qemu-reference-<program>` (`tests/system/run_k1_reference.py`) do it: they run only with
`TESTKIT_SEED_ANSWERS=1`, never otherwise and never in a gate, run each program at 1-4 CPUs on the pinned QEMU and
compare its answer with the expectation (a difference fails the case: stop, it is a real difference). `-k` selects by
substring, so a subset is `-k "k1-qemu-reference and (l1 or miss)"`. On a machine with the pinned QEMU in its framework
cache:

```sh
TESTKIT_SEED_ANSWERS=1 tools/natemu-test run tests/system -k "k1-qemu-reference and (l1 or miss)"   # twice: RUN1, RUN2
tools/natemu-test lock tests/system --from-run RUN1 RUN2
PYTHONPATH=. <natemu-test's venv>/bin/python tools/reference/crosscheck.py take tests/system k1 --from-run RUN1 RUN2
```

`take` moves those answers out of the lock into `crosscheck/k1.json` (older rows stay); commit that file (and the lock
if it changed) with the program change, then run `tests/system/test_k1_expected.py`. The other crosscheck rows (`i5b`,
`l3`, `m2`, `slice1`, `slice2`, `slice3`, `x4`) have no seed case yet: one is added the same way (a `seed_only = true`
case whose driver runs the programs through `smp.run_image`).

## Where amd64 inputs are built

Inputs built for x86-64 (the recipes' Debian packages, the campaign images, stress-ng) build in one pinned amd64
Debian container image. By default that is this Mac's Apple `container`, through Rosetta. A machine can send them to
a real x86-64 Linux machine instead, where the same image runs natively under Docker (several times faster):

```toml
# ~/Library/Caches/natemu/testkit/config.toml (this machine, every checkout), or .natemu/config.toml (one checkout)
[build]
builder = "ssh:ubuntu@x86-box"
```

Entries are keyed by what they are built from (the recipe, its sources, the pinned image) and the platform: this Mac's
Rosetta or a native x86 machine, which never stand in for each other because Rosetta presents a different CPU. Which x86
machine builds them (its address, CPU, kernel) is not in the key, so moving the builder means editing the address and
the cache stays valid. That relies on the recipes being hermetic: they pin their target flags (no `-march=native`, no
configure probe of the build machine's CPU), and a recipe found to depend on the machine it builds on is a recipe bug.
Campaign images and stress-ng record which machine built them: its address, `/etc/machine-id`, kernel release and CPU
model. The benchmark image (`[bench] builder`) is the exception: it builds on the machine's own unpinned userland, so it
stays keyed by that machine's address. Only upstream inputs (sources, packages, the builder image) are pinned; what a
build produces is recorded (its hash, in the entry's provenance), never required to match an earlier build.

The x86 machine runs one build at once per four of its CPUs (`BUILD_SLOTS` in `testkit/inputs.py`), shared by every Mac
that uses it, so the first images come back early instead of all of them late. While a campaign image builds there, its
run holds only a *light* claim on this Mac: it takes no cores and never holds up an exclusive window or other runs'
work.

## 3D

`tests/graphics` runs programs in a Linux guest that draw on the Mac's GPU. The framework builds all of it when a case needs it, and a clone
that only builds natemu fetches none of it:

- **The renderer** (`tools/renderer`): virglrenderer (`build.sh`) and the KosmicKrisp driver (`kosmickrisp.sh`) from the commits `third_party/virglrenderer` and
  `third_party/mesa` name. These submodules stay empty (`update = none`); the build fetches the one commit. To move to another commit, change
  the submodule entry (`git update-index --cacheinfo 160000,COMMIT,third_party/mesa`) and its line in
  `crates/host/src/display/renderer.pins`, and commit both; the build stops when they differ. natemu refuses a renderer built from other commits.
  virglrenderer comes from the fork's branch `natemu-neptune`, which also serves Windows.
  Each of the two is a cache entry of its own, built again only when its own commits or script, `common.sh`, `requirements.lock`, the compiler or the
  macOS SDK change; then the renderer is put together again. `renderer_key` in `testkit/artifacts.py` is the one list,
  and `tools/workspace` asks it too. `windows_3d_key` beside it is the list for what a workspace needs for Direct3D in Windows guests: DXMT,
  D3DMetal's part (which has virglrenderer's render server in it, so it follows virglrenderer) and the driver disc, each on its own.
- **What needs LLVM** in the driver's build comes from the amd64 builder (`tools/renderer/opencl`).
- **The guests** (`tests/graphics/guest`): one Mesa for all; KDE uses the desktop benchmark's disk. The conformance program's sources, 2.3 GB, stay
  in the builder's container.

KosmicKrisp needs macOS 26. An older Mac runs `vulkan-moltenvk` alone; the other cases are not-runnable there. The unit suite `rust-renderer`
takes natemu's 3D device through resets, a dead server and a lack of descriptors with the real library, without a VM, on every Mac, and
has a Neptune context beside a Venus one. No case draws through Neptune: that needs Windows and its driver.

A case also fails when natemu says on its standard error that a fence never came, or that the renderer hung or was started again: the guest may
have gone on all the same.

A conformance list (`cts/LIST.DRIVER.csv`) has the verdict of every case. A case may do better than its list, never worse, and nothing is run again. To
refresh a list, run it with `--keep-outputs` and put the verdict files of its boots, in order, in its place. The desktops are judged from the picture
of the screen, since a desktop says it is ready while it still shows its splash screen.

## The cache

Everything a machine builds or downloads lives in `~/Library/Caches/natemu/testkit` (`NATEMU_TEST_CACHE` to move it),
identified by what it was built from, and is shared by every checkout. Entries are read-only once built. After each
run the cache is cleaned down to its cap (100 GiB; `NATEMU_TEST_CACHE_CAP`), least recently used first, keeping what
any live checkout used last and what running runs hold. `tools/natemu-test gc` cleans on demand. Both also
delete the cargo folders that the framework's builds keep per checkout (`build-tmp/`), once the checkout is gone or,
when no other natemu-test runs, after 14 days without a build. Each checkout's own cargo `target/` folder is not part
of the cache.

```sh
tools/natemu-test clean      # this checkout's finished run folders and leftover temporary folders; cache down to its cap
tools/natemu-test purge      # the same, and every cache entry; refused while another natemu-test runs
```

Both take `--dry-run` to say what would go and how much, and `--all-worktrees` to include every checkout that has run
tests on this machine (other worktrees' run folders are otherwise kept). Neither touches a running run, a run folder
with a `keep` file, the current Python environment or the machine's scheduler state and recorded durations.

Downloads are declared once in `tests/resources.toml` with their URLs and pinned sha256; nothing is used unverified.
The same file declares the tools a Mac must have ([what a case uses](#what-a-case-uses)).

## Benchmarks

`tools/natemu-test run --tier bench` runs every benchmark, each alone on the machine; `-k` picks those whose name
contains a text (`guest-build` has several variants), a node ID exactly one.

`TESTKIT_BENCH_AT=REV tools/natemu-test run --tier bench ...` measures natemu and its compiler as committed at REV
instead of the checkout's (built from `git archive`, cached), with the same cases, kernel and image: a baseline for the
same round. The profile and sampling cases' residents (`{runtime_perf}`, `{runtime_profile}`) are built at REV too. REV
must have `crates/launch`, which reads the launch files. `--set machine.vcpus=4` runs the guest benchmarks at 4 vCPUs
(default 1). Benchmarks keep the machine they always measured: a case that starts the `natemu` CLI has
`machine.pvpanic`, `machine.smbios` and `machine.ps2` false under its launch table (which may turn one on: the desktop
needs its keyboard), each when the build's source tree has that key, so an older `TESTKIT_BENCH_AT` build runs unchanged
(`testkit/harness/driver.py`).

**Records.** A driver records each number with `ctx.metric` (or `testkit.metrics.record`); the framework adds the check,
the commit measured (`+dirty` with uncommitted natemu sources), the guest's inputs and settings, the run and whether it
is `valid` (not after a failed case, nor when the run loop, which looks when the case starts and every 5 s, saw other
busy processes: the result then says so), and writes `<run>/metrics.jsonl` with the machine and its conditions in
`<run>/machine.json`. Both are copied to `state/metrics/<run>/` in the testkit cache folder, which outlives the run
folders.

```sh
tools/natemu-test bench report [CASES]       # the latest numbers beside their control's; --markdown or --json
tools/natemu-test bench compare BASE TIP     # per number, two commits or run ids: change and whether beyond the noise
```

Numbers of two machines are refused. Noise is the spread (largest minus smallest, over the median) of at least three
runs of one commit, shown with their count; without it no verdict is given. A value with a note (capped, missing), an
invalid one, or one whose inputs or settings differ gets no percentage and no speed-up. The numbers of a run with
`--set` are an experiment's: only its run id names them, never a commit or `bench report` (`--set machine.vcpus=N` is no
experiment: a benchmark is recorded per vCPU count). A case names its control with `control = "<case>"`; the speed-up
needs equal inputs, vCPUs, RAM and guest command line. So far only the context switch cases (not their `-profile` forms
or the KVM reference), the `display-fill` cases and `k2-cost` record; `guest-switch` has `guest-switch-qemu` as its
control.

The drivers of `tests/bench` cover the micro-benchmarks against QEMU, the SMP tools, Linux and firmware boot times, and
the guest benchmarks of [benchmarks](benchmarks.md) with their QEMU controls; several call the measuring code in
`tools/bench`. Each takes the whole machine, except the censuses and the cases that run on the x86 machine. A case's
files are written per machine, to `.natemu/runs/<id>/bench/<machine id>/<case>/<group>/` (the group is mostly named like
the case), and numbers are never compared across machines.

For the [context switch diagnostic](microbenchmarks.md#context-switches) run both PTI settings with and without
profiling on an idle machine. Repeat with `--set machine.vcpus=4`. The thread pair and the process rings carry one
token, so four vCPUs measure the scheduler's placement and wakeups with more CPUs available.

```sh
tools/natemu-test run --tier bench -k 'guest-switch and not reference'
tools/natemu-test run tests/system/family.toml::k2/k2-cost
tools/natemu-test run tests/bench/family.toml::bench-run/guest-hackbench tests/bench/family.toml::bench-run/guest-hackbench-profile
TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host tools/natemu-test run tests/bench/family.toml::bench-run/guest-switch-reference
```

`guest-switch` and `guest-switch-pti` time each warmed loop with the guest's `CLOCK_MONOTONIC_RAW`.
Each case's `switch.json` keeps both passes with operation count, elapsed ns and voluntary plus involuntary
switch-outs summed across the workers (`getrusage(RUSAGE_THREAD)`). The worker counter boundaries can differ from
the timer by a final wakeup. The guest checks the token on every read and waits for each worker to exit cleanly.
The report checks the CPU count, kernel's `pti` flag, loop counts and two complete passes.

The `-profile` cases also record `seconds`, `counts` and `entries` for each loop. The guest sleeps 120 ms
on either side of the loop. The report takes the last `snap` and `snapc` at or before 25 ms after the begin
marker and 80 ms before the end marker to allow for the host polling the console every 50 ms. These windows
include a little idle time and timer activity. `busy_s` sums all vCPU seconds except `halted`. Divide each
counter by `ops` for counts per syscall or hop. `exits_per_op` sums the seven entry reasons from generated code
(link, miss, division, helper, stop, irq, abort). Shadow walks and system instructions are work inside those
entries. The `guest` bucket includes the exception gate. For hackbench use the START/END marker pairs and
the same snapshot differences over each whole pass.

The guest benchmarks' initramfs is built the first time it is needed, from `tools/bench/image` (the reference box's
recipe, its Debian packages and sources from a fixed snapshot.debian.org date), and then comes from the cache; the
kernel is Debian's pinned package. Where it is built is a setting:

```toml
# .natemu/config.toml (this machine only, not committed); or NATEMU_BENCH_BUILDER=...
[bench]
builder = "local"                   # default: this Mac, in an amd64 Debian container through Rosetta
# builder = "ssh:ubuntu@x86-box"    # a real x86-64 Linux machine: the recipe is copied there, built, fetched, removed
```

The M1 performance check (`m1-perf`, natemu at the fixed baseline commit ecec5d77 against the current build) is retired:
M1 is closed, and that baseline build cannot read launch files.

The `glmark2` suite is OpenGL rendered by the CPU (`tests/bench/run_glmark2.py`): glmark2 on Mesa's llvmpipe under Xvfb,
ten 5-second scenes, 4 vCPUs, 5 boots and the median per scene. Its guest userland is the input `glmark2-inputs`,
built from `tools/bench/glmark2` in the amd64 builder from a fixed snapshot.debian.org date, its
package list pinned by the recipe's `packages.txt`. `glmark2-natemu` and `glmark2-qemu` let llvmpipe use AVX2,
`-sse41` holds it to SSE4.1; `glmark2-kvm` and `glmark2-kvm-sse41` boot the same guest under KVM on the x86 machine and,
like `io5-solo32-reference`, run only with `TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host` (one at a time there:
they share a lock file on that machine).

The `speedometer` suite is web browsing (`tests/bench/run_speedometer.py`): WebKit's Speedometer 3.1 in headless Firefox
ESR 140, 4 vCPUs, 4 GiB, 3 boots of 5 iterations each, the median of the boots' scores and each suite's median of the
boots' mean times. Its guest userland is the input `speedometer-inputs`, built from `tools/bench/speedometer` in the
amd64 builder (Debian's packages from the fixed snapshot.debian.org date, pinned by the recipe's `packages.txt`, and
Speedometer at a fixed commit of its release/3.1 branch); the driver appends its init and the files of
`tests/bench/speedometer` (the results hook, the guest's web server, Firefox's profile and policies). Speedometer is
served from inside the guest, which has only its loopback network. `speedometer-natemu` and `speedometer-qemu` are
natemu and the control group; `speedometer-kvm` boots the same guest under KVM on the x86 machine and, like
`glmark2-kvm`, runs only when seeding (one at a time there, under its own lock file). `speedometer-natemu-warm` runs
Firefox as a desktop does, its translated code kept on disk from earlier sessions: natemu's persistent compile cache is
a folder in the case's own, filled by one untimed boot of the same iterations, and the 3 timed boots reuse it
(`compile_cache = "warm"` in the case's `params`; the folder is removed at the end). Every other case of the suite keeps
the cache off.

`io5-solo32` is the 32-bit toolchain build (`tests/bench/io5_driver.py` with `i386 = true`, over `tests/io/run_io5.py`):
in one boot of the Debian cloud image, CPython's `./configure` and `make -j4` by the 64-bit userland and then by a
Debian i386 userland that `debootstrap` installs in the guest, whose python must give the x86 reference machine's
answers (a pinned hash). `io5-solo32-qemu` is the same under QEMU, `io5-solo32-profile` writes natemu's timing log
(`tests/io/io5_compiles.py DIR` summarizes it, DIR being its `io5/io5` folder), and `TESTKIT_SEED_ANSWERS=1
NATEMU_X86_HOST=user@host tools/natemu-test run --tier bench -k io5-solo32-reference` boots it on the x86 machine under
KVM to record that hash and real x86's times. That last case is marked `seed_only = true`, so any run that is not
seeding skips it, and `needs = { cores = 1 }`: nothing runs or is timed on this Mac, so it does not take the whole
machine.

The computed-exit census (`census` suite, [EL0 sampler plan](el0-sampler.md) chunk 2) counts the benchmarks' indirect
calls, indirect jumps and returns under QEMU: a QEMU 11.1.2 built with plugins (`artifacts.qemu_plugins`, its own cache
entry beside the control group's `qemu-system`) runs the guest with the plugin `tests/bench/plugins/indirect.c`, and
`tests/bench/census_report.py` reduces its counts to the shares of indirect executions going to each site's main target
and top two, the return model's hit rates and rates per 1,000 guest instructions (`guest-build-census` and the others;
`io5-solo32-census` for the i386 toolchain build's steps). They are counts, not timings: each claims a few cores, not
the machine. The plugin's own check, `census-check`, runs a small program whose every count is known and runs with the
family.

The `-sample` cases (`guest-build-sample` and other guest benchmarks, `guest-build-sample-4`, `io5-solo32-sample`) are
profiles of where the vCPUs were, from natemu's EL0 sampler ([plan](el0-sampler.md)): the resident built with its `perf`
and `profile` features, a sample every 250 us (`sample_us` in the case's `params`), then `tests/bench/sample_report.py`,
which writes `NAME.report.json` and `NAME.report.md` beside `NAME.samples` and `NAME.objects` in the case's folder
(samples by kind and place per phase, the top blocks, each sampled word's role and the top symbols: the kernel's from
the booted bzImage's kallsyms, the user's by finding each block's guest bytes in the bench image's binaries). The roles'
classifier (`tests/lib/sample_roles.py`) is checked on fexc's own output by `tests/static`'s `sample-roles` suite, an
idiom corpus whose every word must get its idiom's role: a change in fexc's output shape fails there.
`guest-sampler-cost` measures what sampling costs: off against on, alternating, three rounds.

The image's expected outputs are recorded by whichever machine builds it, which `builder.txt` beside the image names.
Switching builders builds a new image rather than reusing the other one's. Not in the framework yet: the drift canary
and stored baselines (`tools/bench/canary.py`), which keeps its baselines in the folder `tools/raw_root.py` names.

### Comparing Speedometer runs

Speedometer's own score hides which suites moved, and a single run is within a few percent of another run of the same
build. Every Speedometer run therefore keeps its per-suite, per-iteration times: the Firefox cases (`speedometer-*`,
`run_speedometer.py`) in `result.json` (`suite_iterations`: per suite, per boot, the five iterations' ms;
`iteration_scores`; `steps`: the page's per-test and sync/async step values) and `bench.jsonl`; the Chromium cases
(`desktop-kde-browser*`, `run_desktop.py`) in `result.json` (`speedometer.suites`: mean and iterations per suite;
`speedometer.steps`) and as a table in `report.md`. Both read the one results line the page's hook prints on the
console.

```sh
python3 tools/vmlock.py shared python3 tests/bench/speedometer_ab.py \
    --base .natemu/runs/RUN1 .natemu/runs/RUN2 ... --change .natemu/runs/RUN3 .natemu/runs/RUN4 ... [--iterations all|skip-first|first]
```

Any number of runs a side, of one browser on one machine (the tool refuses otherwise); runs recorded before this tool
existed work too, from their `boot-N.serial`. Per suite and side it takes the geometric mean of the time over every boot
and iteration. The headline is the paired change over the 20 suites (the mean log ratio): a 95% confidence interval from
Student's t over the suites, a second one from a bootstrap that resamples the boots and, inside each, the iterations
2.. (the same way for every suite), the suites faster and slower, the score of each side, and the same paired change
for iteration 1 alone (the cold costs: translation, JIT warm-up) and for iterations 2.. alone. `--iterations
skip-first` leaves iteration 1 out of everything. A suite whose iterations 2.. spread more than 15% on a side is marked
`! noisy`. The verdict is `beyond noise` only when the t interval excludes 0, and it says when the bootstrap interval
does not.

What the two intervals mean: the t interval measures how consistently the suites move together, so it is narrow
whenever every suite shifts a little the same way, and it knows nothing of run-to-run noise. The bootstrap is the
run-to-run noise (what another set of boots could have given) and is the wider one with few boots. Trust a change when
both exclude 0. Three runs of three boots a side (the hash experiment: Firefox, natemu, 9 boots a side) left a 2.5%
change with a t interval of -3.8..-1.3% and a bootstrap interval that still reached 0; the Chromium case runs one boot
of 5 iterations, so a decision on it needs several runs a side (five or more) before the bootstrap says anything
beyond the iterations of one boot. A single run a side only shows which suites move: it never makes a verdict. Run the
two sides interleaved (A, B, A, B) on the same machine, as [Benchmarks](#benchmarks) says, so a drifting machine
does not look like a change.

## The debug tier

`tools/natemu-test run --tier debug` runs every profile, each alone on the machine; `-k web-tooling-profile` picks one.

The debug tier holds profiling workloads: larger real programs run on natemu to show where its time goes, not to score
it. Like `campaign` and `bench` it runs only when named (`--tier debug`), never in smoke, affected or the gate, and its
cases need the machine to themselves as benchmarks do. Their numbers are never the benchmarks page's: they come from
natemu's `perf` resident (`{runtime_perf}`, the build the `-profile` bench cases use), which counts and times what the
resident does at some cost of its own. Each case writes natemu's timing log (`debug.run.perf_log`) and sums its `vcpu`
lines over the vCPUs (`tests/lib/perf_log.py`): each resident bucket as a share of the vCPUs' busy time (`cpu_ns`:
`guest` is translated guest code, `shadow` building shadow page tables, `abort` stage-2 and shadow aborts, `host` exits
to the host, `tlb` CR3 loads and other TLB flushes, and the rest), the host's translation time (`host.translate`), and
the counters that show how the shadow tables fare (`state.shadow_resets`, `state.evictions`, `k1.page_faults`,
`k1.cr3_loads`, `k1.invlpgs` and others). The case folder's `result.json` holds it all and `report.md` says it as text;
the timing log stays beside them for a closer look.

Its suite `debug` (`tests/bench/family.toml`), 4 vCPUs, 4 GiB, the translation cache off, one boot each:

- `web-tooling-profile`: the V8 team's Web Tooling Benchmark v0.5.3 (`tests/bench/run_web_tooling.py`): 18 JavaScript
  tools (Babel, TypeScript, Prettier, terser and others) on Debian's Node.js 20, each tool's runs per second and their
  geometric mean as the benchmark prints them, about 7.5 minutes on natemu. Its input `web-tooling-inputs`
  is built from `tools/bench/web-tooling`: the benchmark at a fixed commit, its npm
  dependencies from its own `package-lock.json`, bundled into one file by its build. The bundle is built for the
  browser, so the benchmark's `--only` flag does nothing: every run runs all 18 tools. V8 places its heap pages at
  random addresses, more than natemu's pool of shadow tables holds: about a million full shadow resets per run, with
  `shadow` and `abort` each about a quarter of `cpu_ns`.
- `speedometer-profile`: Speedometer 3.1 as the `speedometer` bench cases boot it (the same input), one boot of 5
  iterations, with its score: a browser runs many processes on each vCPU, so CR3 loads and the `tlb` bucket show here.
- `speedometer-profile-warm`: the same with the compile cache warm, as `speedometer-natemu-warm` (one untimed boot
  fills it, the profiled boot reuses it), so translating Firefox's own code drops out of the profile.
- `web-tooling-sample` and `speedometer-sample`: the same workloads (one boot each) under natemu's EL0 sampler, as the
  bench family's `-sample` cases: the resident with its `perf` and `profile` features (`{runtime_profile}`),
  `debug.profile.name` every `param.sample_us` us, then `tests/bench/sample_report.py` with the kernel's symbols and the
  userland's ELF files, which the driver writes as `userland.cpio` in the case folder. Its report (`NAME.report.md`)
  gives where the vCPUs were: samples by kind and place, the top blocks and symbols, block samples by word role (FEX's
  body, flag words, split checks and probes, dispatch slots and the rest). The phases are the boot, the benchmark
  (`run1`) and after, from the console lines the driver stamps as they arrive. JavaScript the engines compiled at run
  time is in no file, so its blocks stay at block level.

Its suite `desktop` (same file), the desktop profile (`tests/bench/kde_desktop.py`, a driver over `run_desktop.py`): a
KDE Plasma 6 Wayland session on the Bochs display at 1920 x 1080, 4 vCPUs, 8 GiB, one boot each. Its input
`desktop-inputs` is built from `tools/bench/desktop`: Debian 13's Plasma (KWin, plasma-workspace, plasma-desktop, no
recommends), Konsole, Dolphin, Chromium, Firefox ESR, Mesa's llvmpipe, systemd, perf, the dbgsym symbol tables of
llvmpipe, KWin, Qt, Plasma and the browsers, and Speedometer 3.1, as an ext4 disk with initramfs-tools' initramfs for
the benchmarks' kernel. The driver appends the guest's harness to the initramfs (`tests/bench/desktop`: the driver, the
user's settings, a KWin script that reports each window's arrival), so the workload changes without rebuilding the
image. getty logs user `de` in on tty1 and the login starts the session; the driver waits for the shell and the desktop
to go quiet, then runs the case's phases: 20 s idle, the launcher, the Overview and the virtual desktops, Konsole's and
Dolphin's first and second starts and window moves, resizes and switches (`idle,ui,apps`), or the browsers' starts and
Speedometer in Chromium (`idle,browsers,speedometer`). The driver stays on the control socket, timing every page flip
KWin presents, and saves a PNG at each of the driver's snapshot points. Its analysis (`result.json`, `report.md`) splits
each window (the session's start, idle, each interaction, each app start up to its first window and on until the CPUs
are quiet) by the resident's buckets (the timing log's 5 ms `snap` lines), the translation requests begun in it (count,
host time and parts, answers from memory, the disk cache or fexc, and first-seen code: guest bytes the boot had not
asked for before), the guest's own page faults, disk reads and I/O time, the frames presented, and each guest process's
CPU time. `desktop-kde-sample` adds natemu's EL0 sampler (reported by `sample_report.py`, its phases the windows) and
the guest's own perf, whose reports by process and object say which process the time went to (a sample record has no
address space); `desktop-kde-profile` is the timing log with the compile cache off; `-warm` keeps the compile cache at
natemu's default cap (512 MiB) across an untimed boot of the same workload and the measured one, as a desktop's next
session would; `-warm-8g` the same at a cap nothing reaches; `-norandmaps` is an experiment, the guest's address-space
randomization off. `desktop-kde-click-*` start Konsole and Dolphin as a user does, through natemu's PS/2 keyboard (the
launcher, the name, Enter: Plasma's launcher, KIO and a systemd app unit), timed from the key through the launcher's
D-Bus call to systemd and the process's creation to its first window. `desktop-kde-webtooling-profile` runs the Web
Tooling Benchmark's browser page in Chromium twice on the same page (the page's "Start test", then "Test again"; the
page is `web-tooling-inputs`' browser build), reporting each run's and each tool's runs per second, wall time and
seconds per iteration; `web-tooling-rerun` in the `debug` suite is the same on Node.js (two runs of the suite in one
process). The benchmark itself is slower the second time (acorn and babel several times, on any machine), so compare a
run with the same run elsewhere, not with the first. `desktop-kde-browser-*` are the browsers' starts and Speedometer's
(the sampled one without Speedometer: V8's code makes the sampler's objects file outgrow a 16 GB Mac's free disk). Each
window also gets its CR3 loads per second, the switch-related buckets (`tlb`, `relink`, `link`, `abort`, `shadow`,
`revalidate`) and link suspensions and relinks (the timing log's `snapc` lines), and the split of its 5 ms intervals by
how many vCPUs were busy (about one: the serial stretches a hand-off between processes makes). `desktop-kde-kvm` boots
the same guest under KVM on the x86 machine, real x86's times, and runs only when seeding (`TESTKIT_SEED_ANSWERS=1
NATEMU_X86_HOST=user@host`), as the other KVM references.

The profile and sampling cases also summarize the resident's `host` bucket by what the vCPU thread did on the host
(serving translation requests, writing the timing log, ports and the rest). `TESTKIT_BENCH_AT=REV` runs them with the
profiling residents of REV too, beside REV's host and compiler.

## Locked reference answers and inputs

The drivers of `tests/{boot,system,smp,faults,interp}` compare with QEMU's locked answers instead of running QEMU
(`interp`, the boot-time interpreter's cases and their QEMU and KVM answers, has [its own page](interp-cases.md), and so
do `boot`'s real-code suites, kvm-unit-tests and OVMF, whose inputs the framework builds in the amd64 container:
[real-code suites](real-code-suites.md)). To debug a case, run it with `--keep-outputs` and look in its folder under
`.natemu/runs/<run>/out/`.

Seeding a family's QEMU answers is a run followed by a lock: run the cases with `TESTKIT_SEED_ANSWERS=1` (QEMU runs and
each case's answers are logged in the run folder), twice, then `tools/natemu-test lock tests/<family> --from-run RUN1
RUN2`. Answers that differ between the two runs are dropped where no comparison uses them, and an answer that differs
from the locked one is refused rather than overwritten. Each answer is a hash, with the value inline when it is short,
and the steps that reproduce it (supplier, pin, program or image hash, arguments).

Some cases are answered by real x86 hardware instead: the `interp` family's `references` case (its KVM half)
and `boot`'s `*-kvm` cases (`exit-fw-kvm`, `exit-ap-kvm`, `kut-kvm`, `ovmf-kvm`) run under KVM on an x86 machine when
they are seeded. Seed them the same way with `NATEMU_X86_HOST=user@host` set too, for example
`TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host tools/natemu-test run tests/interp`, twice, then the lock; without it
they refuse to seed. That machine is an x86-64 Linux machine with KVM that `ssh user@host` reaches without a password
prompt (the scripts use `BatchMode`), whose user runs Docker and which has `/dev/kvm`: each run starts the builds'
pinned container image with `--device /dev/kvm`, installs Debian's QEMU in it (at the recipes' snapshot, so the machine
also needs the Internet) and removes it afterwards. An ordinary run never reaches the machine: it judges the locked
answers.

The compiler's own checks under `tools/fexc` (`check_sites.py`, `scan_skips.py`, the serve and channel tests and the
unittest files `test_fexc.py`, `test_cf_table.py` and `test_slice1.py`) are the `fexc-*` suites of `tests/static`. The
unittest files (suite `fexc-unittest`) report each test method: one that needs AFP, on a Mac without it, is not-runnable
(a gate lists it until a Mac with AFP has run it), and any other skip, or a case that ran no test, fails. Two suites do
more: `fexc-replay` shows that a compiler change left 64-bit output alone (it records the compile requests of one boot
and compares the answers of the compiler at the checkout's merge base with `main`, which the framework builds, with the
checkout's own; a change meant to alter 64-bit output fails it by design); `asm32` compiles FEX's 245 32-bit tests
offline and has the host admit every block. `verify_precision.py` is the suite `fexc-precision`, with one check per
program: case `bits64`, and `bits32` for 32-bit code.

When an answer kept only as a hash differs, the failure can say only that it differs. Run the case again with
`tools/natemu-test run ... --diff`: a case that failed that way runs once more with live QEMU answers, and the message
adds what the test's own field-by-field comparison reports (of a driver, the failed group, its `groups` made with live
answers too). When the case then passes, either the locked answer is stale or natemu fails only sometimes; rerunning
without `--diff` tells them apart. That rerun's result is not counted.

The inputs those tests read are built on any machine: `testkit.inputs.root()` makes one cache entry (the netboot kernel
and initrd, the QEMU reference binary, the virtio block inputs and kernel package, the network tools' root, the i7, s2d
and i2-flow program corpora, the fio preparation, a static stress-ng, the I/O matrix's folder and the devices family's
initramfs folders, `prepare`'s of `tests/devices/run_*.py`; no expected answers) from pinned downloads and recipes in
the repo (`tools/io/network-rootfs` for the network tools, `tools/io/fio-prep` for Debian's fio and its libraries,
`tools/io/stress-ng` for stress-ng; each runs in the amd64 Debian container through Rosetta and needs Apple's
`container`). `testkit.inputs.matrix_inputs()` is `run_io_matrix.py prepare`'s folder built from them, which
`run_serial_stress.py` and `run_io_soak.py` read; they take the framework's stress-ng with its `provenance.json`. A
driver finds the entry through `NATEMU_RAW_ROOT`, set when its case's `uses` names `input-root`, and the machine's state
folder through `NATEMU_STATE_ROOT`: the entry is read-only, and the port locks, result caches and reference work folder
go to the state root. The VM lock is one file, `.vm.lock` in the framework's state folder, which the scheduler and
`tools/vmlock.py` both take.

A script run by hand finds the same input root through `tools/raw_root.py` (the newest `input-root` entry of the cache,
or `$NATEMU_RAW_ROOT`) and says what to run when the framework has not prepared one. Inputs come only from the
framework's cache: nothing reads a `natemu-raw` folder, and `testkit/tests/test_layout.py` fails when a file outside
`docs/` names it.

The Linux workload campaigns' images are built the same way: `testkit.inputs.campaign_image(suite)` runs
`tools/correctness/recipes/<suite>/build.sh` in that container (`remote.sh`'s stages as the user `ubuntu`, so the paths
baked into the image match the reference builds) and gives a folder with `<suite>.cpio.zst`, `<suite>-cases.txt` (one
`PART TEST` line per test, PART being the kernel's `part=` word) and `manifest.json` (every download with its URL and
sha256). Every downloaded file is checked against a pin file in `tools/correctness/recipes` (`common/` for what all
suites share). A build that finds no pin file writes the hashes it saw to the state folder's `repin/` and stops before
building; check them and copy them into the recipes. Recipes: openssl, torture, torture32, ltp, ltp32, stress, litmus,
cpyt/cpyb, public, libm, libm32, gstr, x86st and i386. The glibc math (`libm`) and string (`gstr`) recipes run glibc's
own `make check` once in the container, only to record each test's exact command, which the guest then runs; the kernel
x86 selftests' (`x86st`) list of tests not run (those that would stop the VM) is `tools/correctness/x86st-skip.txt`.

Four campaigns of 32-bit programs compare with the x86 reference machine (`reference = "x86"` on the suite): `i386`
(small 32-bit C programs built static and dynamic, Debian's i386 BusyBox and CPython with part of its regression tests,
and 32- and 64-bit programs at once; in the gate, at 1, 2 and 4 vCPUs), and in the campaign tier `torture32` (the
torture suite built for i686), `ltp32` (the `ltp` suite's LTP and selection built for i686) and `libm32` (glibc's math
tests built for i686: x87 code; also with AFP hidden, and in accurate mode then). `ltp32` and `libm32` judge each test
by its own exit status, as `ltp` and `libm` do, against the reference machine's: a failure with the reference's own
status passes (it fails the same way there, as in `torture32`), and a test unsupported under natemu that passed there
fails. A `libm32` program that fails (all of them x87 long double or extended-precision deviations, listed in
`expected`) must also fail exactly as recorded for its floating-point mode, by the hash of its whole output and exit
status (`tests/correctness/libm32-fails-MODE.txt`); otherwise it is `changed`, a failure, so an expected program hides
no new failure and no case that fails by more. Record those after a change that alters them, on natemu, with
`TESTKIT_SEED_FAILURES=1`: delete the files first and record twice (a program whose failure differs between the two is
recorded `fp=*` and judged by failing alone; the family's test lists the only ones allowed). A recording run reports
what it records as unverified, and `--gate` refuses to start with `TESTKIT_SEED_FAILURES` or `TESTKIT_SEED_ANSWERS` set.
Its `expected_without.afp` entries name their deviation (`tests/lib/fp_deviations.py`); in accurate mode only those
whose deviation that mode keeps (`x87-band-ue-flag`) still apply. `torture32` and `libm32` boot with natemu's reuse
check on (`check_reuse = true` on the suite: `debug.translation.check_reuse`), so a translated block reused wrongly
stops the boot and its tests go missing. Their recipes share `tools/correctness/i386.sh` (gcc's 32-bit multilib in the
sysroot, Debian's i386 packages through a third private apt), which the `x86st` recipe also uses for the kernel
selftests' `*_32` programs. The answers are files in the repo: each `i386` test's whole output in
`tests/correctness/i386/`, each `torture32` program's exit status and output hash in `tests/correctness/torture32.txt`,
each `ltp32` and `libm32` test's exit status in `tests/correctness/ltp32.txt` and `libm32.txt` (a suite's `answers` key
names its files: an answer for a test the image no longer lists is a stale-entry). To record them after changing a
program or the recipe, run the suite with `TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host` (an x86-64 Linux machine
with `zstd`, `cpio` and passwordless `sudo`): each part then runs there instead of under natemu, in the image's own root
(`chroot`), and the verdict writes the answer files; commit them with the change. Such a run reports every test as
unverified, never as passed, and writes `tests/correctness/<suite>-reference.txt` (the machine's CPU and kernel, how it
ran, the image). `ltp32` (`reference_boot = "kvm"`) instead boots each part there under KVM, with the stock kernel,
command line, vCPUs and RAM of a natemu boot, since the kernel decides most LTP results, and the machine's CPU less
protection keys, which natemu's profile has not: the machine also needs Docker and `/dev/kvm` (QEMU is Debian's, at the
recipes' snapshot, installed in the builds' pinned container image at each boot). For `torture32`, `ltp32` and `libm32`,
delete the answer file first and seed twice: a program whose output hash differs between the two runs (it prints an
address) is recorded as `rc *` and compared by exit status alone (an `ltp32` or `libm32` test whose status differs, as
`*`), so seeding over an old file would mark changed programs that way too.

A recipe may also write `<suite>-boot.txt`, one `PART [kernel=FILE] WORD...` line per part: the kernel that part boots
(a file it built into the image folder, instead of the stock Debian kernel) and words added to its kernel command line.
The public campaign (`recipes/public`) uses it: its kernel test modules (KUnit, atomic64, bitmap, vmalloc, lock and RCU
torture) run on a 6.12.107 kernel it builds, since Debian's kernel ships none of them, and every row gets its guest
time limit as `pubcap=300`.
