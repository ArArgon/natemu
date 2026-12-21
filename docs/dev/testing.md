# Testing natemu

`tools/natemu-test` runs natemu's tests on any Apple Silicon Mac. The first run on a machine builds or downloads what
the tests need (natemu itself, the fexc compiler, test programs, pinned tools) into a cache shared by all your
checkouts; later runs reuse it. Nothing has to be copied from another machine. The requirements this implements are in
[the spec](../superpowers/specs/2026-11-17-test-framework-design.md).

## Running tests

```sh
tools/natemu-test run                     # the tests your change concerns (the "affected" tier)
tools/natemu-test run --tier smoke        # one small case of everything, plus all unit tests
tools/natemu-test run --gate              # everything: what must pass before a merge that needs it (below)
tools/natemu-test run --tier debug        # profiling workloads: where natemu's time goes (below), never in the gate
tools/natemu-test run tests/fp            # one family; any pytest selection works (-k, node ids)
```

`run` without a tier looks at what you changed since `main` (committed or not) and runs every unit test, every
family's smoke cases, and the families whose declared paths match your changes. Files no family claims are listed so
you can decide whether to widen the run. On a branch far from `main`, `--base COMMIT` diffs against that commit instead
(for example the commit your previous run tested), so only what you changed since then is selected.

**Running on another Mac over ssh.** A login over ssh gets a soft open-file limit of 256, too few for a natemu boot
(it fails with `fexc channel: shm_open: Too many open files`): run `ulimit -n 61440` (macOS's per-process maximum,
`kern.maxfilesperproc`) first. A non-interactive ssh command also lacks Homebrew on its PATH: start it with
`eval "$(/opt/homebrew/bin/brew shellenv)"` and put Homebrew's LLVM first, as the [README](../../README.md) says. A clone
there also needs a local `main` branch: `run` diffs against it, and the `fexc-replay` case builds the compiler at the
checkout's merge base with `main` (without one it fails with "no merge base with main").

Runs from different checkouts and agents share the machine safely: each test asks the machine's queue before it
starts. Tests that need the machine to themselves (timing bounds) run in *exclusive windows*: queued exclusive tests
from every run go back to back once the machine is idle, then shared work gets its turn again. A quick run waits at
most for the window in progress. Between runs of the same priority the queue is fair: the run that has had the least
machine time goes first, so a one-test run is not held behind a six-thousand-test one, and a run that has had nothing
for 30 minutes goes to the front. VMs started outside the framework through `tools/vmlock.py` queue the same way.
`tools/natemu-test replay` replays recorded runs through these rules, without running anything: use it to check a
scheduling change.

```sh
tools/natemu-test submit --tier smoke     # start a run in the background; prints its id
tools/natemu-test status                  # the machine's queue: what runs, what waits and why
tools/natemu-test status RUN              # one run
tools/natemu-test wait RUN                # wait for it; exits with its status
```

```sh
tools/natemu-test prepare --tier bench    # build and fetch what a selection needs, run nothing (same selection as run)
```

Preparation only claims the machine when something is missing; what is already in the cache is just looked up.

