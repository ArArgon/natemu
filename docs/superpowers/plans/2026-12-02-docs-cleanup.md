# Docs Clean-up Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Reorganise `docs/` into `guide/ design/ dev/ work/ roadmap.md retired.md`, retire every obsolete page after a
current page absorbs what is still true, and keep every `docs/` path in the repository valid, checked by a unit test.

**Architecture:** `docs/retired.md` (retired pages) and a small committed map, `tools/docs_map.toml` (moved pages, reason
rewrites, paths that exist elsewhere), are together the cumulative map. `tools/docs_refs.py` reads them: it finds
references, applies moves and rewrites idempotently, and its `dangling()` is asserted empty by a unit test. References to
retired pages are left alone (the old path stays valid while `retired.md` lists it); references to moved pages are
rewritten; reason references are re-pointed at design pages in one commit for every file outside `docs/`. One commit per
subsystem writes its `design/` page from ledgers of its sources plus the code, then retires the sources.

**Tech Stack:** Python 3.11+ standard library (`tomllib`, `re`, `subprocess`), git, Markdown, testkit (`tools/natemu-test`,
the `unit` family's pytest suite).

**Spec:** `docs/superpowers/specs/2026-12-02-docs-cleanup-design.md` (its "References" section and the settled calls were
amended December 2 with this revision; they are binding).

## Global Constraints

- Structure, exactly: `docs/README.md` (the map: every page, one line each), `guide/`, `design/`, `dev/`, `work/`,
  `roadmap.md`, `retired.md`, `superpowers/`. No other new top-level folder ("A new top-level folder of 'misc' or 'notes'
  that recreates the mess" is an anti-goal).
- A page is retired only "after anything still true in it has been absorbed by a current page". "When unsure whether a
  page is still used, it stays and the uncertainty is listed for the owner": every uncertain page moves to `work/` and
  is flagged; none is retired.
- `retired.md` names one base commit for every entry: `ef308f6d` (the commit on `main` this branch started from;
  `git show ef308f6d:<path>`). A page edited on `main` after `ef308f6d` is listed with the merge-base at landing instead;
  the final task applies this rule.
- References (spec, amended December 2): to a retired page, not rewritten; to a moved page, rewritten; a reference whose
  fact matters to the reader (expected failure, known bug, deviation) is re-pointed at the absorbing design page in ONE
  commit for all files outside `docs/` (Task 14), followed by `tools/natemu-test check-lock` for every family and the
  affected tier.
- Do not touch lock sources or keyed input folders — `tools/reference/**` (generators' import closures), `tools/raw_root.py`,
  `tools/bench/image/**`, `tools/correctness/recipes/**`, `crates/**` — except for a reference to a moved page, and then
  only in Task 1 (`crates/cli`, forced by the `include_str!`) or Task 14. Each such touch is listed with its consequence
  (section "Forced touches").
- The check: a unit test; scans tracked files outside `third_party/`, `target/`, `scratch/`; strips anchors; accepts
  existing directories; skips `docs/retired.md`; accepts a missing path that `retired.md` or `tools/docs_map.toml`
  lists. New test: shown to fail on a planted dangling path, then re-run. Docs-only changes otherwise need no gate.
- "Two links" and "one home" are review criteria, not tests.
- `decisions.md`: "owner rulings are quoted with their date and attribution, not reworded".
- Research templates → `dev/`, the ARM64 execution ABI spec → `design/`; the question backlog's open items → `work/`,
  the rest retired; `docs/retrospectives/` keeps its README under `dev/`. Live contract pages move whole (to `dev/`).
- `AGENTS.md`: only routing and paths change; rules stay word for word. Only `README.md` shrinks; its claims come from
  current docs and framework cases, no new runs. `roadmap.md` stays; only its links change.
- Ordering with the parallel test-framework clean-up (`docs/superpowers/plans/2026-12-02-test-framework-cleanup.md`):
  Task 1 (the moves of `testing.md`, `benchmarks.md`, `configuration.md`) lands first; that plan then edits
  `docs/dev/testing.md`, `docs/guide/configuration.md` and `crates/cli/src/main.rs`'s help text. This plan never edits
  their content.
- AGENTS.md testing rules: tests only through `tools/natemu-test`; no VMs outside it; no inputs from `natemu-raw`. No
  git history reading for Track01 material; `git show` of a page `retired.md` lists is allowed.
- Reviews: independent subagents on a different model from the author; only substantive defects block.

## Review Focus

1. **A file that reads a doc at run time** (`include_str!` in `crates/cli/src/config/tests.rs`;
   `tests/lib/test_fp_deviations.py`, which splits on the heading `## Fast mode on a Mac without FEAT_AFP`; the `F=` pin
   `tests/io/run_io5.py` reads from `boot-handoff.md`, run by `tests/bench`; the repo-root probes in
   `experiments/track01/run_check.py:308` and `source/run.py:257` that test for `docs/research/README.md`): moves must
   keep them working. Tasks 1, 9, 10, 14 run each; Task 2 `test_dotdot_path_resolved_from_file_dir` and
   `test_code_ref_refused_without_row`.
2. **A moved page's own outgoing relative links**: Task 2 `test_apply_move_rewrites_links_inside_moved_file`.
3. **A reason reference that must change together with a test asserting on it** (`testkit/tests/test_campaign_harness.py`
   lines 1080, 1321, 1381, 1559, `test_campaign_ltp.py:17`, `test_campaign_stress.py:237` assert the notes cite
   `docs/restructure/correctness-*.md`): Task 14 rewrites both in one change; Task 2 `test_literal_override_applied_first`.
4. **Text that only looks like a docs path** (QEMU's `.rst` paths, URLs, `third_party/FEX/docs/…`, globs, the 12
   `docs/x.md` fixtures in `testkit/tests`): Task 2 `test_foreign_paths_not_matched`, `test_globs_and_placeholders_skipped`,
   `test_elsewhere_paths_accepted`.
5. **An old path accepted for the wrong reason** (a typo of a retired path, or a moved page's old path in a new file after
   Task 14): Task 2 `test_unlisted_missing_path_is_dangling` and `test_moved_old_path_accepted_only_while_deferred`.

## Forced touches (lock sources, keyed folders, `crates/`)

| Where | Reference to | Task | Consequence |
| --- | --- | --- | --- |
| `crates/cli/src/config/tests.rs:1515` (`include_str!`), `crates/cli/src/main.rs` (help text and comments), `crates/cli/src/config.rs`, `crates/cli/src/nvram.rs` | `docs/configuration.md` (moved) | 1 | natemu rebuild; `unit` Rust suites re-run in the affected tier. The parallel plan also edits `main.rs`'s help text: land Task 1 first, it rebases. |
| other `crates/**` comments (`abi`, `host`, `runtime`, `viewer`, `driver`) | moved pages (`control-api.md` 10, `viewer.md` 3, `el0-sampler-plan.md` 8, `interp-cases.md`, `real-code-suites.md`, `frame-keyed-plan.md`, `shadow-fault-cost.md` 6) and reason refs | 14 | one more natemu/runtime/fexc-closure rebuild; `check-lock` shows any lock keyed on them |
| `tools/bench/image/scripts/build.sh:95`, `scripts/init:8`, `src/coldtrip.c:1`, `src/sampler_check.c:1` | `el0-sampler-plan.md` (moved to `dev/el0-sampler.md`) | 14 | bench image rebuild: stored same-machine baselines on the old image no longer count for reuse (AGENTS.md "Reuse what exists": same inputs). Owner alternative: keep these four as accepted old paths (a `[keep_old]` row), no rebuild. |
| `tools/correctness/recipes/i386/progs/x87ext.c:2` | `docs/floating-point.md` (split) | 14 | `i386` recipe input rebuild; re-lock of the suites built from it if `check-lock` reports them |
| `tools/reference/crosscheck.py:15` | `docs/testing.md` (moved) | 14 | possibly in generator import closures (memory: editing `tools/reference` stales programs locks): `check-lock`; re-lock needs `NATEMU_X86_HOST` for programs/fp. Owner alternative: `[keep_old]`. |

Run before each listed task: `git grep -nE '<old paths>' -- tools/reference tools/bench/image tools/correctness/recipes crates`
to confirm the list; a new hit is added to this table before it is touched.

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

## Task 2: The reference tool, the unit-test check, the map files

**Files:**
- Create: `tools/docs_refs.py`, `tools/test_docs_refs.py` (tool tests on throw-away repos), `tools/test_docs_tree.py`
  (the repository check), `tools/docs_map.toml`, `docs/retired.md`, `docs/README.md`
- Delete (retire): `docs/superpowers/plans/2026-09-02-research-reset.md`, `docs/superpowers/specs/2026-09-02-research-reset-design.md`

**Interfaces (produced, used by every later task):**
- `tools/docs_map.toml` (committed, cumulative; `apply` is idempotent over it):

```toml
[settings]
defer_code = true          # Task 14 sets false: then a [moved] old path is accepted nowhere

[moved]                    # old = new
"docs/testing.md" = "docs/dev/testing.md"

[deferred]                 # files whose [moved] references wait for Task 14 (accepted while defer_code)
files = ["tools/reference/crosscheck.py"]          # plus every crates/** and keyed-folder file, by prefix:
prefixes = ["crates/", "tools/reference/", "tools/bench/image/", "tools/correctness/recipes/"]

[elsewhere]                # paths that are not pages of this tree: accepted, never rewritten
"docs/restructure/pcid-design.md" = "branch pcid-design-2"
"docs/restructure/lazy-exceptions.md" = "branch lazy-exc"
"docs/restructure/measurement-ground-truth.md" = "branch exp-ground-truth"
"docs/restructure/speedometer-critical-path.md" = "branch exp-spd-critical"
"docs/restructure/syscall-inline.md" = "an unlanded branch (cited by isb-eret.md)"
"docs/research/32-bit-execution-cost.md" = "Track01 archive"
"docs/x.md" = "testkit/tests fixture text"

[in_flight]                # superpowers specs/plans of work in flight: they name pages that do not exist yet; skipped
files = ["docs/superpowers/specs/2026-12-02-docs-cleanup-design.md", "docs/superpowers/plans/2026-12-02-docs-cleanup.md",
         "docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md",
         "docs/superpowers/plans/2026-12-02-test-framework-cleanup.md"]

[reason]                   # old[#anchor] = new#anchor; applied in Task 14 only
[literal]                  # exact text = replacement; applied in Task 14 only; required for code refs
[keep_old]                 # file = [old paths] the owner chose not to touch (Forced touches alternatives)
```

- `tools/docs_refs.py`:
  - `Ref(NamedTuple)`: `file: str, line: int, text: str, target: str, anchor: str | None, kind: Literal['path','link'],
    context: Literal['doc','comment','code']`.
  - `scan(root: Path) -> list[Ref]` over `git ls-files` (working tree), skipping `third_party/`, `target/`, `scratch/`,
    `docs/retired.md`, `[in_flight]` files, undecodable files. Matching: a bare `docs/[A-Za-z0-9_./#-]+` only when the preceding character is
    not `[A-Za-z0-9_./-]` (repo-root relative); `(\.\./)+docs/…` anywhere (relative to the file's folder); in `.md`
    files, `](target)` links that resolve under `docs/`. Strip trailing `.,;:)` and a `:NNN` suffix; skip a match followed
    by `*`, `<`, `{`, `?`; skip targets ending `.rst`. A path ending in `/` at a line end is a directory mention.
  - `context`: `doc` in `.md` files; `comment` when the text before the match on its line, stripped, starts with the
    file type's comment token (`#` for `.py .sh .toml` and extensionless scripts, `//`, `///`, `//!`, `/*`, `*` for
    `.rs .c .h .cpp .inc`); otherwise `code` (string literals, docstrings, help text, assertions).
  - `retired_paths(root) -> dict[str, str]`: old path → slug, parsed from `retired.md`'s `<a id>` + backticked path lines.
  - `dangling(root: Path) -> list[Ref]`: refs whose target neither exists (directories count) nor is in
    `retired_paths`, `[elsewhere]`, `[keep_old]` for that file, or — while `defer_code` — `[moved]` for a file in
    `[deferred]`; a directory is also accepted if `retired_paths` holds a page under it. Refs into
    `docs/retired.md#X` need an `<a id="X">` there.
  - `anchor_warnings(root) -> list[Ref]`: refs whose `#anchor` is missing in an existing target (GitHub heading slug or
    `<a id>`); printed by `find --anchors`, never failing (for split pages).
  - `apply(root: Path, *, phase: Literal['move','reason'], dry_run: bool) -> list[Change]`: `move` performs `[moved]`
    rows not yet done (`git mv`; inbound refs rewritten in every file not in `[deferred]`, the moved file's own relative
    links recomputed); `reason` (Task 14) applies `[literal]` then `[reason]`, then `[moved]` in `[deferred]` files.
    A `code` ref is changed only by an explicit `[literal]` row; any other `code` ref to a moved or reason path stops
    `apply` with `CodeRefs` listing them, changing nothing. Every new anchor must exist (`MissingAnchor`). Re-running is a
    no-op.
  - `retire(root: Path, olds: dict[str, tuple[str, str]], heading: str)`: appends entries under `## <heading>` and
    `git rm`s the files; `olds` maps path → (what, absorbed_by).
  - `diffcheck(root: Path) -> list[str]`: changed lines outside `docs/` (against `HEAD`) that differ in more than doc
    paths.
  - CLI: `python3 tools/docs_refs.py find [--target P ...] [--reasons] [--code] [--anchors]`, `move`, `reason [--dry-run]`,
    `retire MAP.toml`, `diffcheck`, `unmapped` (pages not linked from `docs/README.md`), `basenames` (bare basenames of
    retired/moved pages outside `docs/`, for the final list). `find --reasons` lists refs whose file ends `.toml` or whose
    line matches `(?i)expected|known.?bug|deviation|flaky|xfail|finding`.
- `retired.md` layout (exact):

```markdown
# Retired pages

Pages that left `docs/`. Every page below is in commit `ef308f6d` unless its entry names another commit:
`git show ef308f6d:<path>`. A reference to an old path in the repository stays valid while it is listed here.

## Translation
<a id="restructure-ovmf-plan-md"></a>
- `docs/restructure/ovmf-plan.md`: UEFI boot plan, stages P to 6; done in M3 (December 2, 2026). Absorbed by
  [design/boot.md](design/boot.md#uefi).
```

  Slug: drop `docs/`, lower-case, runs of `[^a-z0-9]` → `-`, strip `-`.

- [ ] **Step 1: Write the failing tool tests** (`tools/test_docs_refs.py`, each on a `git init` repo in `tmp_path`):

```python
def test_slug():  assert docs_refs.slug('docs/research/investigations/INV-03-01.md') == 'research-investigations-inv-03-01-md'
def test_bare_path_found_and_resolved(repo):            # "see docs/a.md#x." in x.py comment
    [r] = docs_refs.scan(repo); assert (r.target, r.anchor, r.context) == ('docs/a.md', 'x', 'comment')
def test_dotdot_path_resolved_from_file_dir(repo):      # c/src/t.rs: include_str!("../../docs/a.md"); s.sh: "$here/../docs/a.md"
    assert {(r.target, r.context) for r in docs_refs.scan(repo)} == {('docs/a.md', 'code')}
def test_markdown_relative_link_in_docs_resolved(repo): # docs/sub/p.md: [x](../a.md) [y](q.md#h)
    assert {r.target for r in docs_refs.scan(repo)} == {'docs/a.md', 'docs/sub/q.md'}
def test_anchor_line_suffix_and_punctuation_stripped(repo):  # "(docs/a.md:149, finding 1)", "docs/a.md."
    assert all(r.target == 'docs/a.md' for r in docs_refs.scan(repo))
def test_foreign_paths_not_matched(repo):   # https://h/docs/a.md, third_party/FEX/docs/z.md, QEMU's docs/specs/p.rst
    assert docs_refs.scan(repo) == []
def test_globs_and_placeholders_skipped(repo):  # docs/restructure/correctness-*.md, docs/<page>.md
    assert docs_refs.dangling(repo) == []
def test_retired_listed_path_accepted(repo):    # retired.md lists docs/old.md; x.rs mentions docs/old.md and docs/old/
    assert docs_refs.dangling(repo) == []
def test_unlisted_missing_path_is_dangling(repo):   # docs/olld.md (typo of a retired path)
    assert [r.target for r in docs_refs.dangling(repo)] == ['docs/olld.md']
def test_elsewhere_paths_accepted(repo):        # [elsewhere] docs/x.md; a fixture line mentions it
    assert docs_refs.dangling(repo) == []
def test_moved_old_path_accepted_only_while_deferred(repo):  # crates/a.rs and tools/b.py mention docs/t.md, moved
    assert [r.file for r in docs_refs.dangling(repo)] == ['tools/b.py']; set_defer(repo, False)
    assert {r.file for r in docs_refs.dangling(repo)} == {'crates/a.rs', 'tools/b.py'}
def test_retired_anchor_must_exist(repo):       # ref to docs/retired.md#b-md, no such id
    assert [r.anchor for r in docs_refs.dangling(repo)] == ['b-md']
def test_apply_move_rewrites_inbound_links(repo):
    docs_refs.apply(repo, phase='move', dry_run=False)
    assert '(docs/dev/testing.md#x)' in (repo / 'README.md').read_text()
def test_apply_move_rewrites_links_inside_moved_file(repo):
    docs_refs.apply(repo, phase='move', dry_run=False)
    assert '[r](../roadmap.md)' in (repo / 'docs/dev/testing.md').read_text()
def test_apply_is_idempotent(repo):
    docs_refs.apply(repo, phase='move', dry_run=False); assert docs_refs.apply(repo, phase='move', dry_run=False) == []
def test_code_ref_refused_without_row(repo):    # tests/t.py: assert 'docs/a.md' in why  ([reason] row for docs/a.md)
    with pytest.raises(docs_refs.CodeRefs): docs_refs.apply(repo, phase='reason', dry_run=False)
def test_literal_override_applied_first(repo):  # literal "docs/a.md:149, finding 1" -> "docs/b.md#x87"
    docs_refs.apply(repo, phase='reason', dry_run=False)
    assert '"x87 (docs/b.md#x87)"' in (repo / 'tests/f/family.toml').read_text()
def test_new_anchor_must_exist(repo):
    with pytest.raises(docs_refs.MissingAnchor): docs_refs.apply(repo, phase='reason', dry_run=False)
def test_retire_writes_entry_and_removes_file(repo):
    docs_refs.retire(repo, {'docs/a.md': ('A page', '')}, 'Devices')
    t = (repo / 'docs/retired.md').read_text(); assert '<a id="a-md"></a>' in t and not (repo / 'docs/a.md').exists()
def test_diffcheck_flags_non_path_change(repo): assert docs_refs.diffcheck(repo) == ['src/x.rs:2']
def test_in_flight_files_skipped_and_must_exist(repo):  # listed file with a dangling path: skipped; a listed file that is gone: error
    assert docs_refs.dangling(repo) == []; (repo / 'docs/s.md').unlink()
    assert [r.text for r in docs_refs.dangling(repo)] == ['[in_flight] docs/s.md does not exist']
```

- [ ] **Step 2:** `tools/natemu-test run tests/unit -k test_docs_refs` → FAIL (`No module named 'docs_refs'`).
- [ ] **Step 3:** Implement `tools/docs_refs.py` (interfaces above; exceptions `CodeRefs`, `MissingAnchor`).
- [ ] **Step 4:** `tools/natemu-test run tests/unit -k test_docs_refs` → PASS.
- [ ] **Step 5: The repository check.** `tools/test_docs_tree.py`:

```python
def test_no_dangling_docs_paths():
    bad = docs_refs.dangling(paths.repo_root())
    assert not bad, '\n'.join(f'{r.file}:{r.line}: {r.text}' for r in bad)
```

  The `unit` family runs every `tools/test_*.py` in every tier, so every `tools/natemu-test run` includes it.
- [ ] **Step 6: Map and pages.** Write `tools/docs_map.toml` (the `[moved]` rows of Task 1, `[deferred]`, `[elsewhere]`
  above); `docs/retired.md` with the header and the two research-reset entries under `## Superpowers` (retire them with
  `retire`, `absorbed_by` empty, "research reset plan / design of September 2, 2026; done"); `docs/README.md`: sections
  Guide, Design, Development, Work in flight, Roadmap, Retired pages, Superpowers, listing what exists now (one line each;
  `research/` and `restructure/` one line each: "being absorbed, see the clean-up plan").
- [ ] **Step 7:** `tools/natemu-test run tests/unit -k test_docs_tree` → PASS. If it lists other dangling refs, add them to
  `[elsewhere]` only when they are truly elsewhere (branch, archive, fixture); otherwise fix the reference.
- [ ] **Step 8: Show it fails.** Append `planted: docs/planted-dangling.md` to `docs/roadmap.md`; run the same command →
  FAIL listing `docs/roadmap.md:<n>: docs/planted-dangling.md`; `git checkout -- docs/roadmap.md`; re-run → PASS. Both
  last lines go in the commit message.
- [ ] **Step 9:** `tools/natemu-test run` (test-only change: new tool and tests). Expected PASS. No gate.
- [ ] **Step 10:** Independent review of the tool and tests against the Review Focus list.
- [ ] **Step 11:** Commit `tools: docs_refs and the docs-path check (unit test); docs/README.md map, retired.md, docs_map.toml`.

---

## Shared procedure for the subsystem tasks (3 to 13)

Sources of a task: the appendix rows of its bucket, except rows with fate "move work/" (moved by Task 11 after their
bucket's task has absorbed what it needs) and pages Task 13 (3b) owns. A task may add to an earlier task's design page;
it says so in its commit body.

- [ ] **S1 Ledgers.** One extraction subagent per source page (or per ~100 KB of a long page; INV-03-xx pages split by
  their `##` sections). Each returns a ledger: rows `kind | statement | source line | proposed home`, kind one of
  `fact` (true now — checked against the code it names), `ruling` (quoted verbatim, with date and attribution), `open`
  (unfinished work or exactness item), `parked` (stopped work and why), `history` (true then, not now). Ledgers are kept
  in the scratchpad.
- [ ] **S2 Code.** Read the code the page will link (named per task); where a ledger `fact` and the code disagree, the code
  wins; the row is marked.
- [ ] **S3 Write** the design page from the ledgers and the code: what is true now, code links, history only where a
  decision needs its reason. Every `fact`, `open` and `parked` row ends in a current page (`design/`, `work/`,
  `decisions.md#parked-work`) or is marked `history`; every `ruling` goes to `decisions.md` verbatim. Add the page's
  paragraph to `design/overview.md`. Reason targets for Task 14 get stable headings or `<a id>`s; add the `[reason]` /
  `[literal]` rows they need to `tools/docs_map.toml` now (`find --target <sources> --reasons` and `--code`); they are
  applied in Task 14.
- [ ] **S4 Retire and move.** `[moved]` rows + `python3 tools/docs_refs.py move`; retirements through
  `python3 tools/docs_refs.py retire MAP.toml` under `## <Subsystem>`. References to retired pages are not touched.
  Add new pages to `docs/README.md`.
- [ ] **S5 Check.** `tools/natemu-test run tests/unit -k "test_docs_tree or test_docs_refs"` → PASS;
  `python3 tools/docs_refs.py diffcheck` → empty (only `docs/` and path changes, so no gate and no affected run).
- [ ] **S6 Review.** Independent subagents on a different model. Brief: the ledgers, the retired pages
  (`git show ef308f6d:<path>`), the new page, the `retired.md` entries. They check every ledger row landed where it says,
  spot-read each source for rows the ledger missed (at least its status line, decisions and "As built" sections), and
  that the page matches the code. Tasks 3, 4 and 8 fan reviews out: one reviewer per author unit or ~100 KB of sources.
  Substantive findings fixed and re-checked (S5); uncertain pages found go to the owner list.
- [ ] **S7 Commit** `docs: design/<page>.md; <n> pages retired (<subsystem>)`; the body holds the ledgers (one line per
  row: kind, statement, home) and lists pages moved to `work/`.

Doc pages another branch lands on `main` during this work are classified like the appendix rows when this branch rebases
over them, and folded into the next fitting task. Auto-memory notes are updated in Task 17.

## Task 3 (3a): `design/decisions.md`, `design/overview.md`, the harvest

**Files:** Create `docs/design/decisions.md`, `docs/design/overview.md`, `docs/work/questions.md`. Retire only
single-home "decisions" rows: tracks 00-06, Track02/03 notes, `architecture-candidates.md`, `track-01-frame-audit.md`,
`track-03-charter-review.md`, the INV-03-01 reviews, `question-backlog.md` after its split. INV-03-01 itself,
`implementation.md`, `vm-restructure.md`, `cpu-features-plan.md` wait for Task 13.

**Interfaces:** Anchors later tasks link: `decisions.md#owner-rulings`, `#accepted-deviations`, `#cpu-profile`,
`#parked-work`, `#research-history`.

- [ ] **S1-S2 plus the harvest.** Ledgers for the retired sources and for INV-03-01 (all of it, by section: decision
  inventory, "Current design choices and evidence ownership", "Owner correction", CPU profile, CPU feature inventory, MSR
  policy). Owner rulings across the whole tree: a ruling ledger from every page with a match of
  `git grep -niE "owner|\(owner" -- docs AGENTS.md` (wider than "owner decision": also "the owner asked", "at the
  owner's request", "owner, Nov"), one agent per page with matches.
- [ ] **S3.** `decisions.md` sections: **Owner rulings** (every ruling still in force, verbatim in quotation marks,
  `(owner, <Month D, YYYY>)`, source as a `retired.md` link or page link; grouped by subsystem; overruled ones under their
  replacement); **Accepted deviations from x86** (rule, where tested, ruling); **CPU profile** (CPUID leaves, MSRs,
  MCE/MCA, checked against the CPUID and MSR code); **Parked work** (open-ended list, filled from every task's `parked`
  rows: at least retention, compile-ahead, bigger units, carry hot set / flush policy, indirect cache, return
  prediction, PIC stage 4, split-check step B, trip-cost 1.3, 3 and 5, relink, 32-bit `rep movsd`); **Research
  history** (five lines). `overview.md`: one paragraph per subsystem, each linking its page as it lands.
  `work/questions.md`: the backlog's open rows with ids.
- [ ] **S4-S7.**

## Task 4: `design/translation.md` (one commit, five author units)

**Files:** Create `docs/design/translation.md`; move `docs/research/specs/arm64-execution-abi.md` →
`docs/design/arm64-execution-abi.md` (its status line says which parts `crates/abi` implements); retire the
"translation" rows with fate "retire".

**Author units** (each its own ledgers and section, one author each, assembled into one page and one commit):
- **4a FEX, fexc, admission:** compile server, per-request cost (summarise; the method page moves to `dev/` in Task 11),
  the code-shape check, precise faults and no-stop handling. Code: `tools/fexc/`, `crates/host/src/admission/`.
- **4b The unified code store and dispatch:** R1-R7, one copy for all vCPUs, kill on write, guard A, links in shared
  code, caps of the answer map and compile cache, the hashed L1 index, fast miss. Code: `crates/runtime/src/`,
  `crates/host/src/execution.rs`, `crates/host/src/compile_cache.rs`.
- **4c Generated code paths:** layout, the resident trip and the `eret` as context synchronisation, REP strings, gathers,
  page-crossing stores, indirect branches (what is built; what was reverted → `decisions.md#parked-work`).
- **4d 32-bit code:** compatibility mode, FS/GS limits, reuse and PIC for 32-bit (the M2 pages).
- **4e Correctness passes and U-records:** what each correctness pass and U step established that is still true; open
  items to `work/` or the page's "Open".

- [ ] **S1-S7** per unit for S1-S3; S4-S7 once. Fan-out review (one reviewer per unit).

## Task 5: `design/memory.md`

**Files:** Create `docs/design/memory.md`; retire the "memory" rows.

**Required sections:** shadow paging and the fault path (fault-around, writable drop, the #PF walk of current blocks);
page currency; PCID and INVPCID on Arm ASIDs (stages 1-3 as landed, check mode, the per-PCID code TLB) — read the design
with `git show pcid-design-2:docs/restructure/pcid-design.md` (an unlanded branch, not Track01) as a source; mapped device
memory; open exactness items (#PF and fractured large-page shadows, SDM 4.10.2.3, unverified). Code:
`crates/runtime/src/` shadow and PCID modules, `crates/abi/src/shadow.rs`. The code comments citing `pcid-design.md` stay
(accepted via `[elsewhere]`); a `[reason]` row re-points them to `docs/design/memory.md#pcid` in Task 14.

- [ ] **S1-S7.**

## Task 6: `design/interrupts-smp.md`

**Files:** Create the page; retire the "interrupts/SMP" rows; `capacity.md`'s installer-boot cost follow-up becomes a line
in `docs/work/questions.md`.

**Required sections:** the interrupt controller (`hv_gic_*`, local APIC, IPIs); asynchronous interrupts at instruction
boundaries; INIT and SIPI in the resident; vCPU limits and capacity; memory ordering (TSO, litmus results, the M1
efficiency-core caveat); locks at 4 vCPUs.

- [ ] **S1-S7.**

## Task 7: `design/interpreter.md`

**Files:** Create the page; retire the "interpreter" rows with fate "retire" (`interp-cases.md` and `real-code-suites.md`
are live contracts: they move whole to `dev/` in this task, `[moved]` rows).

**Required sections:** what is interpreted and why (roadmap, "How performance is handled"); its place in the resident and
the mode transitions; links to `dev/interp-cases.md` and `dev/real-code-suites.md`.

- [ ] **S1-S7.**

## Task 8: `design/devices.md`

**Files:** Create the page; retire the "devices" rows (`m1-config-and-qcow2-design.md`: user parts checked against
`guide/configuration.md` first; a missing user fact is noted for the parallel plan's owner, not edited here).

**Required sections:** PCI (mechanism #1, multi-BAR multi-function, message interrupts, the 256 MiB window and its
`vram_mib` limit); virtio over PCI and MMIO, the device interface, copy-first I/O and the open windowless-copy race;
block (raw, qcow2 per `crates/qcow/README.md`), network (slirp, forwarding), console, rng; Bochs display and mapped
framebuffer; PS/2, pvpanic, SMBIOS; control API internals; flushes (`fsync`, `F_FULLFSYNC`). Fan-out review.

- [ ] **S1-S7.**

## Task 9: `design/boot.md`, `guide/uefi-and-installers.md`, the pin

**Files:** Create both pages; modify `tests/io/run_io5.py:98`; delete `tools/correctness/vm.sh` and
`tools/correctness/campaign.sh` (its only caller; no other caller of either: `git grep -n 'vm\.sh\|campaign\.sh'`), and
the `vm.sh` mention in `tools/correctness/boot.py:7`'s docstring; retire the "boot" rows.

- [ ] **Step 1 (before retiring `boot-handoff.md`).** In `tests/io/run_io5.py` replace the regex read of the doc with a
  constant `FEXC_PIN = 'fexc-ac479dd-20261119/obj/fexc'` (the value at `boot-handoff.md:106`; not in `tools/raw_root.py`,
  which generators import) and `FEXC = RAW_ROOT / FEXC_PIN`. Verify under the framework:
  `tools/natemu-test run tests/bench -k io5 --collect-only` (imports `run_io5` without starting a VM); expected: collects,
  no error. Then the affected tier at S5.
- [ ] **S1-S7.** boot.md sections: direct Linux (bzImage, Multiboot) and firmware mode, the firmware's AP part, UEFI with
  stock OVMF and `[boot.uefi]`, persistent variables (flushed at stop), distributions that boot and the fixes that made
  them, what M3 left for M4. `guide/uefi-and-installers.md`: what a user runs to boot an installer and install to a disk,
  what they see, and one sentence on how long it takes citing the case (`fw-install-debian-natemu`) and machine; the QEMU
  comparison stays in the retired page. S5 here also runs `tools/natemu-test run` (affected tier: a test script changed).

## Task 10: `design/floating-point.md` and `guide/floating-point.md`

**Files:** Split `docs/floating-point.md`; modify `tests/lib/test_fp_deviations.py:10,23` to read
`docs/design/floating-point.md`; retire the "floating point" rows.

- [ ] **S1-S3.** The design page keeps the heading `## Fast mode on a Mac without FEAT_AFP` verbatim with its
  `- \`class\`: description` list directly under it (`readme_list()` splits on it), and names every class in
  `dev.X87_OTHER`; it keeps `## x87 deviations on every Mac: registers hold doubles (\`x87-doubles\`, both modes)` (the
  anchor Task 14's 859 notes in `tests/correctness/family.toml` will cite, via ten `[literal]` rows dropping ", finding
  1" and line numbers); "Open": musl's 32-bit maths under the 64-bit x87 path, x87 64-bit integer copies (links
  `work/m2-x87-int64-survey.md`). The guide page: the two modes, how to choose, what each costs. `docs/floating-point.md`
  is `[moved]` to the guide page; refs that cite the deviation list get `[reason]`/`[literal]` rows to the design page.
  `find --anchors` after the split lists anchors that now live on the other half; fix each.
- [ ] **S4-S7.** S5 also: `tools/natemu-test run tests/unit -k test_fp_deviations` → PASS.

## Task 11: Development pages and `work/`

**Files:** Create `docs/dev/workflow.md`; `[moved]`: `research/templates/*` → `dev/templates/`, `retrospectives/*` →
`dev/retrospectives/`, `el0-sampler-plan.md` → `dev/el0-sampler.md`, `fexc-compile-cost.md` → `dev/fexc-compile-cost.md`,
`u-baselines.md` → `dev/u-baselines.md`, every "move work/" row → `docs/work/`; split
`research/notes/2026-11-test-migration-findings.md` (open bugs → `work/` or a design page's "Open"; reference facts →
`dev/workflow.md`); retire the "dev" rows with fate "retire".

- [ ] **S1-S7.** `workflow.md`: how a plan is written and reviewed (a different model reviews and proposes alternatives;
  only substantive findings block); findings records (numbers cite case and machine; experiments labelled); where pages
  go (`design/`, `work/`, `retired.md`); what still applies of `research/README.md` ("Review practice", "Evidence and
  direct references", "Identifiers"). `docs/README.md` "Work in flight" lists each `work/` page with its flag.

## Task 12: Remaining `guide/` pages

**Files:** `[moved]` `viewer.md` → `guide/viewer.md`, `control-api.md` → `guide/control-api.md`; create
`guide/performance.md` (performance and mitigations as a user meets them, from today's README and
`dev/benchmarks.md#cpu-vulnerability-mitigations`; no new numbers). Their `crates/` references wait for Task 14 (deferred).

- [ ] **S4-S7** (no ledgers: no retirements).

## Task 13 (3b): INV-03-01, INV-03-03, INV-03-04 and the restructure-era direction pages

**Files:** Retire `research/investigations/INV-03-01.md`, `INV-03-03.md`, `INV-03-04.md`, `implementation.md`,
`vm-restructure.md`, `cpu-features-plan.md` (their ledgers from Tasks 3, 5, 8 are re-checked against the design pages
that now exist; rows without a home are added to the right page).

- [ ] **S1 (re-check of earlier ledgers), S3-S7.** Fan-out review per page.

## Task 14: Code references (one commit, after all design pages)

**Files:** every file outside `docs/` with a `[reason]`, `[literal]` or deferred `[moved]` reference; the six testkit
assertions (Review Focus 3); `experiments/track01/run_check.py:308` and `source/run.py:257` (probe `docs/README.md`
instead of `docs/research/README.md`); `tools/docs_map.toml` (`defer_code = false`).

- [ ] **Step 1:** Re-run "Forced touches" grep; ask nothing, but if the owner chose `[keep_old]` alternatives, add those
  rows first.
- [ ] **Step 2:** `python3 tools/docs_refs.py reason --dry-run`; expected: no `CodeRefs`, no `MissingAnchor`; each listed
  `code` ref has a `[literal]` row (testkit assertions, run_io5-style string reads, help text).
- [ ] **Step 3:** `python3 tools/docs_refs.py reason`; set `defer_code = false`.
- [ ] **Step 4:** `tools/natemu-test run tests/unit -k "test_docs_tree or test_docs_refs"` → PASS;
  `tools/natemu-test -m pytest testkit/tests -q` → PASS; `python3 -m py_compile experiments/track01/run_check.py experiments/track01/source/run.py`.
- [ ] **Step 5:** `tools/natemu-test check-lock` for every family (`for d in tests/*/; do tools/natemu-test check-lock $d; done`);
  re-lock what it reports (programs/fp locks need `NATEMU_X86_HOST`); then `tools/natemu-test run` (affected tier).
  Expected: PASS; the commit body lists what was rebuilt or re-locked (bench image, `i386` recipe, natemu).
- [ ] **Step 6:** Independent review: every reason reference reads correctly at its new anchor (sample 20 of the 859, all
  others by group); commit `docs refs: expected-failure, deviation and moved-page references to the design pages`.

## Task 15: `README.md`

- [ ] **Step 1.** Correct M3: installer ISOs tested (cases `fw-install-{debian,fedora}-natemu`), UEFI variables persist
  (`[boot.uefi]`); claims from `guide/uefi-and-installers.md`, `design/boot.md` or named cases; no new runs.
- [ ] **Step 2.** Shrink to what a newcomer runs and sees; detail to `guide/` pages; AGENTS.md README rules.
- [ ] **Step 3.** S5; review by a reader told to act as a newcomer and list any sentence they could not act on; commit.

## Task 16: `AGENTS.md` routing

- [ ] **Step 1.** Routing: read `docs/README.md`; the subsystem's `docs/design/` page and `docs/design/decisions.md`;
  `docs/dev/testing.md` before testing; `docs/dev/workflow.md` for plans and reviews; `docs/work/` for what is in
  flight. Keep the review paragraph and the git-history rule, adding: "a page `docs/retired.md` lists may be read with
  `git show` when a reference leads there".
- [ ] **Step 2.** Every other line unchanged except paths (diff check). "Older pages under `docs/restructure/` …
  ([docs/restructure/README.md](…))": the words stay, the path becomes `docs/retired.md` (named in the commit message).
- [ ] **Step 3.** S5, review (rules word for word), commit.

## Task 17: Empty `research/` and `restructure/`; retire this spec and plan; base-commit rule; memory notes

- [ ] **Step 1.** `git ls-files docs/research docs/restructure` → empty; `python3 tools/docs_refs.py unmapped` → empty.
- [ ] **Step 2.** Retire this spec and plan (`## Superpowers`) and remove both from `[in_flight]`; the test-framework
  clean-up rows leave `[in_flight]` when that work retires its own spec and plan.
- [ ] **Step 3.** Base-commit rule, at landing: `mb=$(git merge-base main HEAD)`; for each path in `retired.md`,
  `git diff --quiet ef308f6d $mb -- <path>`; a page that differs gets `Last commit holding it: <mb>` in its entry.
- [ ] **Step 4.** `python3 tools/docs_refs.py basenames` → the bare-basename mentions outside `docs/`; listed once in the
  PR for the owner (not rewritten).
- [ ] **Step 5.** Update auto-memory notes under `~/.claude/projects/-Users-liaozhiping-Documents-codex-natemu/memory/`
  that cite moved or retired paths.
- [ ] **Step 6.** Owner list in the PR and in chat: the `work/` pages flagged uncertain, the reviewers' additions, the
  "Open calls" below, the basename list.
- [ ] **Step 7.** `tools/natemu-test run tests/unit -k test_docs_tree` → PASS; commit; land by fast-forward.

---

## Open calls for the owner (none blocks the work)

1. Uncertain pages go to `work/` with a flag: `contracts.md`, `correctness-backlog.md`, `flag-words-plan.md`,
   `programs.md`, `shadow-fault-cost.md`, `amx-sme-avx-candidates.md`, `flush-policy-plan.md`, `frame-keyed-plan.md`,
   `root-retention-plan.md`, `m2-x87-int64-survey.md`; `arm64-execution-abi.md` moves to `design/` though it says
   "provisional draft 0".
2. Forced touches of the bench image (four `el0-sampler-plan.md` comments) and `tools/reference/crosscheck.py`: rewrite
   in Task 14 (bench image rebuild, possible re-lock) or keep the old paths (`[keep_old]`).
3. `tools/correctness/vm.sh` and `campaign.sh` are deleted (no caller).
4. The check skips in-flight superpowers specs and plans (`[in_flight]`), which name pages they will create; the
   spec's check skips only `retired.md`.
5. References to pages that exist only on unlanded branches, the Track01 archive and the `docs/x.md` fixtures are
   accepted through `[elsewhere]` rather than edited.

## Appendix: inventory of `docs/` (December 2, 2026, 206 files)

Totals: retire 167; move to `dev/` 13, `guide/` 3, `design/` 1, `work/` 11; split 5 (`floating-point.md` guide+design,
`ovmf-installers.md` guide+retire, `question-backlog.md` work+retire, `2026-11-test-migration-findings.md` dev+work,
`capacity.md` retire+work line); keep 6 (`roadmap.md`, `retire-natemu-raw` plan, the test-framework clean-up spec and
plan, this spec and this plan — the last two retired in Task 17). Uncertain: 11 (marked; all in `work/` or `design/`).
By bucket: translation 69, dev 42, decisions 20, devices 19, memory 19, interrupts/SMP 11, boot 9, floating point 7,
interpreter 6, guide 3.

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
| `research/templates/critique.md` | dev | move dev/templates/ | research template |
| `research/templates/investigation.md` | dev | move dev/templates/ | research template |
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
