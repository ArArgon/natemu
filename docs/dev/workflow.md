# Workflow: plans, reviews, findings

How work on natemu is planned, reviewed and recorded today. For installation, see [Set up natemu](../guide/setup.md).
The [roadmap](../roadmap.md) covers direction. See [testing](testing.md) to run tests and
[benchmarks](benchmarks.md) to read and repeat measurements. This page replaces the retired research workflow
(`docs/research/README.md`, in commit `ef308f6d`); only what still applies is kept.

## Build first

Natemu is built in runnable slices; the code and its tests are the evidence, and there is no separate research phase to
finish first.

- Start from what the design pages (`docs/design/`) and the code say. A page that disagrees with the code is wrong.
- Prototype to prove the goal first (real behaviour or target-workload performance) before writing regression tests or
  running benchmarks. Pool related fixes and run quality and performance checks once at a checkpoint rather than per
  fix.
- Plan one slice: the behaviour it supports, the cases it does not support (reported explicitly, never silently
  narrowed), the checks, and a work or time bound. Implement, verify the goal, read the failures, revise.
- At a checkpoint, keep the checks that guard it as regression tests: a new test is a case in a family under `tests/`
  ([adding a test](../../tests/README.md#adding-a-test)).
- A gap is not automatically a blocker. Classify it first: a question the existing sources answer, a local design
  choice, a real unknown (name the alternatives and what the answer would change), missing tooling, or an owner
  preference. Investigate only the dependency that is affected and carry on with independent work.
- Ask the owner only for a material choice nobody has decided yet. An earlier owner ruling stays authorization; a missing
  answer is not permission. Rulings are in [decisions](../design/decisions.md).
- Preserve state ownership, precise effects, isolation and lifetime invariants on every path a change admits.

## Plans

A multi-step change gets a plan under `superpowers/plans/` under `docs/` (and a design under `superpowers/specs/` when the
design is not obvious). A plan says what is built in which order, how each step is checked, and what is out of scope.
It is written against the current code, not against older pages. When the work is done, the plan is retired and a
current page under `design/` or `dev/` carries anything still true; open items go to `docs/work/`.

## Reviews

- Consequential designs and code are reviewed before they are built on, by an independent reviewer: a different author, on
  a different model, in a separate context. The reviewer is asked for better alternatives, not only for defects. Keep the
  author and the reviewer separate; if the reviewer writes a load-bearing change, someone else reviews it.
- Evidence behind a design or performance claim is replicated by an independent run before it is relied on.
- Only substantive defects block: a wrong claim, an invalid execution, a result nobody can reproduce. For each blocker
  state its consequence, the evidence, the smallest fix and when it counts as closed. Editorial points are fixed directly
  and disclosed; they never block.
- Judge claims against evidence, not against an earlier approval. A pending review is work status, not a defect.
- Review a coherent design choice together with the mechanisms it depends on, not one line at a time.

## Findings and experiments

A finding is recorded once, in the page that owns the subject (a design page's "Open" list, a page under `work/`, or the
commit message of the change), with:

- the claim and how it is known: **source-backed** (a specification or upstream source, cited), **observed** (a
  measurement or test, naming the framework case), **inferred** (reasoning from named evidence) or **hypothesis**;
- the setting it holds in: machine (chip), macOS, guest, vCPU count, workload. A one-machine result stays a one-machine
  result; a two-vCPU result says nothing about N vCPUs;
- for every number: the case and the machine ("bench case `guest-paper`, M2 Max"), as the rules in AGENTS.md require. A
  number from a scratch script is an experiment and is called one, with what ran and where; it becomes a figure in a
  page only once a framework case measures it.

Negative results, exclusions and contradictions are kept with the positive ones. An experiment (a profile, a prototype,
an A/B of two builds) shows its numbers where it is discussed, labelled as an experiment. A correctness failure
invalidates the timing samples of the affected run. Baseline runs and noise from earlier runs are reused
([benchmarks](benchmarks.md), [baselines](u-baselines.md)).

When an error or a lesson changes how we work, write the record as [the retrospectives guidance](retrospectives/README.md)
says and put the actionable rule in the page that governs the practice (this page, [testing](testing.md), AGENTS.md).

## Where pages go

`docs/README.md` lists every page. `guide/` is for running natemu, `design/` for how it works now, `dev/` for how we
build, test and measure (this page, testing, benchmarks, the interpreter and sampler contracts), `work/` for open work,
`roadmap.md` for direction, `retired.md` for pages that left the repository (recoverable with `git show <commit>:<path>`,
the commit its line names). `design/` has one current-state page per subsystem, and `design/decisions.md` quotes owner
rulings verbatim with their date and attribution. Any change that alters a subsystem's mechanism, invariants, layout, or
settings updates its `design/` page in the same change (and updates [benchmarks](benchmarks.md) when a benchmark moves
beyond noise). A page lives in one place; other pages link to it. Old research pages are retired, not kept: natemu's code
is the evidence. Do not read history for retired pages unless a task names it or a reference leads there.

## What the migration of the tests taught about references

When a case needs an answer from outside natemu (from the migration of every test to the framework, November 2026):

- **QEMU 7.2 user mode** (the pinned corpus reference) departs from the Intel SDM for some two-NaN choices (the i8b
  cases and `i8-forms-044`); those answers come from real x86 or from the offline model in `tools/models/afp_fp`. It
  lacks SHA and XSAVEC, and mishandles the 32-bit forms of ADCX and ADOX.
- **The AMD box (Ryzen 7 8845HS) is not a reference for two-NaN choices**, nor for x87 transcendentals (FSIN, FCOS,
  FPTAN differ from QEMU in the last bits; no reference is exact). It honours a 66 prefix on near branches, which Intel
  ignores.
- **Reciprocal approximations** (RCPPS, RSQRTPS, RCPSS, RSQRTSS): the SDM bounds only the relative error, and each
  processor has its own table. The 60 programs using them are judged by the SDM's rules (`judge = "approx"`,
  `tools/models/afp_fp/approx.py`), not by locked bits.
- **Rosetta is not a reference**: it leaves RFLAGS.AF clear where x86 sets it and lacks SHA, ADX and XSAVEC. Fine for a
  quick experiment, never for an answer.
- **Rosetta may refuse the QEMU binary under load** (exit 126 in amd64 containers); a refusal is never a result, and
  `ref.py` reruns it in a fresh container.
- **QEMU system mode** is pinned: the framework builds 11.1.2 from its release tarball, because Homebrew's version
  differs between machines.
- **Load-sensitive checks** (watchdog stops, interrupt-window cases, timerfd cases) can fail while other VMs load the
  machine. Say so in the case's `needs` (`why`); open instances are in [test-migration findings](../work/test-migration-findings.md).