Each run keeps its output in `.natemu/runs/<id>/` (JUnit in `junit.xml`, every worker's log under `units/`, each
runner case's log under `runner/`). A passed case's output folder is deleted as soon as it passes; a failed case keeps
its own in `out/<case>` (`run --keep-outputs` keeps them all). The 20 newest runs are kept, and any run folder with a
file named `keep` in it.

At the end of every run a `times` section says where the time went: start-up and collection, preparation (what was
built and what came from the cache), the tests themselves, and the report, with each family's share and its longest
unit. `tools/natemu-test times [RUN] --detail` shows it again later with the cleanup after the run, every unit split
into queue, start-up and test time, and the slowest requirements to prepare.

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
whose recipe, runner or expectations changed, add `--tier campaign -k SUITE`. A shared script counts for every suite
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
- **At a checkpoint** (when a pooled change set is ready to keep, review or merge): run `tools/natemu-test run` (or
  `--gate` where [When the gate is needed](#when-the-gate-is-needed) requires it — including changes on shared paths
  such as code identity, dispatcher and lookup tables, resident entry and exit, register save, admission, or the FEX
  fork's output), plus any benchmarks that decide or update numbers, once for the whole change set.
- **Heavy runs, once per checkpoint, in the queue:** `--gate`, multi-vCPU stress, campaign boots and benchmarks run
  when a change set's fixes are all in, not between fixes. Where the gate is needed (above), it passes at that exact
  commit unless the user explicitly bypasses it.
- **A failure at a checkpoint** sends the work back to quick iteration, with the failing case added to the narrow set.
- **Report which tier ran.** A narrow or affected pass never stands in for the gate.

## Machines and resources

- **Spread large runs across Macs.** A gate can be split by family across Macs at one commit and the verdicts
  combined (AFP variants on a Mac with AFP, see `--complete` and `--with-run` above). Benchmarks never combine Macs.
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
- **Smoke is a quick sample** of each family; whole corpora belong in the gate.
- **Run a variant** (block size, AFP, floating-point mode) over a whole corpus only where it changes what is checked.
- **Say in the change notes** how much a change adds to the gate's unit time, and why.

## What a result means

Besides passed and failed (a failure fails every run, exit status 1):

| Result | Meaning | Fails the run |
| --- | --- | --- |
| excluded | the family's rule says this case does not apply to this variant (the reason is shown) | no |
| not-runnable | this machine cannot run it, for example a variant that needs AFP on a Mac without it | a gate, unless covered or accepted by a person (below) |
| stale-lock | the test's locked answer no longer fits its inputs, or the case has no answer yet: re-seed | yes |
| build-failure | an input built here differs from the locked one, or a build failed | yes |
| unpreparable | a download or other preparation failed (no network, upstream gone) | yes |
| exclusion-changed | the family's rule now excludes other cases than its lock records | yes |
| unsupported | natemu stopped at a declared limit of the program harness | no |
| reused | an identical earlier run's output, checked again against the current lock | no |

A run that fails exits with status 1, and so does `tools/natemu-test wait RUN` for it; a gate also fails when it
selected nothing.

A campaign (`--tier campaign`, `tests/correctness`) judges each test it runs by that test's own verdict, and adds:

| Result | Meaning | Fails the run |
| --- | --- | --- |
| expected-fail | the test failed and its suite lists it in `expected`, with the reason | no |
| unexpected-pass | the test passed although `expected` lists it: remove the entry | yes |
| flaky | the test is listed in `flaky` and failed again when its part was rerun | no |
| missing | the image lists the test, but the run never reported it (the guest crashed or hung) | yes |
| stale-entry | an `expected` or `flaky` entry names a test the image does not have (renamed or removed?) | yes |
| unverified | the test ran to the end, but nothing checks that its output is right | no, and never a pass |

A suite's `part_args` are options of the campaign's own runner, added to each part's `part=` word on the kernel command
line; the stress suite uses them to run a small smoke size (`scale=0.05,timeout=20`). Set `TESTKIT_PART_ARGS` to
replace them for one run: `SUITE:ARGS` for one suite, several separated by `;`, an empty ARGS meaning none (the
runner's defaults). `TESTKIT_PART_ARGS=stress:scale=1,timeout=240 tools/natemu-test run --tier campaign
tests/correctness/family.toml -k stress` is the original full-size stress-ng campaign, and
`TESTKIT_PART_ARGS='stress:scale=1,timeout=240;litmus:'` runs both at full size. A value without `SUITE:` applies to
every suite of the run that no entry names.

Each part boots its own VM and claims as many cores as that VM has vCPUs, at most the suite's `needs.cores`: public's
1-vCPU parts claim one core each, so they run side by side.

A Mac with every feature (an M4) runs everything alone. On a Mac without one, a gate in which everything that ran passed ends
not passed, under a red line such as `ALL TESTS PASSED, BUT 8 TESTS DID NOT RUN ON THIS MACHINE`, the list of them and three
ways to close it, each a later command. Nothing is asked while the run goes (a prompt would block a run nobody watches); an
agent that ran the gate hands the choice to the user and then runs the command for it:

1. **Ignore those tests (risk: high).** Nothing has checked them on this commit. `tools/natemu-test run --gate --complete
   RUN --accept-not-runnable` on the same machine runs nothing again and passes the gate without them; the flag records a
   person's decision and is never a default.
2. **Run only those tests on a machine that can (risk: medium-low).** There, on the same commit: `tools/natemu-test run
   --gate --complete RUN` (RUN being the first machine's run folder, copied over) runs only what that run reported
   not-runnable and gives the verdict of both runs together.
3. **Run the whole gate again on that machine (risk: low).**

The other way round, a gate can count another machine's run of the same commit:
`--gate --with-run .natemu/runs/<id-from-the-M4>` counts the variants this Mac cannot run as covered where they passed
in that run. `--require-real afp` places "AFP absent" variants only on a Mac that really lacks AFP instead of hiding it
on one that has it. Such a mosaic is for correctness runs only, whose pass and fail do not depend on the machine;
timings do, so a benchmark never combines runs from different machines.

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
harness = "programs"                            # a module in testkit/harness, or "file.py:Class" in this folder
input = "i8"
reference = "qemu"                              # what produces the answers when seeding: qemu or x86
matrix = { "engine.fp" = ["fast", "accurate"], "host.afp" = [true, false] }
needs = { cores = 1 }                           # or exclusive = true + why, perf = true, dedicated = true, mixed = true
smoke = ["i8-forms-000"]
batch = 64
```

`mixed = true` beside `perf = true` lets a case that claims more cores than the Mac has performance cores take the whole
machine instead, so its vCPU threads also run on efficiency cores (`smp` and `litmus`: two 4-vCPU VMs at once). Not on an
M1, whose efficiency cores have no TSO: there such a case is not-runnable unless the Mac has that many performance cores.

A unit without `perf` runs on an efficiency core when no performance core is free, but only if it ends sooner there than by
waiting for one. How much slower efficiency cores are (about 3x on an M2 Max) is measured once per Mac and macOS version,
in about 6 s at the first `natemu-test` start with nothing else running, and cached; `tools/natemu-test status` shows it.
`NATEMU_TEST_E_SLOWDOWN` overrides the factor (1 turns this off). So a long unit is not started on a slow core near the
end of a run, and recorded durations are kept in performance-core time.

Each combination of matrix values is its own test, named like `i8-forms-000[afp=False,fp=fast]`. `engine.*` and
`machine.*` keys are natemu settings; `host.<feature>` keys are requirements on the Mac (features are listed in
`tests/features.toml`). A machine with a feature also runs the variants that need it absent by hiding it: the feature's
`hide` settings reach every natemu the variant starts ([A case's launch](#a-cases-launch)).

Where x86 leaves a result to the processor, a locked answer would pin one processor's choice. A programs suite with
`judge = "approx"` judges RCPPS, RCPSS, RSQRTPS and RSQRTSS by the Intel SDM's rules instead
(tools/models/afp_fp/approx.py): any result within the SDM's error bound passes, the results the SDM fixes are
required, and the rest of the program is still checked against the locked answer.

A natemu bug a test catches never blocks a run: list it in the family's `known-bugs.toml` (`[bug.<id>]` with a
`note` and `cases` patterns over the node id, `*` and `?` wildcards). The test keeps running; a failure is reported as
`known-bug`, grouped by bug, and a pass as `known-bug-passed` (remove the entry). Neither fails the gate
(testkit/known_bugs.py).

### Adding a test for an instruction

A test for one x86 instruction is a small straight-line program in one of the program corpora. Each corpus is produced by
a generator under `tools/reference/`, named in the family's `[input.*]` entry (the boot-time interpreter's by
`tests/interp/interp_cases.py`): add the program to the generator whose subject fits, then seed (below) and commit the
generator and the lock together.

| Subject | Family, suite | Generator |
| --- | --- | --- |
| integer, flags, addressing, branches in general | `tests/programs`: `fix` (fixed forms), `seed` (random) | `gen_slice1.py` |
| structured control flow | `tests/programs`: `s2d` | `gen_slice2.py` |
| MOVBE, MMX, AES-NI, PCLMULQDQ, PDEP/PEXT | `tests/programs`: `i9`, `i9-big` | `gen_i9.py` |
| string instructions (MOVS, STOS, LODS, SCAS, CMPS; REP forms, overlapping REP MOVS) | `tests/programs`: `i2`; their mid-string faults `tests/faults`: `loopfaults-i2` | `gen_i2.py` |
| the 0x67 address-size prefix, XLAT | `tests/programs`: `i10` | `gen_i10.py` |
| several REX prefixes | `tests/programs`: `rex` | `gen_rex.py` |
| FS/GS segment overrides | `tests/programs`: `i7` | `gen_i7.py` |
| SHA, ADX, XSAVEOPT/XSAVEC | `tests/programs`: `sha`, `adx`, `xsave` | `gen_sha.py`, `gen_adx.py`, `gen_xsave.py` |
| the 66 prefix on near branches | `tests/programs`: `br66` | `gen_br66.py` |
| string compares (PCMPxSTRx), x87 transcendentals | `tests/programs`: `i6b` | `gen_i6b.py` |
| SSE, AVX, AVX2, FMA, F16C (floating point) | `tests/fp`: `i8`, `i8b` | `gen_i8.py` |
| 16- and 32-bit boot code (real mode, 16- and 32-bit protected mode, compatibility mode at CPL 0: the boot-time interpreter's) | `tests/interp`: `references` (QEMU's and KVM's answers), `natemu` ([format](interp-cases.md)) | `tests/interp/interp_cases.py` |

An instruction none of these fits gets its own generator, `[input.<name>]` and `[[suite]]` in `tests/programs` (or
`tests/fp` when its result depends on the floating-point mode or on AFP). Faults, paging, interrupts and several vCPUs
are not program corpora: those are cases of the runners the `faults`, `system` and `smp` families call.

A family's `rules.py` may define `applies(suite, case, variant, met)` returning a reason to exclude a case from a
variant. A variant only ever checks correct behavior; testing a documented wrong behavior belongs in its own test.

### A case's launch

natemu and natemu-host read their settings from a launch file and `--set KEY=VALUE` only, never from environment
variables (debug settings are keys too: `natemu --help-debug` lists them). A runner or bench case that starts natemu
declares its launch in `family.toml`, in natemu's own format ([configuration](../guide/configuration.md)):

```toml
[[suite]]
name = "smp"
kind = "judged"
harness = "runner"
matrix = { "engine.fp" = ["fast", "accurate"], "host.afp" = [true, false] }

[suite.launch]                                  # every case of the suite
machine = { ram = "2G", vcpus = 4 }
engine = { fexc = "{fexc}", runtime = "{natemu_runtime}", fp = "{fp}" }

[suite.cases.ipi]
argv = ["tests/smp/run_ipi.py", "--launch", "{launch}", "--natemu", "{natemu_stub}", "--out", "{out}"]
launch = { boot.kernel = { image = "{raw}/vmlinuz", cmdline = "console=ttyS0" }, debug.pcid = { slots = 8 } }
```

- The case's table is merged over the suite's key by key; an array (`[[disk]]`) is replaced whole, and a case cannot
  remove a suite key. Under both the framework puts `engine.compile_cache = "{compile_cache}"`, its own cache; a table
  that says `"off"` keeps it off.
- Placeholders are the ones the case's argv may use, plus `{compile_cache}` and the matrix parameters by the last part of
  their key (`{fp}`, `{vcpus}`). A string that is exactly one matrix placeholder takes the parameter's type
  (`vcpus = "{vcpus}"` is a number); any other use is text.
- A variant that hides a host feature (`host.afp = false` on a Mac with AFP) adds its setting
  (`debug.translation.hide_features = ["afp"]`) last; a case whose table sets that key itself is refused.
- The framework renders the table after the inputs resolve and the variant is chosen, writes it to
  `{out}/launch.toml` just before the case starts and passes its path as `{launch}`. The case's log ends its header with
  the file. A case without a table runs as before.
- A table the framework cannot render fails its case at once, naming it: an unknown placeholder, `{launch}` without a
  table, a hidden feature on a case without a table, or a bench case in a `TESTKIT_BENCH_AT` round whose revision
  predates `crates/launch/`, which cannot read the format.

A script starts natemu only through `testkit.launch`: it loads the framework's file, sets what it decides at run time,
and starts it.

```python
from testkit.launch import Natemu, sets
from testkit.launchfile import LaunchFile

lf = LaunchFile.load(a.launch).set('boot.kernel.cmdline', cmdline).set('disk.root.path', overlay)   # disk.<id>.<field>
with Natemu(a.natemu, lf, out / 'boot-1') as vm:       # writes out/boot-1/launch.toml; natemu --config it, own process group
    vm.wait_for(r'login: ', timeout=300)                # the serial output, line endings cleaned: vm.serial()
print(vm.exit_status, vm.stop_reason)                   # stop_reason: natemu's last `natemu: <Stop>` line, `Power(1)`
```

`Natemu` puts COM1 in the work folder unless the launch names a file, keeps standard output and error there, stops the
whole group (SIGTERM, then SIGKILL) when the block ends, and refuses a launch without `engine.compile_cache`. natemu-host
takes the same file: `[host, '--config', launch, *sets({'engine.fp': 'accurate'}), runtime, 'run-program', ...]`. A
script never builds a launch from nothing; it only overrides run-time settings on the framework's file and saves the
result next to it. The run-program scripts start natemu-host through `testkit.program_harness` (its common options, the
build, one `run-program` invocation from the case's launch file). No script sets a `NATEMU_*` variable to configure
natemu or natemu-host: they read none.

What scripts share lives in `testkit/`, not in `tests/lib` (which keeps only test logic and starts no process):
`launch` and `launchfile` (the launch file and the process), `program_harness`, `results` (the case's `results.json`),
`control_client` (natemu's control socket), `guest_userland` (the guest benchmarks' initramfs) and `boot_timing` (one
timed boot). `testkit/tests/test_layout.py` checks that natemu starts only from a launch file and that `tests/lib`
starts no process.

## Seeding and locks

Deterministic tests never need QEMU or the x86 machine when they run. Whoever adds or changes one seeds it once:

```sh
tools/natemu-test lock tests/fp           # build inputs, run the reference, write tests/fp/tests.lock
tools/natemu-test check-lock              # stale entries, suspicious answers, cases without an answer
```

The lock holds only hashes: of each built input and of each case's answer (the normalized final state). Commit it
with the change. Seeding uses Apple's `container` for QEMU (`container system start` once per boot); cases whose
reference is `x86` need `NATEMU_X86_HOST=user@host` and are left without an answer otherwise, so they report
stale-lock rather than pass.

### A changed static-expectation program

Some runners no longer ask QEMU: they judge by an expectation written from the program (K1: `tests/system/k1_expected.py`),
and a unit test shows the expectation equals QEMU's answer, whose hash is kept in `tools/reference/crosscheck/<row>.json`
(`tools/reference/crosscheck.py`). When a program changes, its answer key changes and the unit test fails with "no QEMU
answer recorded for ..." until QEMU answers the new program. For K1 the seed-only cases `k1-qemu-reference-<program>`
(`tests/system/run_k1_reference.py`) do it: they run only with `TESTKIT_SEED_ANSWERS=1`, never otherwise and never in a
gate, run each program at 1-4 CPUs on the pinned QEMU and compare its answer with the expectation (a difference fails the
case: stop, it is a real difference). `-k` selects by substring, so a subset is `-k "k1-qemu-reference and (l1 or miss)"`.
On a machine with the pinned QEMU in its framework cache:

```sh
TESTKIT_SEED_ANSWERS=1 tools/natemu-test run tests/system -k "k1-qemu-reference and (l1 or miss)"   # twice: RUN1, RUN2
tools/natemu-test lock tests/system --from-run RUN1 RUN2
PYTHONPATH=. <natemu-test's venv>/bin/python tools/reference/crosscheck.py take tests/system k1 --from-run RUN1 RUN2
```

`take` moves those answers out of the lock into `crosscheck/k1.json` (older rows stay); commit that file (and the lock if
it changed) with the program change, then run `tests/system/test_k1_expected.py`. The other crosscheck rows (`i5b`, `l3`,
`m2`, `slice1`, `slice2`, `slice3`, `x4`) have no seed case yet: one is added the same way (a `seed_only = true` case whose
script runs the programs through `smp.run_image`).

## Where amd64 inputs are built

Inputs built for x86-64 (the recipes' Debian packages, the campaign images, stress-ng) build in one pinned amd64
Debian container image. By default that is this Mac's Apple `container`, through Rosetta. A machine can send them to
a real x86-64 Linux machine instead, where the same image runs natively under Docker (several times faster):

```toml
# ~/Library/Caches/natemu/testkit/config.toml (this machine, every checkout), or .natemu/config.toml (one checkout)
[build]
builder = "ssh:ubuntu@x86-box"
```

Entries are keyed by what they are built from (the recipe, its sources, the pinned image) and the platform: this
Mac's Rosetta or a native x86 machine, which never stand in for each other because Rosetta presents a different CPU.
Which x86 machine builds them (its address, CPU, kernel) is not in the key, so moving the builder means editing the
address and the cache stays valid. That relies on the recipes being hermetic: they pin their target flags (no
`-march=native`, no configure probe of the build machine's CPU), and a recipe found to depend on the machine it
builds on is a recipe bug. Campaign images and stress-ng record which machine built them: its address,
`/etc/machine-id`, kernel release and CPU model. The benchmark image (`[bench] builder`) is the exception: it builds
on the machine's own unpinned userland, so it stays keyed by that machine's address. Only upstream inputs (sources, packages, the builder image) are pinned; what a build produces is
recorded (its hash, in the entry's provenance), never required to match an earlier build.

The x86 machine runs at most two builds at once (`BUILD_SLOTS` in `testkit/inputs.py`), shared by every Mac that uses
it, so the first images come back early instead of all of them late. While a campaign image builds there, its run
holds only a *light* claim on this Mac: it takes no cores and never holds up an exclusive window or other runs' work.

## The cache

Everything a machine builds or downloads lives in `~/Library/Caches/natemu/testkit` (`NATEMU_TEST_CACHE` to move it),
identified by what it was built from, and is shared by every checkout. Entries are read-only once built. After each
run the cache is cleaned down to its cap (100 GiB; `NATEMU_TEST_CACHE_CAP`), least recently used first, keeping what
any live checkout used last and what running runs hold. `tools/natemu-test gc` cleans on demand. Each checkout's own
cargo `target/` folder is not part of it.

```sh
tools/natemu-test clean      # this checkout's finished run folders and leftover temporary folders; cache down to its cap
tools/natemu-test purge      # the same, and every cache entry no running run uses: the next run rebuilds what it needs
```

Both take `--dry-run` to say what would go and how much, and `--all-worktrees` to include every checkout that has
run tests on this machine (other worktrees' run folders are otherwise kept). Neither touches a running run, a run folder with a `keep`
file, the current Python environment or the machine's scheduler state and recorded durations.

Downloads are declared once in `tests/resources.toml` with their URLs and pinned sha256; nothing is used unverified.

## Benchmarks

```sh
tools/natemu-test run --tier bench                    # every benchmark, each alone on the machine
tools/natemu-test run --tier bench -k guest-zstd      # one
```

`TESTKIT_BENCH_AT=REV tools/natemu-test run --tier bench ...` measures natemu and its compiler as committed at REV
instead of the checkout's (built from `git archive`, cached), with the same cases, kernel and image: a baseline for
the same round. The profile and sampling cases' residents (`{runtime_perf}`, `{runtime_profile}`) are built at REV too. `TESTKIT_BENCH_VCPUS=4` runs the guest benchmarks at 4 vCPUs (default 1). Benchmarks keep the machine
they always measured: a case that starts the `natemu` CLI gets `--set machine.pvpanic=false`, `--set
machine.smbios=false` and `--set machine.ps2=false` (through its runner's `--natemu-set`), each when the build's source
tree has that key, so an older build (a `TESTKIT_BENCH_AT` baseline) runs unchanged
(`testkit/harness/bench.py`).

`tests/bench` wraps the existing `tools/bench` scripts unchanged: the micro-benchmarks against QEMU, the SMP tools, Linux
boot times, and the guest benchmarks of [benchmarks](benchmarks.md) (12 programs at 1 vCPU, and `zstd` on QEMU for
comparison). Each takes the whole machine. Numbers are written per machine, to
`.natemu/runs/<id>/bench/<machine id>/<benchmark>/`, and never compared across machines.

For the [context switch diagnostic](microbenchmarks.md#context-switches) run both PTI settings with and without
profiling on an idle machine. Repeat with `TESTKIT_BENCH_VCPUS=4`. The thread pair and the process rings carry one
token, so four vCPUs measure the scheduler's placement and wakeups with more CPUs available.

```sh
tools/natemu-test run --tier bench -k 'guest-switch and not reference'
tools/natemu-test run tests/system/family.toml::system/k2-cost
tools/natemu-test run tests/bench/family.toml::bench/guest-hackbench tests/bench/family.toml::bench/guest-hackbench-profile
TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host tools/natemu-test run tests/bench/family.toml::bench/guest-switch-reference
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
recipe, its Debian packages and sources from a fixed snapshot.debian.org date), and then comes from the cache; the kernel is Debian's pinned package. Where it is built is a setting:

```toml
# .natemu/config.toml (this machine only, not committed); or NATEMU_BENCH_BUILDER=...
[bench]
builder = "local"                   # default: this Mac, in an amd64 Debian container through Rosetta
# builder = "ssh:ubuntu@x86-box"    # a real x86-64 Linux machine: the recipe is copied there, built, fetched, removed
```

The M1 performance check (`m1-perf`, natemu at the fixed baseline commit ecec5d77 against the current build) is retired: M1 is
closed, and that baseline build cannot read launch files.

The `glmark2` suite is OpenGL rendered by the CPU (`tests/bench/run_glmark2.py`): glmark2 on Mesa's llvmpipe under Xvfb,
ten 5-second scenes, 4 vCPUs, 5 boots and the median per scene. Its guest userland is the input `glmark2-inputs`
(`{glmark2_inputs}`), built from `tools/bench/glmark2` in the amd64 builder from a fixed snapshot.debian.org date, its
package list pinned by the recipe's `packages.txt`. `glmark2-natemu` and `glmark2-qemu` let llvmpipe use AVX2,
`-sse41` holds it to SSE4.1; `glmark2-kvm` and `glmark2-kvm-sse41` boot the same guest under KVM on the x86 machine and,
like `io5-solo32-reference`, run only with `TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host` (one at a time there:
they share a lock file on that machine).

The `speedometer` suite is web browsing (`tests/bench/run_speedometer.py`): WebKit's Speedometer 3.1 in headless Firefox
ESR 140, 4 vCPUs, 4 GiB, 3 boots of 5 iterations each, the median of the boots' scores and each suite's median of the
boots' mean times. Its guest userland is the input `speedometer-inputs` (`{speedometer_inputs}`), built from
`tools/bench/speedometer` in the amd64 builder (Debian's packages from the fixed snapshot.debian.org date, pinned by
the recipe's `packages.txt`, and Speedometer at a fixed commit of its release/3.1 branch); the runner appends its init
and the files of `tests/bench/speedometer` (the results hook, the guest's web server, Firefox's profile and policies).
Speedometer is served from inside the guest, which has only its loopback network. `speedometer-natemu` and
`speedometer-qemu` are natemu and the control group; `speedometer-kvm` boots the same guest under KVM on the x86 machine
and, like `glmark2-kvm`, runs only when seeding (one at a time there, under its own lock file). `speedometer-natemu-warm` runs Firefox as a
desktop does, its translated code kept on disk from earlier sessions: natemu's persistent compile cache is a folder in
the case's own, filled by one untimed boot of the same iterations, and the 3 timed boots reuse it (`--compile-cache
warm`; the folder is removed at the end). Every other case keeps the cache off.

`io5-solo32` is the 32-bit toolchain build (`tests/io/run_io5.py --i386`): in one boot of the Debian cloud image, CPython's
`./configure` and `make -j4` by the 64-bit userland and then by a Debian i386 userland that `debootstrap` installs in the
guest, whose python must give the x86 reference machine's answers (a pinned hash). `io5-solo32-qemu` is the same under
QEMU, `io5-solo32-profile` writes natemu's timing log (`tests/io/io5_compiles.py DIR` summarizes it), and
`TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host tools/natemu-test run --tier bench -k io5-solo32-reference` boots it on the x86 machine under
KVM to record that hash and real x86's times. That last case is marked `remote = true`: nothing runs or is timed on this
Mac, so it takes one core instead of the whole machine, and it is skipped in any run that is not seeding.

The computed-exit census (`census` suite, [EL0 sampler plan](el0-sampler.md) chunk 2) counts the
benchmarks' indirect calls, indirect jumps and returns under QEMU: a QEMU 11.1.2 built with plugins
(`artifacts.qemu_plugins`, its own cache entry beside the control group's `qemu-system`) runs the guest with the plugin
`tests/bench/plugins/indirect.c`, and `tests/bench/census_report.py` reduces its counts to the shares of indirect executions going to each site's main target and top two, the
return model's hit rates and rates per 1,000 guest instructions (`guest-build-census` and the others; `io5-solo32-census`
for the i386 toolchain build's steps). They are counts, not timings: each claims a few cores, not the machine. The
plugin's own check, `census-check`, runs a small program whose every count is known and runs with the family.

The `-sample` cases (`guest-build-sample` and the other guest benchmarks, `guest-build-sample-4`, `io5-solo32-sample`) are
profiles of where the vCPUs were, from natemu's EL0 sampler ([plan](el0-sampler.md)): the resident built with
its `perf` and `profile` features, `--sample-us 250` on the runner, then `tests/bench/sample_report.py`, which writes
`NAME.report.json` and `NAME.report.md` beside `NAME.samples` and `NAME.objects` in the case's folder (samples by kind and
place per phase, the top blocks, each sampled word's role and the top symbols: the kernel's from the booted bzImage's kallsyms,
the user's by finding each block's guest bytes in the bench image's binaries). The roles' classifier
(`tests/bench/sample_roles.py`) is checked on fexc's own output by `tests/static`'s `sample-roles` case, an idiom corpus whose
every word must get its idiom's role: a change in fexc's output shape fails there. `guest-sampler-cost` measures what sampling costs: off against on, alternating, three rounds.

The image's expected outputs are recorded by whichever machine builds it, and every benchmark result names the builder.
Switching builders builds a new image rather than reusing the other one's. Not
in the framework yet: the drift canary and stored baselines (`tools/bench/canary.py`), which keeps its baselines in the folder `tools/raw_root.py` names.

### Comparing Speedometer runs

Speedometer's own score hides which suites moved, and a single run is within a few percent of another run of the same
build. Every Speedometer run therefore keeps its per-suite, per-iteration times: the Firefox cases
(`speedometer-*`, `run_speedometer.py`) in `result.json` (`suite_iterations`: per suite, per boot, the five iterations'
ms; `iteration_scores`; `steps`: the page's per-test and sync/async step values) and `bench.jsonl`; the Chromium cases
(`desktop-kde-browser*`, `run_desktop.py`) in `result.json` (`speedometer.suites`: mean and iterations per suite;
`speedometer.steps`) and as a table in `report.md`. Both read the one results line the page's hook prints on the console.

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

```sh
tools/natemu-test run --tier debug                          # every profile, each alone on the machine
tools/natemu-test run --tier debug -k web-tooling-profile   # one
```

The debug tier holds profiling workloads: larger real programs run on natemu to show where its time goes, not to
score it. Like `campaign` and `bench` it runs only when named (`--tier debug`), never in smoke, affected or the gate,
and its cases need the machine to themselves as benchmarks do. Their numbers are never the benchmarks page's: they come
from natemu's `perf` resident (`{runtime_perf}`, the build the `-profile` bench cases use), which counts and times what
the resident does at some cost of its own. Each case writes natemu's timing log (`debug.run.perf_log`) and sums its `vcpu`
lines over the vCPUs (`tests/bench/guest_userland.py`): each resident bucket as a share of the vCPUs' busy time
(`cpu_ns`: `guest` is translated guest code, `shadow` building shadow page tables, `abort` stage-2 and shadow aborts,
`host` exits to the host, `tlb` CR3 loads and other TLB flushes, and the rest), the host's translation time
(`host.translate`), and the counters that show how the shadow tables fare (`state.shadow_resets`, `state.evictions`,
`k1.page_faults`, `k1.cr3_loads`, `k1.invlpgs` and others). The case folder's `result.json` holds it all and
`report.md` says it as text; the timing log stays beside them for a closer look.

Its suite `debug` (`tests/bench/family.toml`), 4 vCPUs, 4 GiB, the translation cache off, one boot each:

- `web-tooling-profile`: the V8 team's Web Tooling Benchmark v0.5.3 (`tests/bench/run_web_tooling.py`): 18 JavaScript
  tools (Babel, TypeScript, Prettier, terser and others) on Debian's Node.js 20, each tool's runs per second and their
  geometric mean as the benchmark prints them, about 7.5 minutes on natemu. Its input `web-tooling-inputs`
  (`{web_tooling_inputs}`) is built from `tools/bench/web-tooling`: the benchmark at a fixed commit, its npm
  dependencies from its own `package-lock.json`, bundled into one file by its build. The bundle is built for the
  browser, so the benchmark's `--only` flag does nothing: every run runs all 18 tools. V8 places its heap pages at
  random addresses, more than natemu's pool of shadow tables holds: about a million full shadow resets per run, with
  `shadow` and `abort` each about a quarter of `cpu_ns`.
- `speedometer-profile`: Speedometer 3.1 as the `speedometer` bench cases boot it (the same input), one boot of 5
  iterations, with its score: a browser runs many processes on each vCPU, so CR3 loads and the `tlb` bucket show here.
- `speedometer-profile-warm`: the same with the compile cache warm, as `speedometer-natemu-warm` (one untimed boot
  fills it, the profiled boot reuses it), so translating Firefox's own code drops out of the profile.
- `web-tooling-sample` and `speedometer-sample`: the same workloads (one boot each) under natemu's EL0 sampler, as the
  bench family's `-sample` cases: the resident with its `perf` and `profile` features (`{runtime_profile}`), `debug.profile.name`
  every `{sample_us}` us, then `tests/bench/sample_report.py` with the kernel's symbols and the userland's ELF files,
  which the runner writes as `userland.cpio` in the case folder. Its report (`NAME.report.md`) gives where the vCPUs
  were: samples by kind and place, the top blocks and symbols, block samples by word role (FEX's body, flag words, split
  checks and probes, dispatch slots and the rest). The phases are the boot, the benchmark (`run1`) and after, from the
  console lines the runner stamps as they arrive. JavaScript the engines compiled at run time is in no file, so its
  blocks stay at block level.

Its suite `desktop` (same file), the desktop profile (`tests/bench/run_desktop.py`): a KDE Plasma 6 Wayland session on
the Bochs display at 1920 x 1080, 4 vCPUs, 8 GiB, one boot each. Its input `desktop-inputs` (`{desktop_inputs}`) is built
from `tools/bench/desktop`: Debian 13's Plasma (KWin, plasma-workspace, plasma-desktop, no recommends), Konsole, Dolphin,
Chromium, Firefox ESR, Mesa's llvmpipe, systemd, perf, the dbgsym symbol tables of llvmpipe, KWin, Qt, Plasma and the
browsers, and Speedometer 3.1, as an ext4 disk with initramfs-tools' initramfs for the benchmarks' kernel. The runner
appends the guest's harness to the initramfs (`tests/bench/desktop`: the driver, the user's settings, a KWin script that
reports each window's arrival), so the workload changes without rebuilding the image. getty logs user `de` in on tty1 and
the login starts the session; the driver waits for the shell and the desktop to go quiet, then runs the case's phases:
20 s idle, the launcher, the Overview and the virtual desktops, Konsole's and Dolphin's first and second starts and
window moves, resizes and switches (`idle,ui,apps`), or the browsers' starts and Speedometer in Chromium
(`idle,browsers,speedometer`). The runner stays on the control socket, timing every page flip KWin presents, and saves a
PNG at each of the driver's snapshot points. Its analysis (`result.json`, `report.md`) splits each window (the session's
start, idle, each interaction, each app start up to its first window and on until the CPUs are quiet) by the resident's
buckets (the timing log's 5 ms `snap` lines), the translation requests begun in it (count, host time and parts, answers
from memory, the disk cache or fexc, and first-seen code: guest bytes the boot had not asked for before), the guest's own
page faults, disk reads and I/O time, the frames presented, and each guest process's CPU time. `desktop-kde-sample` adds
natemu's EL0 sampler (reported by `sample_report.py`, its phases the windows) and the guest's own perf, whose reports by
process and object say which process the time went to (a sample record has no address space); `desktop-kde-profile` is
the timing log with the compile cache off; `-warm` keeps the compile cache at natemu's default cap (512 MiB) across an
untimed boot of the same workload and the measured one, as a desktop's next session would; `-warm-8g` the same at a cap
nothing reaches; `-norandmaps` is an experiment, the guest's address-space randomization off. `desktop-kde-click-*` start
Konsole and Dolphin as a user does, through natemu's PS/2 keyboard (the launcher, the name, Enter: Plasma's launcher, KIO
and a systemd app unit), timed from the key through the launcher's D-Bus call to systemd and the process's creation to its
first window. `desktop-kde-webtooling-profile` runs the Web Tooling Benchmark's browser page in Chromium twice on the
same page (the page's "Start test", then "Test again"; the page is `web-tooling-inputs`' browser build), reporting each
run's and each tool's runs per second, wall time and seconds per iteration; `web-tooling-rerun` in the `debug` suite is
the same on Node.js (two runs of the suite in one process). The benchmark itself is slower the second time (acorn and
babel several times, on any machine), so compare a run with the same run elsewhere, not with the first.
`desktop-kde-browser-*` are the browsers' starts and Speedometer's (the sampled one without Speedometer:
V8's code makes the sampler's objects file outgrow a 16 GB Mac's free disk). Each window also gets its CR3 loads per
second, the switch-related buckets (`tlb`, `relink`, `link`, `abort`, `shadow`, `revalidate`) and link suspensions and
relinks (the timing log's `snapc` lines), and the split of its 5 ms intervals by how many vCPUs were busy (about one: the
serial stretches a hand-off between processes makes). `desktop-kde-kvm` boots the same guest
under KVM on the x86 machine, real x86's times, and runs only when seeding (`TESTKIT_SEED_ANSWERS=1
NATEMU_X86_HOST=user@host`), as the other KVM references.

The profile and sampling cases also summarize the resident's `host` bucket by what the vCPU thread did on the host
(serving translation requests, writing the timing log, ports and the rest). `TESTKIT_BENCH_AT=REV` runs them with the
profiling residents of REV too, beside REV's host and compiler.

## Runner families

The unit, fp and programs families have their own harnesses. The rest are runner families
(`tests/{boot,static,system,smp,faults,io,interp,devices}`; `interp`, the boot-time interpreter's cases and their QEMU and KVM
answers, has [its own page](interp-cases.md), and so do `boot`'s real-code suites, kvm-unit-tests and OVMF,
whose inputs the framework builds in the amd64 container: [real-code suites](real-code-suites.md)): each
case is one invocation of a script in the family's
folder (or `tests/lib`, for scripts several families share; [tests/README.md](../../tests/README.md)) that reports per case
(`results.json`), reads its inputs from the input root below and compares with QEMU's locked answers instead of running
QEMU. The scripts refuse to start outside the framework. To debug one, run its case with `--keep-outputs`: the case's
log (`.natemu/runs/<run>/runner/<case>.log`) starts with the exact command and the settings the framework gave it.

Seeding a runner family's QEMU answers is a run followed by a lock: run the cases with `TESTKIT_SEED_ANSWERS=1` (QEMU runs and
each case's answers are logged in the run folder), twice, then `tools/natemu-test lock tests/<family> --from-run RUN1 RUN2`.
Answers that differ between the two runs are dropped where no comparison uses them, and an answer that differs from the
locked one is refused rather than overwritten. Each answer is a hash, with the value inline when it is short, and the steps
that reproduce it (supplier, pin, program or image hash, arguments).

Some runner cases are answered by real x86 hardware instead: the `interp` family's `references` case (its KVM half)
and `boot`'s `*-kvm` cases (`exit-fw-kvm`, `exit-ap-kvm`, `kut-kvm`, `ovmf-kvm`) run under KVM on an x86 machine when
they are seeded. Seed them the same way with `NATEMU_X86_HOST=user@host` set too, for example
`TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host tools/natemu-test run tests/interp`, twice, then the lock; without it
they refuse to seed. That machine is an x86-64 Linux machine with KVM that `ssh user@host` reaches without a password
prompt (the scripts use `BatchMode`), whose user runs Docker and which has `/dev/kvm`: each run starts the builds'
pinned container image with `--device /dev/kvm`, installs Debian's QEMU in it (at the recipes' snapshot, so the machine
also needs the Internet) and removes it afterwards. An ordinary run never reaches the machine: it judges the locked
answers.

The compiler's own checks under `tools/fexc` (the smoke check, `check_sites.py`, `verify_precision.py`, `scan_skips.py`,
the serve and channel tests and the unittest files `test_fexc.py` and `test_slice1.py`) are the `fexc` suite of
`tests/static`, each case one script judged by its exit status. Three of its cases are not plain script runs:
`fexc-replay` shows that a compiler change left 64-bit output alone (it records the compile requests of one boot and
compares the answers of the compiler at the checkout's merge base with `main`, which the framework builds, with the
checkout's own; a change meant to alter 64-bit output fails it by design); `fexc-asm32` compiles FEX's 245 32-bit
tests offline and has the host admit every block; `fexc-precision-32` runs the precision and site checks on 32-bit code.

When an answer kept only as a hash differs, the failure can say only that it differs. Run the case again with
`tools/natemu-test run ... --diff`: a case that failed that way runs once more with live QEMU answers, and the message
adds what the runner's own field-by-field comparison reports. When the case then passes, either the locked answer is
stale or natemu fails only sometimes; rerunning without `--diff` tells them apart. That rerun's result is not counted.

The inputs those runners read can also be built on any machine instead of copied: `testkit.inputs.root()` makes a cache
entry laid out as those runners expect (the netboot kernel and initrd, the QEMU reference binary, the virtio block inputs and
kernel package, the network tools' root, the i7 and s2d program corpora, the fio preparation, a static stress-ng and
the devices family's initramfs, `tests/devices/run_platform.py prepare`'s folder, and its console cases' one,
`tests/devices/run_console.py prepare`'s; no expected answers) from pinned
downloads and recipes in the repo (`tools/io/network-rootfs` for the network tools, `tools/io/fio-prep` for Debian's
fio and its libraries, `tools/io/stress-ng` for stress-ng; each runs in the amd64 Debian container through Rosetta and
needs Apple's `container`). `testkit.inputs.matrix_inputs()` is `run_io_matrix.py
prepare`'s folder built from them, which `run_serial_stress.py` and `run_io_soak.py` read; they take the framework's
stress-ng with `--stress-provenance <its provenance.json>`. The runner harness points each runner at it with
`NATEMU_RAW_ROOT=<that folder>` and `NATEMU_STATE_ROOT=<the machine's state folder>`: the entry is read-only, and the
runners' port locks, result caches and reference work folder go to the state root. The VM lock is one file, `.vm.lock` in the
framework's state folder, which the scheduler and `tools/vmlock.py` both take.

A script run by hand finds the same input root through `tools/raw_root.py` (the newest `input-root` entry of the cache, or
`$NATEMU_RAW_ROOT`) and says what to run when the framework has not prepared one. Inputs come only from the
framework's cache: nothing reads a `natemu-raw` folder, and `testkit/tests/test_layout.py` fails when a file outside
`docs/` names it.

The Linux workload campaigns' images are built the same way: `testkit.inputs.campaign_image(suite)` runs
`tools/correctness/recipes/<suite>/build.sh` in that container (`remote.sh`'s stages as the user `ubuntu`, so the
paths baked into the image match the reference builds) and gives a folder with `<suite>.cpio.zst`, `<suite>-cases.txt`
(one `PART TEST` line per test, PART being the kernel's `part=` word) and `manifest.json` (every download with its URL
and sha256). Every downloaded file is checked against a pin file in `tools/correctness/recipes` (`common/` for what all
suites share). A build that finds no pin file writes the hashes it saw to the state folder's `repin/` and stops
before building; check them and copy them into the recipes. Recipes: openssl, torture, torture32, ltp, ltp32, stress, litmus,
cpyt/cpyb, public, libm, libm32, gstr, x86st and i386. The glibc math (`libm`) and string (`gstr`) recipes run
glibc's own `make check` once in the container, only to record each test's exact command, which the guest then runs;
the kernel x86 selftests' (`x86st`) list of tests not run (those that would stop the VM) is
`tools/correctness/x86st-skip.txt`.

Four campaigns of 32-bit programs compare with the x86 reference machine (`reference = "x86"` on the suite): `i386`
(small 32-bit C programs built static and dynamic, Debian's i386 BusyBox and CPython with part of its regression tests,
and 32- and 64-bit programs at once; in the gate, at 1, 2 and 4 vCPUs), and in the campaign tier `torture32` (the
torture suite built for i686), `ltp32` (the `ltp` suite's LTP and selection built for i686) and `libm32` (glibc's math
tests built for i686: x87 code; also with AFP hidden, and in accurate mode then). `ltp32` and `libm32` judge each test
by its own exit status, as `ltp` and `libm` do, against the reference machine's: a failure with the reference's own
status passes (it fails the same way there, as in `torture32`), and a test unsupported under natemu that passed there
fails. A `libm32` program that fails (all of them x87 long double or extended-precision deviations, listed in
`expected`) must also fail exactly as recorded for its floating-point mode, by the hash of its whole output and exit status
(`tests/correctness/libm32-fails-MODE.txt`); otherwise it is `changed`, a failure, so an expected program hides no new
failure and no case that fails by more. Record those after a change that alters them, on natemu, with
`TESTKIT_SEED_FAILURES=1`: delete the files first and record twice (a program whose failure differs between the two is
recorded `fp=*` and judged by failing alone; the family's test lists the only ones allowed). A recording run reports
what it records as unverified, and `--gate` refuses to start with `TESTKIT_SEED_FAILURES` or `TESTKIT_SEED_ANSWERS`
set. Its `expected_without.afp` entries name their deviation (`tests/lib/fp_deviations.py`); in accurate mode only
those whose deviation that mode keeps (`x87-band-ue-flag`) still apply. `torture32` and `libm32` boot with natemu's
reuse check on (`check_reuse = true` on the suite: `debug.translation.check_reuse`), so a translated block reused wrongly stops
the boot and its tests go missing. Their recipes share `tools/correctness/i386.sh` (gcc's
32-bit multilib in the sysroot, Debian's i386 packages through a third private apt), which the `x86st` recipe also uses
for the kernel selftests' `*_32` programs. The answers are files in the repo: each `i386` test's whole output in
`tests/correctness/i386/`, each `torture32` program's exit status and output hash in `tests/correctness/torture32.txt`,
each `ltp32` and `libm32` test's exit status in `tests/correctness/ltp32.txt` and `libm32.txt` (a suite's `answers`
key names its files: an answer for a test the image no longer lists is a stale-entry).
To record them after changing a program or the recipe, run the suite with `TESTKIT_SEED_ANSWERS=1
NATEMU_X86_HOST=user@host` (an x86-64 Linux machine with `zstd`, `cpio` and passwordless `sudo`): each part then runs
there instead of under natemu, in the image's own root (`chroot`), and the verdict writes the answer files; commit
them with the change. Such a run reports every test as unverified, never as passed, and writes
`tests/correctness/<suite>-reference.txt` (the machine's CPU and kernel, how it ran, the image). `ltp32`
(`reference_boot = "kvm"`) instead boots each part there under KVM, with the stock kernel, command line, vCPUs and RAM
of a natemu boot, since the kernel decides most LTP results, and the machine's CPU less protection keys,
which natemu's profile has not: the machine also needs Docker and `/dev/kvm` (QEMU is Debian's, at the recipes'
snapshot, installed in the builds' pinned container image at each boot). For `torture32`, `ltp32` and `libm32`, delete the answer file first
and seed twice: a program whose output hash differs between the two runs (it prints an address)
is recorded as `rc *` and compared by exit status alone (an `ltp32` or `libm32` test whose status differs, as `*`),
so seeding over an old file would mark changed programs that way too.

A recipe may also write `<suite>-boot.txt`, one `PART [kernel=FILE] WORD...` line per part: the kernel that part boots
(a file it built into the image folder, instead of the stock Debian kernel) and words added to its kernel command line.
The public campaign (`recipes/public`) uses it: its kernel test modules (KUnit, atomic64, bitmap, vmalloc, lock and RCU
torture) run on a 6.12.107 kernel it builds, since Debian's kernel ships none of them, and every row gets its guest
time limit as `pubcap=300`.
