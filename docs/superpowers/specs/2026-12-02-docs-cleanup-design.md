# Docs clean-up: retire what is obsolete, one structure for what is current

Status: approved by the owner, December 2, 2026. Usability milestone (MU), December 2, 2026.

## Why

`docs/` has 199 pages (about 111k lines). A newcomer, the owner or an agent who wants to know how something works today
has to find it among plans for finished work, superseded designs and findings whose conclusions moved elsewhere. The entry
points are the worst of it: `README.md` still says installer ISOs are untested and the firmware forgets its settings (both
closed by M3), and `AGENTS.md` sends every agent first to INV-03-01's "build-first" direction of October 25, a 6,774-line
page. MU is about natemu being usable by someone other than its authors; the docs are the first thing they meet.

## Goals

- Every current fact has one home, reachable from `docs/README.md` in at most two links.
- Obsolete pages leave the tree, so searches stop finding them; each stays recoverable from git.
- `README.md` and `AGENTS.md` are correct and short, and route to the new structure.
- References from code (comments, `family.toml`, scripts) keep resolving.

## Non-goals

- Rewriting code comments beyond their doc references.
- New documentation of features not yet documented anywhere (that is onboarding work, later in MU).
- Changing how work is reviewed or tested (AGENTS.md's rules stay; only its routing changes).

## Anti-goals (a failure even if the tree looks tidy)

- A fact that was only in a retired page and is now nowhere: a current design page must absorb what is still true before
  its sources go.
- Broken references: a path in code or docs that points at nothing.
- A new top-level folder of "misc" or "notes" that recreates the mess.

## Approaches considered

1. **Move obsolete pages into `docs/archive/`.** Links keep working by a mechanical path rewrite, but the pages stay in
   the tree and in every search, which is half of today's problem.
2. **Delete obsolete pages, with an index of what was retired (chosen, owner December 2).** `docs/retired.md` lists each
   deleted page: its old path, one line on what it was, and the last commit that holds it
   (`git show <commit>:<path>`). References to a deleted page are rewritten to its current home when it has one, otherwise
   to its index entry. Precedent: Track01's material was retired the same way.
3. **Leave pages where they are and add an index on top.** Cheapest, but nothing leaves the tree.

## The structure

```
docs/
  README.md        the map: every page, one line each, grouped as below
  guide/           using natemu: what a user runs and sees
  design/          how natemu works now, one page per subsystem
  dev/             working on natemu: testing, benchmarks, how work is planned and reviewed, retrospectives
  work/            plans and findings of work in flight only; each leaves when its work lands
  roadmap.md
  retired.md       the index of deleted pages
  superpowers/     this skill's specs and plans (finished ones are retired like any other page)
```

- **guide/**: `configuration.md`, `viewer.md`, `control-api.md`, the user part of `floating-point.md`, booting through
  UEFI and installers (from `ovmf-installers.md`), performance and mitigations. The README links here for detail.
- **design/**: an overview, then one page per subsystem: translation (FEX, fexc, the code store), memory (shadow paging,
  page currency, mapped device memory), interrupts and SMP, the interpreter, devices (PCI, virtio, display, PS/2, disks
  and qcow2), boot (direct Linux, UEFI, firmware), floating point internals, plus `decisions.md`: the owner's standing
  rulings and the accepted deviations from x86 that today live in INV-03-01's decision inventory and CPU profile, and
  in plans. Each page states what is true now and links the code; history goes only as far as a decision needs its
  reason.
- **dev/**: `testing.md`, `benchmarks.md`, a short workflow page (how a plan, a review and a findings record are
  done: what still applies from `docs/research/README.md` and the templates), `retrospectives/`.
- **work/**: what `docs/restructure/` is used for today, limited to work not yet landed.

`docs/research/` (tracks, investigations, notes, reviews) and `docs/restructure/` end empty: their live content moves into
`design/`, `dev/` or `work/`, the rest is retired.

## What counts as obsolete

A page is retired when one of these holds, after anything still true in it has been absorbed by a current page:

- a plan or contract whose work has landed or been dropped;
- a design superseded by a later one or by the code;
- findings, checkpoints or experiment records whose conclusions are recorded in a current page or in `decisions.md`;
- a commit map, migration log or rehearsal record of a finished migration.

A page whose work is still open stays, moved to `work/`. When unsure whether a page is still used, it stays and the
uncertainty is listed for the owner.

## References

- *Amended December 2, 2026 by the author under the owner's direction ("clean up the mess, best practice"), after the
  plan's review. Reason: rewriting every reference to a retired page would re-key locks, the bench image and natemu
  builds about ten times, once per subsystem commit.* References to **retired** pages are not rewritten: an old
  `docs/` path stays valid while `docs/retired.md` lists it. References to **moved** pages are rewritten (in the change
  that moves them; those in `crates/` and in keyed input folders together in one later commit). References whose fact
  matters to the reader (expected failures, known bugs, deviations) are deliberately pointed at the design page that
  absorbed the fact, in one commit for every file outside `docs/`, after the design pages exist, followed by
  `tools/natemu-test check-lock` for every family and the affected tier.
- A check (a unit test in the `unit` family, run by `tools/natemu-test`) fails when a repository file mentions a
  `docs/...` path that neither exists nor is listed in `retired.md` (or the plan's map of moved pages and of paths that
  exist elsewhere), so references stay valid afterwards.
- Auto-memory notes that cite moved pages are updated by the agent doing the work (they are outside the repository).

## Entry points

- `README.md`: corrected for M3 (installers, persistent UEFI variables), kept to what a newcomer runs and sees, linking
  `docs/guide/` for detail. Follows AGENTS.md's README rules.
- `AGENTS.md`: routing replaced: read `docs/README.md`, the subsystem's `design/` page, `design/decisions.md`, and
  `dev/testing.md` before testing. Its rules (testing, self-contained tests, benchmark numbers, README, the FEX fork) stay
  word for word apart from changed paths.

## Order

1. The structure, `docs/README.md`, `retired.md` and the reference check.
2. Subsystem by subsystem: write the `design/` page from the current code and the pages it supersedes, then retire those
   pages and rewrite their references. Each subsystem is one commit.
3. `guide/` and `dev/` moves, then `README.md` and `AGENTS.md`.

Each step leaves the tree consistent (the reference check passes), so the work can stop after any subsystem.

## Left to the builder

- Which page goes to which subsystem, and the classification of each page (with the uncertain ones listed for the owner).
- The design pages' wording and internal layout.
- How the reference check is implemented, within the test framework's rules.

## Settled after the builder check

Calls made by the design's author (marked so the owner can check them), and answers already in the conversation:

- **Which commit `retired.md` names:** *(amended December 2)* one base commit for every entry: `ef308f6d`, the commit
  on `main` this work started from; a page edited on `main` after that is listed with the merge-base at landing
  instead. AGENTS.md's rule against reading git history for archived material gets an exception: a page `retired.md`
  lists may be read with `git show` when a reference leads there. *(call)*
- **Branches still in flight:** the work lands in small steps (each subsystem commit is consistent on its own), so other
  branches rebase over little at a time. A branch that later edits a retired page resolves the conflict by putting its
  change into the page that absorbed it. Unlanded doc work the owner names (for example the perf findings on
  `docs-perf-findings`) is folded in when it lands. *(call)*
- **Review:** each subsystem commit gets an independent reviewer who checks, page by page, that what is still true in
  every retired page is in a current page, and that no reference loses its meaning. The pages left in place because their
  status is uncertain are listed in the work's pull request and in chat for the owner. *(owner, December 2: the
  reviewer checks, the owner sees the list afterwards)*
- **"Two links" and "one home"** are review criteria; only dangling paths are checked by a test. *(call)*
- **The reference check** scans tracked files outside `third_party/`, `target/` and `scratch/`; it strips `#anchors`,
  accepts directory paths that exist, skips `docs/retired.md`, and accepts a missing path that `retired.md` or the
  plan's committed map lists. It is a new test, so per `docs/testing.md` it is shown to fail on a planted dangling path
  and re-run; a docs-only change otherwise needs no gate. *(call, amended December 2)*
- **Rewriting references:** *(amended December 2)* see "References" above: retired-page references stay as they are;
  moved-page references and reason references are rewritten. *(call)*
- **`decisions.md`:** owner rulings are quoted with their date and attribution, not reworded (AGENTS.md's style for the
  FEX ruling). Research templates move to `dev/`, the ARM64 execution ABI spec to `design/`; the question backlog's open
  items go to `work/` and the rest is retired. *(call)*
- **`superpowers/`:** this design and its plan are retired once the work lands. `docs/retrospectives/` keeps its README
  under `dev/`, and AGENTS.md's link follows. *(call)*
- **Overlap with the test-framework clean-up:** the docs moves of `testing.md` land first; the test work edits
  `docs/dev/testing.md` afterwards. *(call)*
- **"Short":** only `README.md` shrinks; AGENTS.md changes its routing section and paths only. README claims are
  taken from current docs and framework cases; no new runs are made for them. *(call)*
- **`roadmap.md`** stays where it is; only its links change. *(call)*
