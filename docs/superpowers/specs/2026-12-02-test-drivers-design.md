# Test drivers: the next phase of natemu's test framework (design)

Revision 7, December 22, 2026, against `main` 6d80edfb: a trial on three hard scripts held the model and made the proof
in section 8 stricter. For revision 6, a critic judged revision 5 against the requirements below, and
about half of it went. How scripts move over, in what order, is in [the migration
plan](../../work/test-drivers-migration.md). Revision 5, with the full inventories, is `git show
10090d88:docs/superpowers/specs/2026-12-02-test-drivers-design.md`. **[assumed]** marks what this page decided by itself
and a builder may change.

## 1. Requirements

A means that serves none of these goes. The owner has not yet confirmed the list as a whole.

| # | Requirement | Source |
| --- | --- | --- |
| 1 | Every test script moves to the new form; no old path is left. | owner, Dec 22: "don't worry about the conversion cost. we will do it anyway" |
| 2 | No test gets weaker to save time. | owner, Dec 22: "don't compromise safeguard over time saved" |
| 3 | Every long test says why it is long, and is shortened where the protection stays the same. | owner, Dec 22: "each long running test should be justified" |
| 4 | Flaky tests are fixed at the cause. Until then, a pass after a rerun is shown as flaky. A preemption by macOS earns one rerun. | owner, Dec 22: "not just repeats, systematic fix"; "just explicitly signal the flaky ones"; "rerun for a preemption" |
| 5 | The framework collects and displays benchmark results and metrics. Numbers are never compared across machines. | owner, Dec 22 and Dec 3 |
| 6 | VM settings can be injected or overridden at different places. | owner, Dec 22: "`features` is just a special case" |
| 7 | Most tests can run with a feature on, and each says whether it reached it, at a bearable cost. | owner, Dec 22: "how can we do better?"; "the tension is coverage vs time" |
| 8 | A test holds only its own logic; the framework does the chores. | owner, Dec 3 |
| 9 | A check has one fixed identity and cannot vanish unnoticed. | owner, Dec 3 (the check is the identity); not vanishing: this page's reading |
| 10 | It stays lean and simple: nothing is added unless it replaces more. | owner, Dec 2 (AGENTS.md, "Lean") |
| 11 | Results are saved as each check finishes and can be queried. | this page: since December 4 agents wrote about 432 commands by hand to parse results |

The first framework's requirements (November 17: any Mac, no stored data, locked answers, claims, selection, many
agents, caching) still hold: `git show 866a26e5:docs/superpowers/specs/2026-11-17-test-framework-design.md`.

**Out of scope:** what natemu does and what a judge accepts (except separate defect fixes); the `units` and `campaign`
harnesses, except where named here. Three later improvements stay outside a test and need no change to the model: splitting a
run over several Macs, choosing tests for a change more precisely (`testkit/select.py`), and shorter waits in the queue.

## 2. The model

| Term | Meaning |
| --- | --- |
| **check** | the smallest thing with a name and a verdict; selection, known bugs and comparison use its name |
| **group** | checks that share runs or a judgement; never split |
| **case** | one entry in `family.toml`: a driver, its parameters, its settings |

A worker process runs whole groups. That is scheduling only and appears in no verdict.

```toml
[[suite]]
name   = "slice1"
driver = "slice1_faults:Slice1Faults"        # MODULE:CLASS; replaces argv and harness
uses   = ["natemu", "fexc"]                  # tools, inputs and builds it needs
matrix = { "param.max_block" = [0, 1] }      # variants, as today; `param.x` sets a parameter
launch = { machine = { ram = "2G" } }        # settings, as today
[suite.cases.slice1]
uses   = ["corpus-slice1"]
params = { corpus = "corpus-slice1", access_slices = 5, guest_state_alias = "0xffff407abcde0000" }
smoke  = 32                                  # a count, a list of names, or true
[suite.cases.i7]
uses   = ["corpus-i7"]
params = { corpus = "corpus-i7", access_slices = 2, probes = false }
smoke  = 32
```

- Kept as today: `needs`, `launch`, `timeout`, `tier`, `seed_only`, `remote`, `shared_cores`. `timeout` is a key of its
  own; `params` holds only the driver's parameters.
- `rerun = "<reason and the work that tracks it>"` replaces `rerun = true` (section 6). `why_long = "..."` is required
  for a case recorded at over 100 s; a layout test checks it.
- **`uses`** is checked before any test starts, on cached runs too. One message lists everything missing, how to install
  it and which cases need it. Special builds (`hooks`, `perf`, `page-study`, ...) and shared guest images are named here; no
  test builds anything itself. It is resolved per case, so what one case names is ready before anything starts.
