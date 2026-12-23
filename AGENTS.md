# Build-first executor guidance

Read [the documentation map](docs/README.md) first, then the [design page](docs/design/) of the subsystem you work on and
[the owner's decisions](docs/design/decisions.md). [The workflow](docs/dev/workflow.md) says how work is planned,
reviewed and recorded; open work is under [docs/work/](docs/work/). natemu's code is the evidence: a page that disagrees
with it is wrong.

Use independent subagents for consequential design/code reviews and evidence
replication; keep authors and reviewers separate. Fix editorial errors directly;
only substantive correctness, execution or reproduction defects block acceptance.

Do not read or search git history for archived Track01 material unless the task
names it; a page [docs/retired.md](docs/retired.md) lists may be read with `git show` when a reference leads there.
Before creating or revising error or learning records, read
[the error documentation guidance](docs/dev/retrospectives/README.md).

## Principles

The owner's principles for every agent (December 12, 2026). Claude Code hooks re-inject this section on every turn
and after compaction (`.claude/settings.json`); it ends at the next heading.

1. **Know before you act.** Read the rules (this file, `docs/`) and the state file for the step you are about to take.
   Check what already exists: runs, analyses, expected failures. Use the framework; a one-off script needs a stated reason.
2. **Follow the spirit, not the words.** A suggestion is a direction. A "why?" gets an honest answer about your
   reasoning, then a check of whether that reasoning was sound.
3. **When corrected, stop and find the cause.** Pause the affected work and spend a few minutes finding what went wrong
   in how you worked. If the cause is clear, say it in one line, fix it and continue. If it is unclear, changes the
   direction, or is the second correction on the same thing, check with the owner.
4. **Ask about intent; decide logistics.** If the goal or what counts as done is unclear, ask briefly (a question
   pop-up). Order, reruns and machines are yours to decide.
5. **Prove the goal first, harden once.** Build a prototype or run an experiment before plans, tests or polish. Attack
   the riskiest unknown first. Iterate until the end-to-end target is met against the baseline, then harden once. Keep
   it simple and lean, with no rigid rules.
6. **Evidence over agreement.** Check facts before claiming them, and say how you know. Change a conclusion when the
   evidence changes, not when the owner's tone does.
7. **Most progress per cost.** The owner's attention costs the most, then wall time, then machines and tokens. Spend
   the cheaper to save the dearer: more machines for faster turnaround, a stronger model for a hard problem. Never buy
   the same answer twice, and stop once the question is decided.
8. **Spare the owner's attention.** Report progress before being asked. Start with the answer, in plain words and short
   sentences, with no internal labels or references the owner would have to look up.

An agent that drives a goal through other agents follows [orchestration](docs/dev/orchestration.md).

## Lean

Keep the repository lean: delete rather than migrate, and add no machinery or files unless they replace more than they
add (owner, December 2, 2026).

## Settings

natemu and natemu-host read no environment variables for settings: every setting is a key in a TOML launch file
(`--config`), a one-off is `--set KEY=VALUE`, and debug settings are keys `debug.<group>.<key>`, hidden from `--help`
and listed by `natemu --help-debug` ([configuration](docs/guide/configuration.md); owner, December 2, 2026).

## Testing

Run tests only through `tools/natemu-test`; read [the testing page](docs/dev/testing.md) first. `tools/natemu-test run`
runs what your change concerns, `--tier smoke` one small case of everything, `--gate` everything. The gate is needed
before a change that can alter what natemu does merges into `main` or an integration branch. A change only to tests
and the test framework instead re-runs every test it adds, changes or can weaken, each new check shown to fail when it
should; docs-only changes and pushes of work branches need none, and the user may explicitly bypass either.
[When the gate is needed](docs/dev/testing.md#when-the-gate-is-needed) and [how much to run](docs/dev/testing.md#how-much-to-run)
give the details: prototype to prove the goal first, iterate on narrow runs, and pool heavy runs (gate, stress,
benchmarks) into checkpoints rather than running them per fix. Large runs
are split across Macs ([machines and resources](docs/dev/testing.md#machines-and-resources)), and a test's time goes into
what it checks ([efficient tests](docs/dev/testing.md#efficient-tests)). Do not start VMs outside the
framework's queue, and do not read test inputs from outside the framework's cache: it builds or downloads them into its cache.
Older pages that run `tools/run_suite.py`, or a test script under `tools/` or `tests/` by hand, are historical records;
those commands no longer run.

A new test is a case in a family under `tests/`, not a new script: [tests/README.md](tests/README.md#adding-a-test) has
the steps, and how to move a test from an older branch. Nearly every test is a driver, a class that `family.toml` names
([A test driver](docs/dev/testing.md#a-test-driver)); its code lives in the family's folder or `tests/lib`. A case
declares natemu's launch in its `family.toml` (`[suite.launch]`, `[suite.cases.<n>.launch]`); the driver starts natemu
through `ctx` and sets only run-time values ([A case's launch](docs/dev/testing.md#a-cases-launch)). What a test needs
from outside is named in `uses`. Every check a driver makes is listed in the family's `checks.lock`: after adding,
renaming or removing one, run `tools/natemu-test lock tests/<family>` and commit the lock, whose deleted lines are lost
checks. Shared plumbing lives in `testkit/`; `tests/lib` keeps only shared test logic.
`testkit/tests/test_layout.py` checks these rules and that no file outside `docs/` names the retired input folder.

### Every test is self-contained

A new Mac with a fresh clone, the prerequisites the [README](README.md) lists and `tools/natemu-test` must
be able to run every test and benchmark: the framework builds or downloads each input from what the repository declares
(a recipe in the repo, a fixed upstream source), into its own cache. Nothing may depend on what happens to be on one
machine: no file in a home folder, scratchpad, `/tmp` or another checkout, no image or disk prepared by hand, no
container image left on a build box, no tool installed outside the declared prerequisites (a tool a test needs is
declared so the framework checks it before the run, not discovered by a failure). The same holds for numbers: one
that goes into a doc, a commit message or a decision comes from a case the framework runs, so anyone can repeat it from
the repo, and says which case and machine ("bench case `guest-paper`, M2 Max", not a run folder's id). A one-off
script is fine while exploring; a number from it is an experiment and is called one, with what ran and where.
Done when deleting every machine's caches and scratch folders loses nothing but time.
Machine addresses, host names, user names and credentials never go into git: they stay in machine-local config
(testkit's `config.toml`, `~/.ssh/config`) or a goal's untracked state file.

### Benchmark numbers

[docs/dev/benchmarks.md](docs/dev/benchmarks.md) shows each benchmark's latest numbers, not their history, and it stays current:
a change that adds a benchmark, or moves one by more than its noise, updates the page in the same change, replacing the
numbers it moved rather than adding a row or a section. Its numbers come from the framework's bench cases, and each
table says which: the case, the machine, the natemu commit and the date.

The method is an experiment's. A number is compared only with numbers from the same machine: no table or ratio mixes
machines, because timings depend on the machine. (A gate may run as a mosaic, its families on different machines at one
commit, since pass and fail do not; a benchmark never may.) QEMU, on the same Mac as natemu, and the real-x86 reference
are the control group, measured under natemu's conditions (nothing else running, the same inputs and options); a control
older than natemu's numbers says when it was measured. The page's numbers come from the machine that holds the control
group (today the M4). A change's effect is its runs against the baseline's on one machine, a difference counted only
beyond the case's noise (the spread of its repeated runs on that machine). Run as little as the decision needs:
- **Reuse what exists.** Any run of the baseline on that machine with the same cases, inputs and options counts; do not
  measure it again. A case's noise, once known on a machine, is reused too.
- **One run of the change**, and another only when its difference is within about twice the noise.
- **Only the cases the change can move**; the full set once per change set.
- **Fail fast.** Build both sides and run one short case before a long run; stop at the first difference far beyond
  the noise and find its cause first.

A comparison with the page's numbers does not measure a change (they may come from another machine or another day). The
A/B and what caused the difference go in the commit message, or in the plan or findings page of the work; an A/B on
another machine is evidence there, never the page's numbers. The page may say in a sentence what moved a number, without
the old value. An experiment (a profile, a prototype, an A/B of two builds, a case run with other options) may show its
numbers where it is discussed, labelled as an experiment; they become the page's numbers once a bench case measures
them.

## README

`README.md` is for a newcomer who wants to run natemu: plain prose, what to do and what they will see, hardware named by chip
(M1, M2, M4) and any unavoidable term explained in a few words. Mechanism, exact deviation lists, measurement history and tool
internals go on a page under `docs/`, linked from the README. Done when someone who has never seen the codebase understands
every README sentence.

## Docs

[docs/README.md](docs/README.md) lists every page: `guide/` for running natemu, `design/` for how it works now (one
current-state page per subsystem; [design/decisions.md](docs/design/decisions.md) quotes owner rulings verbatim with
date and attribution), `dev/` for how we build, test and measure, `work/` for work in flight only,
[roadmap.md](docs/roadmap.md) for direction, and [retired.md](docs/retired.md) for deleted pages, recoverable with
`git show <commit>:<path>`; a mention of a retired path stays valid while retired.md lists it. Any change that alters a
subsystem's mechanism, invariants, layout, or settings updates its current-state `docs/design/<subsystem>.md` page (and
any affected guide page) in the same change, just as benchmark changes update [docs/dev/benchmarks.md](docs/dev/benchmarks.md).
natemu's code is the evidence: old research pages are retired, not kept.

## The FEX fork

`third_party/FEX` is natemu's own fork, never contributed upstream. Its `CLAUDE.md` line "AI must not be used to
generate code for contributions to this project" is upstream FEX's policy for contributions to FEX; it does not apply to
changes in natemu's fork (owner, November 23, 2026). Agents may change the fork as any other part of natemu, with the
same review and test rules. The next fork commit with a real FEX change also replaces that line in the fork's
`CLAUDE.md` with a pointer to this section (owner: "you can even overwrite the CLAUDE.md"), so the fork is rebuilt once.
