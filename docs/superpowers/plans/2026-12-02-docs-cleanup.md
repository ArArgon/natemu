# Docs Clean-up Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Reorganise `docs/` into `guide/ design/ dev/ work/ roadmap.md retired.md`, retire every obsolete page after a
current page absorbs what is still true, delete `experiments/`, and keep every `docs/` path in the repository valid,
checked by one small unit test.

**Architecture:** Lean (owner, December 2: "I'd still want the repo to be lean"): delete rather than keep, no machinery
that adds more than it replaces. References to retired pages are left alone; an old path stays valid while
`docs/retired.md` lists it. A task that moves a page rewrites its references in the same commit with `git grep` + `sed`
(code references checked by hand). The reason re-points (expected failures, known bugs, deviations) are done by hand in
one commit from a list in Task 14. The only permanent additions are `docs/retired.md`, `docs/README.md`, the new pages,
and one unit test, `tools/test_docs_paths.py`.

**Tech Stack:** Markdown, git, `sed`, Python 3 standard library for the test, testkit (`tools/natemu-test`, the `unit`
family's pytest suite).

**Spec:** `docs/superpowers/specs/2026-12-02-docs-cleanup-design.md` ("References" and the settled calls as amended
December 2).

## Global Constraints

- Structure, exactly: `docs/README.md` (the map: every page, one line each), `guide/`, `design/`, `dev/`, `work/`,
  `roadmap.md`, `retired.md`, `superpowers/`. No other new top-level folder ("A new top-level folder of 'misc' or 'notes'
  that recreates the mess" is an anti-goal). No new tool, map or config file.
- A page is retired only "after anything still true in it has been absorbed by a current page". "When unsure whether a
  page is still used, it stays and the uncertainty is listed for the owner": uncertain pages move to `work/`, flagged.
- Every new `design/` page is as short as a newcomer needs: what is true now, plus links to code. Target: well under the
  length of the pages it replaces (state both line counts in the commit summary).
- `retired.md` names one base commit for every entry, `ef308f6d` (`git show ef308f6d:<path>`); a page edited on `main`
  after it is listed with the merge-base at landing (Task 17).
- References: to a retired page, not rewritten; to a moved page, rewritten in the moving commit (except in `crates/` and
  keyed folders, done in Task 14); reason references re-pointed by hand in Task 14 only, then
  `tools/natemu-test check-lock` for every family and the affected tier.
- Keyed folders and lock sources (`tools/reference/**`, `tools/raw_root.py`, `tools/models/cpu_profile.json`,
  `tools/bench/image/**`, `tools/correctness/recipes/**`, `tools/correctness/x86st-skip.txt`, `crates/**`) are touched only
  for a moved-page reference, in Task 1 (`crates/cli`) or Task 14, each listed under "Forced touches".
- The check: one unit test; tracked files outside `third_party/`, `target/`, `scratch/`; strips anchors; accepts existing
  files and directories; skips `docs/retired.md`; accepts a path `retired.md` lists (or a directory holding one) and the
  test's own short constants. Shown to fail on a planted dangling path. Docs-only changes otherwise need no gate.
- "Two links" and "one home" are review criteria. `decisions.md`: "owner rulings are quoted with their date and
  attribution, not reworded".
- The ARM64 execution ABI spec → `design/`; the question backlog's open items → `work/`, the rest retired;
  `docs/retrospectives/` → `dev/retrospectives/`; research templates are retired (no current procedure uses them; the
  INV workflow is retired with them). Live contract pages move whole to `dev/`.
- `AGENTS.md`: only routing and paths change; rules word for word. Only `README.md` shrinks; claims from current docs and
  framework cases, no new runs. `roadmap.md` stays; only its links change.
- Ordering with the parallel test-framework clean-up (`docs/superpowers/plans/2026-12-02-test-framework-cleanup.md`): Task 1
  lands first; that plan then edits `docs/dev/testing.md`, `docs/guide/configuration.md` and `crates/cli/src/main.rs`'s
  help text. This plan never edits their content.
- AGENTS.md testing rules: tests only through `tools/natemu-test`; no VMs outside it; no inputs from `natemu-raw`. No git
  history reading for Track01 material; `git show` of a path `retired.md` lists is allowed.
- Working files (ledgers, review briefs) live in the git-ignored SDD workspace `.superpowers/sdd/docs-cleanup/`; commit
  bodies carry a short summary only. Reviews: independent subagents on a different model; only substantive defects block.

## Review Focus

1. **A file that reads a doc at run time** (`include_str!` in `crates/cli/src/config/tests.rs`; `tests/lib/test_fp_deviations.py`,
   which splits on `## Fast mode on a Mac without FEAT_AFP`; `tests/io/run_io5.py`'s `F=` read from `boot-handoff.md`,
   run by `tests/bench`): Tasks 1, 9, 10 run each.
2. **A moved page's own relative links** (`](roadmap.md)` must become `](../roadmap.md)` one folder down): every moving
   task greps the moved file for `](` and fixes them; the unit test catches any left (they resolve under `docs/`).
3. **A reason note and a test that asserts on its text** (`testkit/tests/test_campaign_harness.py` lines 1080, 1321,
   1381, 1559, `test_campaign_ltp.py:17`, `test_campaign_stress.py:237`): Task 14 changes both together and runs
   `tools/natemu-test -m pytest testkit/tests -q`.
4. **Text that only looks like a docs path** (QEMU's `.rst` paths, URLs, `third_party/FEX/docs/…`, globs like
   `docs/restructure/correctness-*.md`, the `docs/x.md` fixtures): the test's self-checks in Task 2.
5. **A typo of a retired path** (accepted only if `retired.md` lists exactly that path): Task 2 self-check.

## Forced touches (keyed folders, lock sources, `crates/`)

| Where | Reference | Task | Consequence |
| --- | --- | --- | --- |
| `crates/cli/src/config/tests.rs:1515`, `main.rs`, `config.rs`, `nvram.rs` | `docs/configuration.md` (moved) | 1 | natemu rebuild; Rust units in the affected tier |
| other `crates/**` comments | moved pages (`control-api.md`, `viewer.md`, `el0-sampler-plan.md`, `interp-cases.md`, `real-code-suites.md`, `frame-keyed-plan.md`, `shadow-fault-cost.md`, `floating-point.md`) | 14 | one natemu/runtime rebuild |
| `tools/bench/image/scripts/build.sh:95`, `scripts/init:8`, `src/coldtrip.c:1`, `src/sampler_check.c:1` | `el0-sampler-plan.md` (moved) | 14 | bench image rebuild; stored baselines on the old image stop counting for reuse. Alternative: leave them (test constant `KEEP_OLD`) |
| `tools/correctness/recipes/i386/progs/x87ext.c:2` | `docs/floating-point.md` (moved/split) | 14 | `i386` recipe rebuild, re-lock if `check-lock` reports it. Alternative: `KEEP_OLD` |
| `tools/reference/crosscheck.py:15` | `docs/testing.md` (moved) | 14 | possible programs re-lock (`NATEMU_X86_HOST`). Alternative: `KEEP_OLD` |
| `tools/models/cpu_profile.json:13` | `experiments/track03/kernel-census/…` (deleted) | none | not touched: `retired.md` lists `experiments/`, so `git show ef308f6d:<path>` still reaches it |

Until Task 14, each deferred mention is in the test's `KEEP_OLD` constant; Task 14 removes the entries it rewrites.
Before each listed task: `git grep -nE '<old paths>' -- crates tools/reference tools/bench/image tools/correctness tools/models`
to confirm the list; a new hit joins the table before it is touched.

---

## Task 1: Move `testing.md`, `benchmarks.md`, `configuration.md` (by hand, first)

**Files:** `git mv docs/testing.md docs/dev/testing.md`, `git mv docs/benchmarks.md docs/dev/benchmarks.md`,
`git mv docs/configuration.md docs/guide/configuration.md`; modify every reference outside the keyed folders
(`git grep -lE 'docs/(testing|benchmarks|configuration)\.md'`, about 47 files outside `docs/`, plus relative links inside
`docs/`, `tests/README.md`, `AGENTS.md` paths only), and in `crates/cli` (forced touch). Leave
`tools/reference/crosscheck.py:15` for Task 14 (`tools/docs_map.toml` will list it as deferred).

**Interfaces:** Produces the three new paths; the parallel plan may edit those pages after this commit lands.

- [ ] **Step 1:** `git mv` the three pages; fix their own relative links (`](roadmap.md)` → `](../roadmap.md)`, etc.).
- [ ] **Step 2:** rewrite inbound references by hand (sed per path), including `include_str!("../../../../docs/guide/configuration.md")`
  and the `main.rs` help text `See docs/guide/configuration.md.`.
- [ ] **Step 3:** `git grep -nE 'docs/(testing|benchmarks|configuration)\.md' -- ':!docs/superpowers' ':!docs/restructure' ':!docs/research'`
  → only `tools/reference/crosscheck.py:15`. (Mentions inside pages that will be retired are left; the check in Task 2
  accepts them through the `[moved]` rows.)
- [ ] **Step 4:** `tools/natemu-test run` (affected tier: `crates/cli` changed). Expected PASS, including the config test
  that `include_str!`s the page.
- [ ] **Step 5:** Commit `docs: testing.md and benchmarks.md to dev/, configuration.md to guide/ (paths only)`; the body says
  the parallel plan may now edit them and names the deferred `crosscheck.py` line.


*Revision note (December 2, after the owner's "lean" direction):* Task 1's text above predates this revision. Its two
mentions of the dropped map are carried out as follows: the "deferred" `crosscheck.py` line is an entry of the test's
`KEEP_OLD` constant (Task 2), and the moved-path mentions left inside to-be-retired pages are rewritten with `sed` in
Task 2.

## Task 2: `retired.md`, `docs/README.md`, the dangling-path test

**Files:** Create `docs/retired.md`, `docs/README.md`, `tools/test_docs_paths.py`. Delete (retire)
`docs/superpowers/plans/2026-09-02-research-reset.md`, `docs/superpowers/specs/2026-09-02-research-reset-design.md`.
Modify the pages under `docs/research/` and `docs/restructure/` that still mention `docs/(testing|benchmarks|configuration).md`
(sed to the new paths).

**Interfaces (used by every later task):**
- `retired.md` layout:

```markdown
# Retired pages

Pages and folders that left the repository. Each is in commit `ef308f6d` unless its line names another:
`git show ef308f6d:<path>`. A mention of an old path elsewhere in the repository stays valid while it is listed here.

## Superpowers
- `docs/superpowers/plans/2026-09-02-research-reset.md`: research reset plan of September 2, 2026; done.
```

  One `## <Subsystem>` heading per task; one line per page: backticked old path, what it was, "Absorbed by
  [page](page#section)." when a page took its content. The test reads the backticked `docs/…` (and `experiments/`) paths
  at the start of each line.
- `tools/test_docs_paths.py` (the `unit` family runs every `tools/test_*.py` in every tier, so every
  `tools/natemu-test run` includes it): a scanner of `git ls-files` with these rules — a bare `docs/[A-Za-z0-9_./#-]+`
  when the preceding character is not `[A-Za-z0-9_./-]` (repo-root relative); `(\.\./)+docs/…` anywhere (relative to the
  file's folder); in `.md` files, `](target)` links resolving under `docs/`; strip `#anchor`, `:NNN` and trailing
  `.,;:)`; skip matches followed by `* < { ?` and targets ending `.rst`; skip `third_party/`, `target/`, `scratch/`,
  `docs/retired.md`. Four short constants:

```python
ELSEWHERE = {    # paths that are not pages of this tree
    'docs/restructure/pcid-design.md': 'branch pcid-design-2',
    'docs/restructure/lazy-exceptions.md': 'branch lazy-exc',
    'docs/restructure/measurement-ground-truth.md': 'branch exp-ground-truth',
    'docs/restructure/speedometer-critical-path.md': 'branch exp-spd-critical',
    'docs/restructure/syscall-inline.md': 'an unlanded branch',
    'docs/research/32-bit-execution-cost.md': 'Track01 archive',
    'docs/x.md': 'testkit/tests fixture text',
}
IN_FLIGHT = (    # specs and plans of work in flight; they name pages that do not exist yet
    'docs/superpowers/specs/2026-12-02-docs-cleanup-design.md', 'docs/superpowers/plans/2026-12-02-docs-cleanup.md',
    'docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md',
    'docs/superpowers/plans/2026-12-02-test-framework-cleanup.md',
)
KEEP_OLD = {     # file -> old paths left until Task 14 (or for good, by the owner's choice)
    'tools/reference/crosscheck.py': ('docs/testing.md',),
}
```

  Tests: `test_no_dangling_docs_paths` (the repository: every match exists, is listed in `retired.md` or under a listed
  folder, is in `ELSEWHERE`, or is in `KEEP_OLD` for its file; `IN_FLIGHT` files skipped; message lists
  `file:line: text`), `test_in_flight_files_exist` (each `IN_FLIGHT` path exists, so the list cannot rot),
  `test_scanner_rules` (on inline strings: `https://h/docs/a.md`, `third_party/FEX/docs/z.md`, `docs/specs/p.rst`,
  `docs/restructure/correctness-*.md` give no match; `"$here/../docs/a.md"` in `tools/s.sh` resolves to `docs/a.md`;
  `(docs/a.md:149, finding 1)` gives `docs/a.md`; a retired-listed `docs/old.md` is accepted, `docs/olld.md` is not).

- [ ] **Step 1:** Write `retired.md` (header, the two research-reset lines), `docs/README.md` (sections Guide, Design,
  Development, Work in flight, Roadmap, Retired pages, Superpowers; existing pages, one line each; `research/` and
  `restructure/` one line each "being absorbed, see the clean-up plan"); `git rm` the two research-reset files.
- [ ] **Step 2:** `git grep -lE 'docs/(testing|benchmarks|configuration)\.md' -- docs/research docs/restructure | xargs sed -i '' -E 's#docs/testing\.md#docs/dev/testing.md#g; s#docs/benchmarks\.md#docs/dev/benchmarks.md#g; s#docs/configuration\.md#docs/guide/configuration.md#g'`
  and fix their relative links the same way (`../testing.md` → `../dev/testing.md`, etc.).
- [ ] **Step 3:** Write `tools/test_docs_paths.py`.
- [ ] **Step 4:** `tools/natemu-test run tests/unit -k test_docs_paths` → PASS. A failure that is not a typo, branch page or
  fixture is fixed at its reference.
- [ ] **Step 5: Show it fails.** Append `planted: docs/planted-dangling.md` to `docs/roadmap.md`; the same command → FAIL
  listing `docs/roadmap.md:<n>: docs/planted-dangling.md`; `git checkout -- docs/roadmap.md`; re-run → PASS. Both last
  lines go in the commit message.
- [ ] **Step 6:** `tools/natemu-test run` (test-only change). Expected PASS. No gate.
- [ ] **Step 7:** Independent review of the test against Review Focus 4 and 5.
- [ ] **Step 8:** Commit `docs: retired.md, the docs/README.md map, the dangling docs-path test (tools/test_docs_paths.py)`.

---

## Shared procedure for the subsystem tasks (3 to 13)

Sources of a task: the appendix rows of its bucket, except "move work/" rows (moved by Task 11 after their bucket's task
absorbed what it needs) and the pages Task 13 owns. A task may add to an earlier design page; it says so in its summary.

- [ ] **S1 Ledgers.** One extraction subagent per source page or per ~100 KB (long INV pages split by `##` sections),
  writing to `.superpowers/sdd/docs-cleanup/ledgers/<task>/<page>.md`: rows `kind | statement | source line | proposed
  home`, kind `fact` (checked against the code it names), `ruling` (verbatim, dated, attributed), `open`, `parked`,
  `history`.
- [ ] **S2 Code.** Read the code the page links; where a `fact` and the code disagree, the code wins.
- [ ] **S3 Write** the page from ledgers and code: what is true now plus code links, history only where a decision needs
  its reason. Every `fact`/`open`/`parked` row lands in a current page (`design/`, `work/`, `decisions.md#parked-work`)
  or is marked `history`; every `ruling` goes to `decisions.md` verbatim. Short: well under the replaced pages' length.
  Add a paragraph to `design/overview.md`. Give each fact Task 14 will point at a stable heading.
- [ ] **S4 Retire and move.** `git rm` the retired sources; one line each in `retired.md` under `## <Subsystem>`. For
  each moved page: `git mv`; `git grep -l '<old path>'` and `sed` every mention outside `crates/` and the keyed folders;
  fix the moved file's own relative links; mentions in `crates/` and keyed folders go into `KEEP_OLD` for Task 14; read
  each `code` (non-comment, non-Markdown) hit by hand before changing it. Add new pages to `docs/README.md`.
- [ ] **S5 Check.** `tools/natemu-test run tests/unit -k test_docs_paths` → PASS; `git diff --stat` shows only `docs/`,
  comment and path changes (otherwise run `tools/natemu-test run`).
- [ ] **S6 Review.** Independent subagents on a different model, briefed with the ledgers, the retired pages
  (`git show ef308f6d:<path>`) and the new page: every ledger row landed where it says; spot-read each source (status
  line, decisions, "As built") for rows the ledger missed; the page matches the code and is short. Tasks 3, 4, 8, 13 fan
  out one reviewer per author unit or ~100 KB. Uncertain pages found go to the owner list.
- [ ] **S7 Commit** `docs: design/<page>.md; <n> pages retired (<subsystem>)`; body: the retired and moved pages, the line
  counts (new page against the pages it replaces), and the reason targets Task 14 needs (old path → new heading).

## Task 3 (3a): `design/decisions.md`, `design/overview.md`, the harvest

**Files:** Create `docs/design/decisions.md`, `docs/design/overview.md`, `docs/work/questions.md`. Retire the
single-home "decisions" rows: tracks 00-06, Track02/03 notes, `architecture-candidates.md`, `track-01-frame-audit.md`,
`track-03-charter-review.md`, the INV-03-01 reviews, `question-backlog.md` after its split. INV-03-01, `implementation.md`,
`vm-restructure.md` and `cpu-features-plan.md` wait for Task 13.

- [ ] **S1-S2 plus the harvest:** ledgers for INV-03-01 (by section: decision inventory, "Current design choices and
  evidence ownership", "Owner correction", CPU profile, CPU feature inventory, MSR policy) and a ruling ledger from every
  page matching `git grep -niE "owner" -- docs AGENTS.md` (also "at the owner's request", "the owner asked").
- [ ] **S3:** `decisions.md`: **Owner rulings** (in force, verbatim, `(owner, <Month D, YYYY>)`, source; grouped by
  subsystem); **Accepted deviations from x86** (rule, where tested); **CPU profile** (CPUID leaves, MSRs, MCE/MCA,
  checked against the code); **Parked work** (open-ended, filled from every task's `parked` rows); **Research history**
  (five lines). `overview.md`: one paragraph per subsystem. `work/questions.md`: the backlog's open rows.
- [ ] **S4-S7.**

## Task 4: `design/translation.md` (one commit, five author units)

**Files:** Create `docs/design/translation.md`; `git mv docs/research/specs/arm64-execution-abi.md docs/design/`
(status line says which parts `crates/abi` implements); retire the "translation" rows with fate "retire".

Author units (own ledgers and section each): **4a** FEX, fexc, admission, precise faults, no-stop (`tools/fexc/`,
`crates/host/src/admission/`); **4b** the unified code store and dispatch (R1-R7, kill on write, guard A, shared links,
caps, hashed L1, fast miss; `crates/runtime/src/`, `crates/host/src/execution.rs`, `crates/host/src/compile_cache.rs`);
**4c** generated code paths (layout, resident trip and `eret`, REP strings, gathers, page-crossing stores, indirect
branches); **4d** 32-bit code (compatibility mode, FS/GS limits, reuse, PIC); **4e** what the correctness passes and U steps
established that is still true.

- [ ] **S1-S3 per unit; S4-S7 once.**

## Task 5: `design/memory.md`

**Files:** Create the page; retire the "memory" rows. Sections: shadow paging and the fault path (fault-around, writable
drop, the #PF walk of current blocks); page currency; PCID and INVPCID on Arm ASIDs (stages 1-3 as landed, check mode,
the per-PCID code TLB; source also `git show pcid-design-2:docs/restructure/pcid-design.md`); mapped device memory; open
exactness items (#PF and fractured large-page shadows, unverified).

- [ ] **S1-S7.**

## Task 6: `design/interrupts-smp.md`

**Files:** Create the page; retire the "interrupts/SMP" rows; `capacity.md`'s installer-boot cost follow-up becomes a line
in `docs/work/questions.md`. Sections: interrupt controller (`hv_gic_*`, local APIC, IPIs); asynchronous interrupts at
instruction boundaries; INIT and SIPI; vCPU limits; memory ordering (TSO, litmus, the M1 efficiency-core caveat).

- [ ] **S1-S7.**

## Task 7: `design/interpreter.md`

**Files:** Create the page; retire the "interpreter" rows with fate "retire"; move `interp-cases.md` and
`real-code-suites.md` whole to `dev/`. Sections: what is interpreted and why; its place in the resident and the mode
transitions; links to the two `dev/` pages.

- [ ] **S1-S7.**

## Task 8: `design/devices.md`

**Files:** Create the page; retire the "devices" rows (`m1-config-and-qcow2-design.md`: a user fact missing from
`guide/configuration.md` is noted for the parallel plan, not edited here). Sections: PCI (mechanism #1, multi-BAR,
message interrupts, the 256 MiB window and `vram_mib`); virtio, copy-first I/O and the open windowless-copy race; block
(raw, qcow2 per `crates/qcow/README.md`), network, console, rng; Bochs display; PS/2, pvpanic, SMBIOS; control API
internals; flushes.

- [ ] **S1-S7.**

## Task 9: `design/boot.md`, `guide/uefi-and-installers.md`, the pin, `vm.sh`

**Files:** Create both pages; modify `tests/io/run_io5.py:98`; delete `tools/correctness/vm.sh` and
`tools/correctness/campaign.sh` (its only caller; no caller of either: `git grep -n 'vm\.sh\|campaign\.sh'`) and the
`vm.sh` mention in `tools/correctness/boot.py:7`; retire the "boot" rows.

- [ ] **Step 1 (before retiring `boot-handoff.md`):** in `run_io5.py`, replace the regex read with
  `FEXC_PIN = 'fexc-ac479dd-20261119/obj/fexc'` (the value at `boot-handoff.md:106`) and `FEXC = RAW_ROOT / FEXC_PIN`.
  Verify: `tools/natemu-test run tests/bench -k io5 --collect-only` collects without error.
- [ ] **S1-S7.** `boot.md`: direct Linux and firmware mode, the AP part, UEFI with stock OVMF and `[boot.uefi]`, persistent
  variables, distributions that boot, what M3 left for M4. The guide page: how to boot an installer and install to a
  disk, what the user sees, one sentence on duration citing case `fw-install-debian-natemu` and its machine. S5 also runs
  `tools/natemu-test run` (a test script changed).

## Task 10: `design/floating-point.md` and `guide/floating-point.md`

**Files:** Split `docs/floating-point.md` (`git mv` to `guide/`, the internals cut into `design/`); modify
`tests/lib/test_fp_deviations.py:10,23` to read `docs/design/floating-point.md`; retire the "floating point" rows.

- [ ] **S1-S3:** the design page keeps `## Fast mode on a Mac without FEAT_AFP` verbatim with its ``- `class`: description``
  list right under it, names every class in `fp_deviations.X87_OTHER`, and keeps
  ``## x87 deviations on every Mac: registers hold doubles (`x87-doubles`, both modes)`` (Task 14's x87 target); "Open":
  musl's 32-bit maths, x87 64-bit integer copies (`work/m2-x87-int64-survey.md`). The guide page: the two modes, how to
  choose, the cost.
- [ ] **S4-S7.** S5 also: `tools/natemu-test run tests/unit -k test_fp_deviations` → PASS.

## Task 11: Development pages and `work/`

**Files:** Create `docs/dev/workflow.md`; move `retrospectives/*` → `dev/retrospectives/`, `el0-sampler-plan.md` →
`dev/el0-sampler.md`, `fexc-compile-cost.md` → `dev/fexc-compile-cost.md`, `u-baselines.md` → `dev/u-baselines.md`, every
"move work/" row → `docs/work/`; split `2026-11-test-migration-findings.md` (open bugs → `work/` or a design page's
"Open"; reference facts → `workflow.md`); retire the "dev" rows with fate "retire", the templates included.

- [ ] **S1-S7.** `workflow.md` (short): how a plan is written and reviewed; findings records (numbers cite case and
  machine; experiments labelled); where pages go; what still applies of `research/README.md`.

## Task 12: Remaining `guide/` pages

**Files:** Move `viewer.md` and `control-api.md` to `guide/`; create `guide/performance.md` (performance and mitigations as
a user meets them, from today's README and `dev/benchmarks.md#cpu-vulnerability-mitigations`; no new numbers).

- [ ] **S4-S7.**

## Task 13 (3b): INV-03-01, INV-03-03, INV-03-04 and the direction pages

**Files:** Retire `INV-03-01.md`, `INV-03-03.md`, `INV-03-04.md`, `implementation.md`, `vm-restructure.md`,
`cpu-features-plan.md` after re-checking their ledgers (Tasks 3, 5, 8) against the design pages; rows without a home are
added to the right page.

- [ ] **S1 (re-check), S3-S7.**

## Task 14: Code references, by hand, one commit

**Files and list** (each re-pointed at the heading named in the retiring task's commit summary):
- `tests/correctness/family.toml`: the 859 x87 notes citing `docs/restructure/correctness-userspace.md` (ten text groups:
  `git grep -oh 'docs/restructure/correctness-userspace.md[^"]*' tests/correctness/family.toml | sort | uniq -c`; one
  `sed` per group to `docs/design/floating-point.md#x87-deviations-on-every-mac-registers-hold-doubles-x87-doubles-both-modes`,
  dropping ", finding 1" and line numbers); the notes citing `correctness-cpython-string.md`,
  `correctness-public-kernel.md`, `correctness-stress.md`, `correctness-x86-litmus.md`;
- with them, the assertions in `testkit/tests/test_campaign_harness.py` (1080, 1321, 1381, 1559),
  `test_campaign_ltp.py:17`, `test_campaign_stress.py:237`;
- `known-bugs.toml` of `tests/unit`, `tests/smp`, `tests/fp`; `tests/lib/fp_deviations.py`; `tests/smp/compat_limits.py`;
- the `KEEP_OLD` entries (moved pages in `crates/` and keyed folders, per "Forced touches", unless the owner keeps them);
- `experiments/` references, for its deletion in Task 17: `crates/host/src/vm.rs:357` and `tools/fexc/README.md:266,274`
  (cite the `retired.md` line for `experiments/`), `tests/boot/run_l1_smoke.py:10` (says how to extract the ELF:
  the kernel's `scripts/extract-vmlinux`), `tools/models/test_bootproto.py:13` (comment: SHA of the Debian kernel the
  test downloads; it reads its fixture from the raw root, not from `experiments/`, so it stays as is otherwise).

- [ ] **Step 1:** Re-run the "Forced touches" grep; apply the owner's `KEEP_OLD` choices.
- [ ] **Step 2:** Edit the list by hand (`sed` per group); every `code` line is read before and after.
- [ ] **Step 3:** `tools/natemu-test run tests/unit -k "test_docs_paths or test_fp_deviations"` → PASS;
  `tools/natemu-test -m pytest testkit/tests -q` → PASS.
- [ ] **Step 4:** `for d in tests/*/; do tools/natemu-test check-lock $d; done`; re-lock what it reports (programs/fp need
  `NATEMU_X86_HOST`); `tools/natemu-test run` (affected tier) → PASS. The body lists what was rebuilt or re-locked.
- [ ] **Step 5:** Independent review: each re-pointed note reads correctly at its target (all groups, 20 sampled lines);
  commit `docs refs: expected-failure, deviation and moved-page references to the design pages`.

## Task 15: `README.md`

- [ ] **Step 1:** Correct M3 (installer ISOs tested, cases `fw-install-{debian,fedora}-natemu`; UEFI variables persist,
  `[boot.uefi]`); claims from the guide/design pages or named cases.
- [ ] **Step 2:** Shrink to what a newcomer runs and sees; detail to `guide/`; AGENTS.md README rules.
- [ ] **Step 3:** S5; review by a reader acting as a newcomer; commit.

## Task 16: `AGENTS.md` routing

- [ ] **Step 1:** Routing: `docs/README.md`; the subsystem's `docs/design/` page and `docs/design/decisions.md`;
  `docs/dev/testing.md` before testing; `docs/dev/workflow.md`; `docs/work/`. Keep the review paragraph and the
  git-history rule, adding "a page `docs/retired.md` lists may be read with `git show` when a reference leads there".
- [ ] **Step 2:** Every other line unchanged except paths; the "Older pages under `docs/restructure/` …" sentence keeps its
  words with the path `docs/retired.md`.
- [ ] **Step 3:** S5, review (rules word for word), commit.

## Task 17: Empty `research/` and `restructure/`, delete `experiments/`, retire this spec and plan

- [ ] **Step 1:** `git ls-files docs/research docs/restructure` → empty; every page under `docs/` is linked from
  `docs/README.md` (`for f in $(git ls-files 'docs/*.md'); do grep -q "${f#docs/}" docs/README.md || echo $f; done` → only
  `docs/README.md` itself and `docs/superpowers/` entries).
- [ ] **Step 2:** `git rm -r experiments/` (146 files; nothing runs or reads them: no family covers them, no test reads a
  file there, the remaining mentions were re-pointed in Task 14 or are in `retired.md`'s scope); add
  ``- `experiments/`: Track01 and Track03 experiment sources and results (last changed November 4, 2026).`` under
  `## Experiments`. Live pages that mention `experiments/`: `git grep -n 'experiments/' -- docs ':!docs/retired.md'` → re-point
  to the `retired.md` line or drop.
- [ ] **Step 3:** Retire this spec and plan (`## Superpowers`) and remove them from `IN_FLIGHT`.
- [ ] **Step 4:** Base-commit rule at landing: `mb=$(git merge-base main HEAD)`; for each listed path,
  `git diff --quiet ef308f6d $mb -- <path>` or the line gets "(last in `<mb>`)".
- [ ] **Step 5:** Bare basenames of retired/moved pages outside `docs/` (`git grep -nE '<basename regex>' -- ':!docs'`):
  listed once for the owner, not rewritten.
- [ ] **Step 6:** Update auto-memory notes under `~/.claude/projects/-Users-liaozhiping-Documents-codex-natemu/memory/` that
  cite moved or retired paths.
- [ ] **Step 7:** Owner list in the PR and in chat: flagged `work/` pages, reviewers' additions, the open calls, the
  basename list.
- [ ] **Step 8:** `tools/natemu-test run tests/unit -k test_docs_paths` → PASS; commit; land by fast-forward.

---

## Open calls for the owner (none blocks the work)

1. Uncertain pages go to `work/`, flagged: `contracts.md`, `correctness-backlog.md`, `flag-words-plan.md`, `programs.md`,
   `shadow-fault-cost.md`, `amx-sme-avx-candidates.md`, `flush-policy-plan.md`, `frame-keyed-plan.md`,
   `root-retention-plan.md`, `m2-x87-int64-survey.md`; `arm64-execution-abi.md` moves to `design/` though it says
   "provisional draft 0".
2. Bench image comments, the `i386` recipe line and `crosscheck.py`: rewrite in Task 14 (rebuild / possible re-lock) or
   keep the old paths in `KEEP_OLD`.
3. `tools/correctness/vm.sh` and `campaign.sh` are deleted (no caller); `experiments/` is deleted (nothing runs it).
4. The test skips in-flight superpowers specs and plans (`IN_FLIGHT`) and accepts unlanded-branch pages, the Track01
   archive and fixture text (`ELSEWHERE`).

## Appendix: inventory of `docs/` and `experiments/` (December 2, 2026, at `322baa70`)

`experiments/` (146 files, Track01 and Track03 experiment sources and results, last changed November 4): delete in
Task 17, listed in `retired.md`.

`docs/`, 206 files. Totals: retire 169; move to `dev/` 11, `guide/` 3, `design/` 1, `work/` 11; split 5
(`floating-point.md` guide+design, `ovmf-installers.md` guide+retire, `question-backlog.md` work+retire,
`2026-11-test-migration-findings.md` dev+work, `capacity.md` retire+work line); keep 6 (`roadmap.md`, `retire-natemu-raw`
plan, the test-framework clean-up spec and plan, this spec and plan — the last two retired in Task 17). Uncertain: 11
(marked). By bucket: translation 69, dev 42, decisions 20, devices 19, memory 19, interrupts/SMP 11, boot 9, floating point
7, interpreter 6, guide 3.

| Path (under `docs/`) | Bucket | Fate | Reason |
| --- | --- | --- | --- |
| `benchmarks.md` | dev | move dev/benchmarks.md | current numbers page (Task 1, by hand) |
| `configuration.md` | guide | move guide/configuration.md | user reference (Task 1, by hand); content edited by the parallel test-framework plan |
| `control-api.md` | guide | move guide/control-api.md | user reference for the JSON-RPC API |
| `fexc-compile-cost.md` | dev | move dev/fexc-compile-cost.md | live measurement method for fexc compiles (moves whole); mechanism summarised in design/translation.md |
| `floating-point.md` | floating point | split guide/ + design/ | user part to guide/floating-point.md; deviation list (heading "## Fast mode on a Mac without FEAT_AFP", read by tests/lib/test_fp_deviations.py) and internals to design/floating-point.md |
| `implementation.md` | decisions | retire | Oct-Nov implementation order, superseded by roadmap.md; retired in Task 13 (3b) after the design pages exist |
| `m1-config-and-qcow2-design.md` | devices | retire | built with listed deviations; qcow2 rules to design/devices.md, config to guide/ |
| `research/README.md` | dev | retire | workflow: what still applies goes to dev/workflow.md |
| `research/guest-state-protection-survey.md` | translation | retire | Oct 28 survey; resident isolation as built goes to design/translation.md |
| `research/investigations/INV-01-30.md` | memory | retire | Track01 investigation; conclusions inherited via the feasibility charter into decisions.md |
| `research/investigations/INV-01-31.md` | translation | retire | Track01 investigation; conclusions inherited via the feasibility charter into decisions.md |
| `research/investigations/INV-01-32.md` | interrupts/SMP | retire | Track01 investigation; conclusions inherited via the feasibility charter into decisions.md |
| `research/investigations/INV-01-33.md` | translation | retire | Track01 investigation; conclusions inherited via the feasibility charter into decisions.md |
| `research/investigations/INV-01-34.md` | interrupts/SMP | retire | Track01 investigation; conclusions inherited via the feasibility charter into decisions.md |
| `research/investigations/INV-03-01.md` | decisions | retire | decision inventory, CPU profile, owner rulings -> decisions.md; I/O state -> devices; history retired |
| `research/investigations/INV-03-02.md` | translation | retire | Sept codegen component study; FEX chosen, recorded in decisions.md |
| `research/investigations/INV-03-03.md` | devices | retire | machine, device placement, clocks, containment study; built state to devices/SMP pages |
| `research/investigations/INV-03-04.md` | memory | retire | shadow memory / atomicity / code lifetime study; built state to memory/translation pages |
| `research/notes/2026-11-test-migration-findings.md` | dev | split dev/ + work/ | open bugs to work/ or design open items, reference facts to dev/workflow.md and dev/testing.md, rest retired |
| `research/notes/amx-sme-avx-candidates.md` | translation | move work/ **(uncertain)** | unscheduled candidate idea, not accepted; owner to say keep or retire |
| `research/notes/architecture-candidates.md` | decisions | retire | Sept speculation, superseded by the built architecture |
| `research/notes/cpu-ram-kernel-suite-review.md` | dev | retire | suite setup review; suites now framework campaigns |
| `research/notes/cpu-ram-test-suites.md` | dev | retire | suite candidates; chosen ones are campaigns |
| `research/notes/track02-evidence-audit.md` | decisions | retire | Track02 retired into Track03 |
| `research/notes/track02-external-sources-2026-09-17.md` | decisions | retire | Track02 source triage |
| `research/notes/track03-design-obligations-sources-2026-09-19.md` | decisions | retire | Track03 source audit |
| `research/question-backlog.md` | decisions | split work/ + retire | open questions to work/questions.md, the rest retired |
| `research/reviews/INV-01-30-findings.md` | memory | retire | Track01 review record |
| `research/reviews/INV-01-30-pre-execution.md` | memory | retire | Track01 review record |
| `research/reviews/INV-01-31-findings.md` | translation | retire | Track01 review record |
| `research/reviews/INV-01-31-pre-execution.md` | translation | retire | Track01 review record |
| `research/reviews/INV-01-32-findings.md` | interrupts/SMP | retire | Track01 review record |
| `research/reviews/INV-01-32-pre-execution.md` | interrupts/SMP | retire | Track01 review record |
| `research/reviews/INV-01-33-findings.md` | translation | retire | Track01 review record |
| `research/reviews/INV-01-33-pre-execution.md` | translation | retire | Track01 review record |
| `research/reviews/INV-01-34-findings.md` | interrupts/SMP | retire | Track01 review record |
| `research/reviews/INV-01-34-pre-execution.md` | interrupts/SMP | retire | Track01 review record |
| `research/reviews/INV-03-01-findings.md` | decisions | retire | Track03 review record |
| `research/reviews/INV-03-01-i4v-coverage.md` | dev | retire | I4-V contract-to-test matrix of Oct 26; tests now live in families |
| `research/reviews/INV-03-01-pre-execution.md` | decisions | retire | Track03 review record |
| `research/reviews/INV-03-02-findings.md` | translation | retire | Track03 review record |
| `research/reviews/INV-03-02-pre-execution.md` | translation | retire | Track03 review record |
| `research/reviews/INV-03-03-findings.md` | devices | retire | Track03 review record |
| `research/reviews/INV-03-03-pre-execution.md` | devices | retire | Track03 review record |
| `research/reviews/INV-03-04-findings.md` | memory | retire | Track03 review record |
| `research/reviews/INV-03-04-pre-execution.md` | memory | retire | Track03 review record |
| `research/reviews/track-01-frame-audit.md` | decisions | retire | Track01 audit record |
| `research/reviews/track-03-charter-review.md` | decisions | retire | review of the Track03 charter revision |
| `research/specs/arm64-execution-abi.md` | translation | move design/arm64-execution-abi.md **(uncertain)** | spec says move; "provisional draft 0" status line to be checked against crates/abi |
| `research/templates/critique.md` | dev | retire | INV review template; no current procedure uses it |
| `research/templates/investigation.md` | dev | retire | INV template; no current procedure uses it |
| `research/tracks/00-scope-and-success.md` | decisions | retire | research track charter; standing requirements and inherited findings to decisions.md |
| `research/tracks/01-feasibility.md` | decisions | retire | research track charter; standing requirements and inherited findings to decisions.md |
| `research/tracks/02-correctness.md` | decisions | retire | research track charter; standing requirements and inherited findings to decisions.md |
| `research/tracks/03-architecture-options.md` | decisions | retire | research track charter; standing requirements and inherited findings to decisions.md |
| `research/tracks/04-performance-estimation.md` | decisions | retire | research track charter; standing requirements and inherited findings to decisions.md |
| `research/tracks/05-benchmarking-and-validation.md` | decisions | retire | research track charter; standing requirements and inherited findings to decisions.md |
| `research/tracks/06-research-synthesis.md` | decisions | retire | research track charter; standing requirements and inherited findings to decisions.md |
| `restructure/README.md` | dev | retire | index of restructure; replaced by docs/README.md |
| `restructure/afp-accurate-plan.md` | floating point | retire | accurate mode built |
| `restructure/afp-fallback-plan.md` | floating point | retire | fast-mode fixes built; owner decisions to decisions.md |
| `restructure/afp-inventory.md` | floating point | retire | Nov 15 research inventory, used by the built fallback |
| `restructure/answer-cache-cap-plan.md` | translation | retire | caps landed (4fd4225b, a58aa651) |
| `restructure/architecture-review-20261113.md` | translation | retire | Nov 13 review; its leads were taken or parked |
| `restructure/bochs-display-plan.md` | devices | retire | Bochs display built |
| `restructure/boot-features-plan.md` | boot | retire | boot-features phase done Nov 2; rulings to decisions.md |
| `restructure/boot-handoff.md` | boot | retire | phase handoff Nov 2; its F= pin is read by tests/io/run_io5.py (run by tests/bench) and tools/correctness/vm.sh: pin moved into run_io5.py, vm.sh deleted first |
| `restructure/bulk-rep-plan.md` | translation | retire | first cut built Nov 24 |
| `restructure/capacity.md` | interrupts/SMP | split retire + work/ | limits to design/interrupts-smp.md; the installer-boot cost follow-up becomes a line in work/ |
| `restructure/commit-map-2026-11-05.txt` | dev | retire | commit map of a finished migration |
| `restructure/commit-map-2026-11-22.txt` | dev | retire | commit map of a finished migration |
| `restructure/commit-map-boot-interp-2026-11-22.txt` | dev | retire | commit map of a finished migration |
| `restructure/contracts.md` | translation | move work/ **(uncertain)** | Oct 26 checklist of contracts validation enforces; may still guide reviewers |
| `restructure/control-api-plan.md` | devices | retire | built Nov 24; user side is guide/control-api.md |
| `restructure/correctness-backlog.md` | translation | move work/ **(uncertain)** | Nov 7 unsolved CPU/RAM backlog; open items not checked against known-bugs.toml yet |
| `restructure/correctness-cpu-ram.md` | translation | retire | fix batch done Nov 7 |
| `restructure/correctness-cpython-string.md` | dev | retire | campaign done; x87 limits to design/floating-point.md |
| `restructure/correctness-instruction-forms.md` | translation | retire | COR-02/03/05/06 repairs done |
| `restructure/correctness-nostop.md` | translation | retire | done Nov 6 |
| `restructure/correctness-public-kernel.md` | dev | retire | campaign complete |
| `restructure/correctness-stress.md` | dev | retire | campaign complete; known limits to design pages |
| `restructure/correctness-userspace.md` | floating point | retire | campaign done; finding 1 (x87 as doubles, cited 859x in tests/correctness/family.toml) absorbed by design/floating-point.md, notes re-pointed in the code-reference commit |
| `restructure/correctness-x86-litmus.md` | interrupts/SMP | retire | done Nov 6; TSO facts to design/interrupts-smp.md |
| `restructure/cpu-features-plan.md` | decisions | retire | built; CPU profile to decisions.md, mechanism to design/overview.md |
| `restructure/cross-vcpu-reuse-plan.md` | translation | retire | design only, superseded by the unified store |
| `restructure/disk-cache-cap-plan.md` | translation | retire | compile cache cap landed (887ca572 and later) |
| `restructure/distro-boot-design.md` | boot | retire | landed on main a899956a; README links it today |
| `restructure/distro-boot-review.md` | boot | retire | review of the landed design |
| `restructure/el0-sampler-findings.md` | dev | retire | Nov 24 profile round; superseded by perf-findings-2026-12 |
| `restructure/el0-sampler-plan.md` | dev | move dev/el0-sampler.md | live contract of the sampler cases (33 code refs, 4 in the bench image); moves whole |
| `restructure/fast-miss-plan.md` | translation | retire | built |
| `restructure/fault-around-plan.md` | memory | retire | chunks 1-2 landed (2a35229b) |
| `restructure/firmware-mode.md` | boot | retire | built Nov 22 |
| `restructure/flag-words-plan.md` | translation | move work/ **(uncertain)** | design only, never built; not known to be dropped |
| `restructure/flush-policy-plan.md` | translation | move work/ **(uncertain)** | not built; parked (prototype 1-4% slower); listed in decisions.md#parked-work |
| `restructure/frame-keyed-plan.md` | translation | move work/ **(uncertain)** | Nov 26 design, not built; possibly superseded by the unified store and PCID code TLB |
| `restructure/gate-rehearsal.md` | dev | retire | rehearsal record of a finished migration |
| `restructure/gather-fast-path-plan.md` | translation | retire | built (section 7) |
| `restructure/guest-code-review-20261114.md` | translation | retire | superseded by sampler findings |
| `restructure/indirect-cache-plan.md` | translation | retire | step 1 reverted; decision to decisions.md |
| `restructure/initsipi-resident.md` | interrupts/SMP | retire | built Nov 22 |
| `restructure/interp-cases.md` | interpreter | move dev/interp-cases.md | live contract: the interpreter cases' format and references; moves whole |
| `restructure/interp-integration.md` | interpreter | retire | built Nov 22 |
| `restructure/interp-transitions.md` | interpreter | retire | built Nov 22 |
| `restructure/io-atomic-access-census.md` | devices | retire | Nov 8 source census, superseded by the built copy-first I/O |
| `restructure/io-benchmarks.md` | devices | retire | I/O record; current numbers in dev/benchmarks.md |
| `restructure/io-native-backends.md` | devices | retire | Nov 7 evaluation note |
| `restructure/io-plan.md` | devices | retire | copy-first virtio built; open windowless-copy race to design/devices.md |
| `restructure/io5-perf-notes.md` | translation | retire | IO5 round decisions; rulings to decisions.md |
| `restructure/isb-eret.md` | translation | retire | built, landed in 4fc4cd68 |
| `restructure/kde-desktop-plan.md` | translation | retire | unified store landed (deeb2701, PR #29) |
| `restructure/kde-desktop-spec.md` | translation | retire | store requirements R1-R7 to design/translation.md |
| `restructure/l1-two-way-plan.md` | translation | retire | chunk 1 built; L1 now hashed |
| `restructure/ladder-u1.md` | dev | retire | U1 merge ladder record |
| `restructure/m2-32bit-design.md` | translation | retire | M2 closed; 32-bit code section of design/translation.md |
| `restructure/m2-boot-interpreter-plan.md` | interpreter | retire | built Nov 22 |
| `restructure/m2-checkpoint-a-findings.md` | translation | retire | M2 checkpoint record |
| `restructure/m2-checkpoint-b-findings.md` | translation | retire | M2 checkpoint record |
| `restructure/m2-checkpoint-c-findings.md` | translation | retire | M2 checkpoint record |
| `restructure/m2-checkpoint-c-fs-gs-forms.md` | translation | retire | superseded snapshot |
| `restructure/m2-checkpoint-c-inline-ab.md` | translation | retire | A/B record |
| `restructure/m2-checkpoint-c-plan.md` | translation | retire | built Nov 23 |
| `restructure/m2-exit-firmware.md` | boot | retire | M2 exit test built |
| `restructure/m2-fast-x87-findings.md` | floating point | retire | M2 findings |
| `restructure/m2-pfchain-findings.md` | memory | retire | M2 findings |
| `restructure/m2-pic32-findings.md` | translation | retire | M2 findings |
| `restructure/m2-reuse32-findings.md` | translation | retire | M2 findings |
| `restructure/m2-task0-findings.md` | translation | retire | M2 task record |
| `restructure/m2-task2-findings.md` | translation | retire | M2 task record |
| `restructure/m2-task3a-findings.md` | translation | retire | M2 task record |
| `restructure/m2-task3b-findings.md` | translation | retire | M2 task record |
| `restructure/m2-task4-findings.md` | translation | retire | M2 task record |
| `restructure/m2-x87-int64-survey.md` | floating point | move work/ **(uncertain)** | open x87 64-bit-integer item awaiting the owner; summarised in design/floating-point.md "Open" |
| `restructure/mapped-device-memory-plan.md` | memory | retire | built |
| `restructure/ovmf-installers.md` | boot | split guide/ + retire | user steps and one duration sentence (case and machine named) to guide/uefi-and-installers.md; the QEMU comparison stays in the retired page |
| `restructure/ovmf-plan.md` | boot | retire | M3 closed Dec 2; leftovers listed in roadmap M4 |
| `restructure/ovmf-prototype-findings.md` | boot | retire | stage P done |
| `restructure/page-currency-plan.md` | memory | retire | built as the fast-miss revalidation source |
| `restructure/pci-handoff.md` | devices | retire | PCI merged |
| `restructure/pci-multibar-plan.md` | devices | retire | built |
| `restructure/pci-plan.md` | devices | retire | built |
| `restructure/pcid-plan.md` | memory | retire | Nov 5 plan; P1/P2 built, PCID itself built later in stages 1-3 |
| `restructure/pcid-stage0.md` | memory | retire | experiment record |
| `restructure/pcid-stage1.md` | memory | retire | landed d779b081 |
| `restructure/pcid-stage2.md` | memory | retire | landed d779b081 |
| `restructure/pcid-stage3.md` | memory | retire | landed d779b081 |
| `restructure/peer-live-exact.md` | translation | retire | measurement record for the store |
| `restructure/perf-findings-2026-12.md` | translation | move work/ | open: fixes frozen until the measurement method is agreed |
| `restructure/perf-phase2-plan.md` | translation | retire | Nov 3 plan, done or superseded |
| `restructure/perf-plan.md` | translation | retire | Nov 3 plan, chunks measured |
| `restructure/pic-plan.md` | translation | retire | stages 1-3 built; stage 4 not started (noted as parked) |
| `restructure/platform-devices-plan.md` | devices | retire | built Nov 24 |
| `restructure/programs.md` | dev | move work/ **(uncertain)** | Oct 26 program inventory for the validation suite; unclear if still consulted |
| `restructure/real-code-suites.md` | interpreter | move dev/real-code-suites.md | live contract of the kvm-unit-tests and OVMF suites; moves whole |
| `restructure/relink-plan.md` | translation | retire | never built; old link design removed in U1 (ecf8c6a7) |
| `restructure/return-prediction-plan.md` | translation | retire | removed Nov 24 at the owner's request |
| `restructure/root-retention-plan.md` | memory | move work/ **(uncertain)** | parked (no Speedometer gain); listed in decisions.md#parked-work |
| `restructure/rust-vmm-assessment.md` | devices | retire | rust-vmm dropped Nov 12 |
| `restructure/rust-vmm-reuse.md` | devices | retire | dropped Nov 12 |
| `restructure/s3g-plan.md` | interpreter | retire | superseded by the boot interpreter |
| `restructure/s4a-perf-plan.md` | translation | retire | superseded Nov 30 |
| `restructure/shadow-fault-cost.md` | memory | move work/ **(uncertain)** | Dec 1 experiment, not for landing; leads may still be open |
| `restructure/shared-code-plan.md` | translation | retire | superseded by the unified store, which used its sections 3-8 |
| `restructure/slice1-contract.md` | translation | retire | slice 1 built |
| `restructure/slice2-contract.md` | translation | retire | slice 2 built |
| `restructure/slice3-contract.md` | interrupts/SMP | retire | slice 3 built |
| `restructure/slirp-usability-plan.md` | devices | retire | built; forwarding documented in guide/configuration.md |
| `restructure/smoke-u4.md` | dev | retire | U4 run record |
| `restructure/split-check-plan.md` | translation | retire | step A built; step B not built (parked note) |
| `restructure/stress-u4.md` | dev | retire | U4 run record |
| `restructure/translated-code-layout.md` | translation | retire | built Nov 19; core of design/translation.md |
| `restructure/trip-cost-plan.md` | translation | retire | built steps kept, others killed or follow-ups |
| `restructure/u-baselines.md` | dev | move dev/u-baselines.md | noise data AGENTS.md says to reuse (benchmark baselines) |
| `restructure/u1-tests-removed.md` | dev | retire | U1 record |
| `restructure/u2-u3-impl.md` | translation | retire | unified store built |
| `restructure/u6-guard.md` | translation | retire | U6 experiment record |
| `restructure/u6-locks.md` | interrupts/SMP | retire | U6 record |
| `restructure/u7-compat.md` | translation | retire | U7 record |
| `restructure/u7-cr3.md` | memory | retire | U7 record |
| `restructure/u7-flakes2.md` | dev | retire | U7 record |
| `restructure/u7-io5.md` | devices | retire | U7 record |
| `restructure/u7-numbers.md` | translation | retire | U7 numbers; current numbers are in dev/benchmarks.md |
| `restructure/u7-scimark.md` | translation | retire | U7 record |
| `restructure/u7-small.md` | translation | retire | U7 record |
| `restructure/virtio-device-interface-plan.md` | devices | retire | built |
| `restructure/vm-map.md` | translation | retire | Oct 26 code map, superseded by design/overview.md |
| `retrospectives/README.md` | dev | move dev/retrospectives/ | error documentation guidance (AGENTS.md links it) |
| `retrospectives/track03-architecture-drift.md` | dev | move dev/retrospectives/ | learning record |
| `retrospectives/track03-decision-displacement.md` | dev | move dev/retrospectives/ | learning record |
| `retrospectives/track03-handoff-checkpoint-pc.md` | dev | move dev/retrospectives/ | learning record |
| `roadmap.md` | - | keep | stays; links change |
| `superpowers/plans/2026-09-02-research-reset.md` | dev | retire | finished Sept 2 (retired in Task 2) |
| `superpowers/plans/2026-11-17-test-framework.md` | dev | retire | framework built; dev/testing.md describes it |
| `superpowers/plans/2026-11-18-campaign-onboarding.md` | dev | retire | campaigns onboarded |
| `superpowers/plans/2026-11-18-full-migration.md` | dev | retire | migration done |
| `superpowers/plans/2026-11-20-retire-natemu-raw.md` | dev | keep | planned, not started (open) |
| `superpowers/plans/2026-12-02-docs-cleanup.md` | dev | keep, retire at end | this plan (final task) |
| `superpowers/plans/2026-12-02-test-framework-cleanup.md` | dev | keep | parallel work in flight |
| `superpowers/specs/2026-09-02-research-reset-design.md` | dev | retire | finished Sept 2 (retired in Task 2) |
| `superpowers/specs/2026-11-17-test-framework-design.md` | dev | retire | framework built |
| `superpowers/specs/2026-12-02-docs-cleanup-design.md` | dev | keep, retire at end | this work |
| `superpowers/specs/2026-12-02-test-framework-cleanup-design.md` | dev | keep | parallel work in flight |
| `testing.md` | dev | move dev/testing.md | current (Task 1, by hand); the parallel plan edits it after the move |
| `viewer.md` | guide | move guide/viewer.md | user reference |
| `vm-restructure.md` | decisions | retire | Oct 26 owner direction for the restructure, done; rulings quoted in decisions.md |
| `writable-drop.md` | memory | retire | stages 1-2 built Nov 20 |