- Only `--tier smoke` samples, and never fewer checks than today. The affected run and the gate run every check.

## 3. A test

One class, three hooks. Everything else is the test's own logic, in its own file.

```python
class Driver:
    class Params: ...                                         # unknown keys fail before the run
    def groups(self, ctx, case) -> Iterable[Group]: ...       # what there is to check; starts no VM
    def run(self, ctx, case, group) -> None: ...              # default: do the group's runs, then call judge
    def judge(self, ctx, case, group, results) -> Iterable[Check]: ...

class Case:   name; variant; params; launch                   # launch: the resolved settings (section 5)
class Group:  name; checks = ()            # empty: one check, named like the group
              runs = (); data = None       # data: what the judge needs; must pickle
class Run:    name; program; options = (); sets = {}; build = 'natemu'; deadline = None; files = {}
class Result: launch; status; report; stdout; stderr; elapsed; work
                                           # a failed or timed-out run is a result, not an exception
class Check:  name; outcome = 'match'; diffs = (); note = ''; late = None                         # late: section 6
```

A test that runs small programs writes `groups` and `judge`. A test that boots a guest, reacts to it or checks a tool
writes `run`. Such a `run` usually judges as it goes; it may call `judge` itself, and `super().run` for groups that need nothing special. A benchmark
is either, in a suite with `kind = "bench"`. A judge that depends on a setting reads it from `Result.launch`, which
includes the run's own. For a guest boot, vCPUs and RAM are never parameters, so there is no second copy of them; for a small program the CPU
count is part of its text and may be one. A judge that needs further natemu runs (K1's baselines) lists them in the
group's `runs`.

```python
class Slice1Faults(Driver):                    # 14 cases today, each computing the whole corpus; 2 cases, 2 variants afterwards
    @dataclass
    class Params:
        corpus: str; probes: bool = True; max_block: int = 0; guest_state_alias: str | None = None; access_slices: int = 1

    def groups(self, ctx, case):               # logic: today's file, unchanged
        p = case.params
        programs = json.loads((ctx.need(p.corpus) / 'programs.json').read_text())['programs']
        cases = logic.expectations(programs, logic.probes() if p.probes else [], ctx.out)
        for i in range(p.access_slices): logic.access_cells(cases[i::p.access_slices])     # today's rule on today's shards
        options = (*(['--guest-state-alias', p.guest_state_alias] if p.guest_state_alias else []),
                   *([str(p.max_block)] if p.max_block else []), '--code-shape')
        for c in cases:
            yield Group(c[0], runs=(Run(c[0], logic.case_description(c), options),), data=c)

    def judge(self, ctx, case, group, results):
        r = results[group.name]
        if r.status != 0: yield Check(group.name, 'fail', ['host error']); return
        e = logic.evaluate(group.data, r.report)
        yield Check(group.name, e['outcome'], e['diffs'])
```

**`ctx`** is the only way to the outside; a test uses no `argparse`, `os.environ`, `subprocess` or fixed path, and the
layout test enforces it. It starts with what the first scripts need:

| Member | Gives |
| --- | --- |
| `out` | the check's folder, kept on failure |
| `need(name)` | something from `uses` |
| `answers` | locked reference answers |
| `machine` | facts about this Mac |
| `program(run)`, `programs(runs, concurrent=1)` | results of `natemu-host run-program` |
| `natemu(launch, name)` | a running VM, started only here: today's `testkit.launch.Natemu` (with a file-size limit) plus `expect(pattern, timeout)`, `lines`, `control()`, `send` |
| `run(tool, ...)` | a tool's result |
| `check(Check(...))` | reports a check |
| `metric(name, value, unit, check=None, better=None, labels={}, note='')` | records a number |

A member is added when a script needs it, by review; the inventory in revision 5 names the likely ones.

**Races.** A test that must see a race loops in `run`. Every attempt is judged and kept, a failed attempt stays failed,
and only "the race did not happen" is tried again, up to a limit that fails.

**A negative control** passes only if the check it **names** failed, every error of that check matches the stated
reason, and no run in it timed out or died of a signal: `results.control(name, inner, ends, expect=CHECK, why=REGEX)`.

`groups` runs once per case and variant in each run, in a subprocess during preparation, and is handed to the workers.
Today each shard repeats it. The assembler's output is part of it. Groups are stored compressed, one record each (slice1:
445 MB plain, about 60 MB compressed), and a worker loads only its own. They are made once per case when a variant
changes only run options: `groups` is called for all of a case's variants in one process, so what the driver caches is shared. An output
folder carries the variant in its name.

A worker reports a group's checks when the group is finished (a rerun or a doubled name can still change them until then), so a
crash loses only the group in flight.

**`groups` gives the same answer on every Mac:** it cannot read `ctx.machine`. What a Mac cannot run is `not-runnable`, decided by
the framework. So groups of one run can later be spread over several Macs and their results joined by name.

## 4. A check cannot vanish

`tests/<family>/checks.lock` lists every check name as plain text, written by the existing `lock` command from `groups`.
A lost check is then a deleted line in review.

| Situation | Result |
| --- | --- |
| locked but not reported | `missing`, fails |
| reported but not locked | `unlocked`, fails |
| reported twice | `duplicate`, fails |
| `groups` and the lock differ | `stale-lock`, fails; nothing of the case runs |
| no check at all, or a selection that matches nothing | fails |
| an exception anywhere, clean-up included | one more failing item, `(error)` |
| a worker dies | one more failing item, `(worker)`; its group in flight fails; groups not yet started run once more |
| failed, then passed on the one rerun | `flaky` (section 6) |

**Known bugs and reruns** excuse only a check that ran and failed, never a lost, unknown or doubled check, an exception
or a dead worker. Each known bug gains `message = "REGEX"`, which every line of the failure must match: today it matches
the name alone, so a new failure of the same check would be excused too.

**In the code:** the existing pytest loop is extended, not replaced. `collect.py` yields one item per locked check;
`runloop.py` packs whole groups; each check is written to `<run>/checks.jsonl` (id, outcome, seconds, attempts,
settings, reached, message) when its group finishes. The rules get tests with a fake driver, each shown to fail
first.

## 5. Settings

Today settings reach a VM by at least five paths that do not know of each other. One function, `testkit/settings.py`,
resolves them for every harness. Later wins:

| Layer | Written in |
| --- | --- |
| 1 framework defaults | the framework |
| 2 profile | `[profile.NAME]` in `tests/profiles.toml` |
| 3 suite, 4 case | `launch` in `family.toml` |
| 5 one VM | test code: `Run.sets`, or the launch given to `ctx.natemu` |
| 6 command line | `--set KEY=VALUE` |

The variant (matrix) and the placement (a hidden host feature) are fixed: no layer changes them.

**A profile** is a reviewed, named set of settings. It acts like a changed default:

```toml
[profile.promotion-eager]
why = "short programs reach promotion"
set = { "debug.translation.promotion" = true, "debug.translation.promotion_interval_us" = 2000,
        "debug.translation.promotion_warm_threshold" = 2, "debug.translation.promotion_hot_threshold" = 3,
        "debug.translation.promotion_region_threshold" = 4 }
reached = "region_blocks"                    # optional: a counter in the report that proves the VM used it
```

- `run --with promotion-eager [selection]` lays it over a run. As a variant in a matrix it comes when a test needs it. A change to
  `tests/profiles.toml` selects every family, as other shared files do.
- **A test keeps what it wrote.** If a test gives any of the profile's keys another value, that VM runs without the
  profile, as a whole, and its check says **cannot**.

**`--set`** replaces the value of the key it names and leaves all others. `--set` also takes `param.NAME`. It beats what a test wrote, and
the report marks that. It is for experiments: `--gate`, `lock` and seeding refuse `--set` and `--with`, and a run with
other settings never stands in for one without.

**What was really used.** natemu prints the settings in effect, after its own changes (a small change to natemu: today
it turns Tier-0 and promotion off without a word when a block cap is given). Each record holds those that differ from
the defaults and the layer they came from. If a requested value is not in effect, `--set` fails and a profile says
**cannot**.

The settings join the key of stored results. Today that key has none, so a run with other settings would return old
passes without starting natemu.

### Features under development

A feature is a profile with `reached`. Each check in such a run says **reached**, **not reached**, **cannot**, or
**unknown** (no statistics at all; natemu leaves out counters that are zero); only the first is evidence for the
feature. The feature's own tests fail if they do not reach it.

- **While it is off by default:** its own tests and the affected selection run with its profile; at a checkpoint, the
  gate as shipped and the checks that can reach it.
- **Before it becomes the default:** once, everything with the eager profile and everything with the settings that will
  ship.
- **Afterwards:** the gate. Short checks that reach the feature only when it triggers early get the profile in their
  matrix, chosen from the first sweep. Long tests keep the shipped settings. There is no second full run as a habit.

The change that adds a flag adds its profile and its counter. First use: measure what today's checks reach of Tier-0 and
promotion. Promotion samples every 10 ms, a small program runs for about 1 ms, and a region needs a loop or a join, so
probably few do.

## 6. Flaky and long tests

**Flaky.** A case with `rerun = "<reason>"` gets one rerun. Failed-then-passed is `flaky`: shown first in the summary
with both outputs, recorded, and not a failure of the run. Failed twice is a failure. The campaign harness follows the
same rule. Each entry has a traced cause or an experiment assigned to find it; none is a permanent state.

**Preempted by macOS.** Any check may get one rerun, with the same outcome `flaky`, if all of this holds: its **only**
problem is a missed limit on wall-clock time; the judge says so by setting `late = (start, end)`; and the framework
recorded a pause that overlaps it. A doubled or lost interrupt during a pause still fails. How a pause is recorded is
settled by an experiment first.

**Long.** Each case over 100 s says what its time buys. Waste goes first (repeated set-up, work done twice, waiting).
Duplicated coverage goes only if the same deliberate natemu faults are caught without it. Iterations whose count is the
protection stay.

## 7. Results and benchmarks

| Command | Answers |
| --- | --- |
| `compare OLD NEW` | checks lost or gained, changed verdicts; time per family on one machine |
| `bench report [CASES]` | the latest numbers, natemu beside QEMU, with commit, date and noise; `--markdown` fills the regular tables of [benchmarks](../../dev/benchmarks.md) |
| `bench compare BASE TIP` | per metric: old, new, percent, and whether that is beyond the noise |

All read the records and take `--json`. `--at REV` builds the natemu to measure from another commit.

One line of `metrics.jsonl` holds: check, metric, value, unit, better (`lower` or `higher`), labels (such as boot 1,
cold), note, commit measured, inputs, settings, run, valid. The run's record holds the machine and its conditions once.

- **One machine.** Machines are told apart by hardware UUID. A comparison of two is refused. Real x86 is a reference
  column.
- **A speed-up** needs equal machine, inputs, vCPUs, RAM and guest command line. A case names its control: `control =
  "<case>"`.
- **Noise** is the spread over at least three runs of one commit, reused for later commits, and shown with its count.
  Without it, no conclusion is drawn.
- `valid` is false after a failed check or when something else loaded the machine. Such a number is never a baseline.
- A capped or missing value says so in `note` and gets no percentage.

`kind = "bench"` claims the whole machine and turns the platform devices off, as today.

**Later, if wanted:** a page with charts and trends; gathering records from several Macs; a check's history. The records
already hold what they need.

## 8. Moving a script over

1. Its confirmed defects are fixed first, each in its own commit.
2. **Split,** under the old harness: logic becomes functions of values, names become stable. natemu-host and VMs each start
   at one place, for every script, before the first one moves; the layout test keeps it so.
3. **Swap:** the driver is added, the lock changes, `main` is deleted. The logic file's diff is deletions only.

**Proof, on one Mac.** Equal real runs are not enough: in the trial seven planted faults passed them.

- **Same requests.** Names, outcomes and program requests are the same before and after (program text, options, files,
  build, settings, deadline, repeats). A split may refine names, with a written map from old to new that `compare` reads:
  an old check fails exactly when one of its new ones does. An old case that failed only by its exit status has a named
  check that fails. For a race, real runs compare the set of requests; the number of attempts is compared on a shared
  recording.
- **Same judge.** Judge text moves unchanged, and `prove moved` shows that. A judge that must be rewritten is read by a
  reviewer against the old one, and every field it reads is damaged once (`prove damage`).
- **Every check can fail.** With an unchanged judge only the wiring around it can be wrong: every check rejects one damaged
  result, for a small sample that covers every case and variant.
- Rules checked in `groups` get a deliberately broken program list in both forms.
- **A benchmark** is not measured again just because its script moved: natemu does not change. Old and new form start the
  same command with the same settings, and read the same numbers from the same recorded output. Two short
  cases, one timed inside the guest and one timed from outside (a boot), run in both forms on one machine, to show that
  the framework itself does not disturb a measurement; more run only if one of them differs beyond the noise.

The proof runs once per script, by hand, on recorded results; no test run and no gate contains it.

**Stop and fix this page** when a check is lost, a judge must change to fit, old and new disagree, or a script needs
something only it could use.

**Done** when every script is a driver, the old harnesses are deleted, every long case says why, every flaky entry has a
cause or an experiment, and the gate passes.

## 9. Decisions

**Owner.** December 2-3: driver classes and a context; the check is the identity; smoke is named checks; no shards;
benchmark numbers keyed by machine. December 22: the quotes in section 1; every December decision reassessed; small
tests share a process only after measurement ([proposal](../../work/batched-programs.md)). **Open:** keep the Geekbench
case, which uploads every result to a public site, or drop it.
