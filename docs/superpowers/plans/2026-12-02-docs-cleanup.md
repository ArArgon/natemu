# Docs Clean-up Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Reorganise `docs/` into `guide/ design/ dev/ work/ roadmap.md retired.md`, retire every obsolete page after a
current page absorbs what is still true, and keep every reference in the repository resolving, checked by a test.

**Architecture:** One small tool, `tools/docs_refs.py`, finds every reference to a `docs/` path in tracked files, applies
a per-task map (moves, retirements, reason overrides) and writes `docs/retired.md` entries; a `static` family case runs
its dangling-path check through `tools/natemu-test`. Then one commit per subsystem: write the `design/` page from the
current code and its source pages, retire the sources through the tool, review, commit. Entry points (`README.md`,
`AGENTS.md`) come last; the final task leaves `docs/research/` and `docs/restructure/` empty.

**Tech Stack:** Python 3.11+ standard library (`tomllib`, `re`, `subprocess`), git, Markdown, the testkit framework
(`tools/natemu-test`, `tests/static/family.toml`, the `unit` family's pytest suite).

**Spec:** `docs/superpowers/specs/2026-12-02-docs-cleanup-design.md` (its "Settled after the builder check" section is
binding).

## Global Constraints

- Structure, exactly: `docs/README.md` (the map: every page, one line each), `guide/`, `design/`, `dev/`, `work/`,
  `roadmap.md`, `retired.md`, `superpowers/`. No other new top-level folder ("A new top-level folder of 'misc' or 'notes'
  that recreates the mess" is an anti-goal).
- A page is retired only "after anything still true in it has been absorbed by a current page". "When unsure whether a
  page is still used, it stays and the uncertainty is listed for the owner" (here: it moves to `work/` and is flagged).
- `retired.md` lists each deleted page: "its old path, one line on what it was, and the last commit that holds it
  (`git show <commit>:<path>`)" — the last commit on `main` that holds it, "i.e. the parent of the commit that deletes it
  as it lands"; checked once more just before landing; landing is by fast-forward.
- References: "by default a reference to a retired page becomes a reference to its `retired.md` entry"
  (`docs/retired.md#<old-path-slug>`). "A reference whose reason matters to the reader (an expected failure, a known bug,
  a deviation, a `family.toml` note) points at the current page that absorbed the fact, which is written first."
- Every path is rewritten "in the same change that moves or deletes its target". Each subsystem is one commit, and each
  commit leaves the reference check passing.
- The reference check "scans tracked files outside `third_party/`, `target/` and `scratch/`; it strips `#anchors`,
  accepts directory paths that exist, and skips `docs/retired.md`". It is a new test: shown to fail on a planted dangling
  path, then re-run. A docs-only change otherwise needs no gate.
- "Two links" (every current fact reachable from `docs/README.md` in at most two links) and "one home" are review
  criteria, not tests.
- `decisions.md`: "owner rulings are quoted with their date and attribution, not reworded".
- Research templates move to `dev/`, the ARM64 execution ABI spec to `design/`; the question backlog's open items go to
  `work/`, the rest is retired. `docs/retrospectives/` keeps its README under `dev/`.
- `AGENTS.md`: only its routing section and paths change; its rules stay word for word. Only `README.md` shrinks; README
  claims come from current docs and framework cases, no new runs.
- `roadmap.md` stays where it is; only its links change.
- The docs moves of `testing.md` land before the parallel test-framework clean-up edits it. The parallel plan changes the
  content of `docs/configuration.md` and `docs/testing.md`; this plan only moves them (`configuration.md` → `guide/`,
  `testing.md` and `benchmarks.md` → `dev/`) and fixes links.
- Non-goals: no rewriting of code comments beyond their doc references; no new documentation of undocumented features.
- AGENTS.md testing rules apply: tests only through `tools/natemu-test`; never start VMs outside it; never read test inputs
  from `natemu-raw`. Do not read git history for Track01 material; `git show` of a page `retired.md` lists is allowed.
- Every task's review is by an independent subagent on a different model from the author; only substantive defects
  block (absorption gaps, references that lose meaning, wrong facts), editorial points are fixed directly.

## Review Focus

1. **A file that reads a doc at run time** (`include_str!` in `crates/cli/src/config/tests.rs`, `tests/lib/test_fp_deviations.py`,
   the `F=` pin read from `boot-handoff.md` by `tests/io/run_io5.py` and `tools/correctness/vm.sh`): a move must keep
   these working, not just textually resolved. Tasks 2, 9 and 10 re-run or check each; Task 1's scanner resolves
   `../`-relative paths from the file's own folder (`test_dotdot_path_resolved_from_file_dir`).
2. **A moved page's own outgoing relative links** (`[roadmap](roadmap.md)` inside `testing.md` must become
   `../roadmap.md` in `dev/testing.md`): Task 1 `test_apply_move_rewrites_links_inside_moved_file`.
3. **A reason reference silently pointed at `retired.md`** (859 expected-failure notes in `tests/correctness/family.toml`
   cite `correctness-userspace.md, finding 1`; a dangling-free tree would hide that they lost their reason): Task 1
   `test_reason_ref_to_retired_refused_without_override` and `test_literal_override_applied_first`.
4. **Text that only looks like a docs path** (QEMU's `docs/specs/pvpanic.rst`, URLs, `third_party/FEX/docs/…`, globs like
   `docs/restructure/correctness-*.md`, fixtures such as `docs/x.md`): Task 1
   `test_foreign_paths_not_matched` and `test_globs_and_placeholders_skipped`.
5. **A mistyped retired slug or override anchor** (a reference that resolves to `docs/retired.md` but to no entry): Task 1
   `test_missing_retired_anchor_is_dangling` and `test_override_anchor_must_exist`.

---

## Task 1: The reference tool, the check case, the map and `retired.md`

**Files:**
- Create: `tools/docs_refs.py`, `tools/test_docs_refs.py`, `tests/static/check_docs_refs.py`, `docs/README.md`,
  `docs/retired.md`
- Modify: `tests/static/family.toml` (new case), `testkit/tests/test_campaign_harness.py` (three `docs/x.md` fixture
  strings → `docs/roadmap.md`), the files holding today's dangling references (list in Step 7)
- Delete (retire): `docs/superpowers/plans/2026-09-02-research-reset.md`,
  `docs/superpowers/specs/2026-09-02-research-reset-design.md` (finished September 2; they hold Track01-era dangling paths)

**Interfaces:**
- Produces (`tools/docs_refs.py`; `tools/` is on every test script's import path through `tests/lib/testenv.py`):
  - `Ref(NamedTuple)`: `file: str, line: int, text: str, target: str, anchor: str | None, kind: Literal['path', 'link']`
    (`target` repo-relative, anchor and `:NNN` line suffix stripped, `text` the exact matched characters).
  - `slug(old: str) -> str`: drop `docs/`, lower-case, every run of `[^a-z0-9]` → `-`, strip `-`.
    `slug('docs/restructure/ovmf-plan.md') == 'restructure-ovmf-plan-md'`.
  - `scan(root: Path) -> list[Ref]` over `git ls-files` (working-tree content), skipping prefixes `third_party/`,
    `target/`, `scratch/`, the file `docs/retired.md`, files in `IN_FLIGHT`, and undecodable files.
  - `IN_FLIGHT: tuple[str, ...]`: superpowers specs and plans of work in flight that name pages they will create —
    initially `docs/superpowers/specs/2026-12-02-docs-cleanup-design.md`, `docs/superpowers/plans/2026-12-02-docs-cleanup.md`,
    `docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md` (and that work's plan once it exists).
  - `dangling(root: Path) -> list[Ref]`: refs whose target does not exist (a directory counts if it exists), plus refs to
    `docs/retired.md#X` with no `<a id="X"></a>` in `retired.md`.
  - `is_reason(ref: Ref) -> bool`: the file ends in `.toml`, or its line matches
    `(?i)expected|known.?bug|deviation|flaky|xfail|finding`.
  - `apply(root: Path, plan: Map, *, dry_run: bool) -> list[Change]`; `Map` is loaded from TOML (format below).
  - `diffcheck(root: Path) -> list[str]`: changed lines (against `HEAD`) outside `docs/` whose difference is not only
    in doc paths or `docs/retired.md#…` slugs; empty means "comments and paths only".
  - `verify_retired(root: Path) -> list[str]`: per `retired.md` entry, its commit holds the old path
    (`git cat-file -e <commit>:<path>`), the commit is an ancestor of `HEAD`, and its "Absorbed by" target exists.
  - `refresh_retired(root: Path) -> int`: rewrites each entry's commit to the parent of the commit on this branch that
    deleted the path (`git log --diff-filter=D -1 --format=%H -- <path>`), for use after a rebase.
  - `unmapped(root: Path) -> list[str]`: `docs/**/*.md` pages not linked from `docs/README.md` (a review aid, not a test).
  - CLI: `python3 tools/docs_refs.py find [--target PATH ...] [--reasons]`, `apply MAP.toml [--dry-run]`, `check`,
    `diffcheck`, `verify-retired`, `refresh-retired`, `unmapped`. `check` exits 1 when `dangling()` is non-empty.
- Map format (written per task in the scratchpad, never committed; its content survives in `retired.md`):

```toml
[moved]                                   # git mv; inbound refs rewritten, anchors kept; the moved file's own links recomputed
"docs/testing.md" = "docs/dev/testing.md"

[retired."docs/restructure/ovmf-plan.md"] # git rm; entry appended to retired.md with `git rev-parse HEAD`
what = "UEFI boot plan, stages P to 6; done in M3 (December 2, 2026)"
absorbed_by = "docs/design/boot.md#uefi"  # "" when nothing current absorbs it

[reason]                                  # where a reason ref goes instead of retired.md; key old[#anchor]
"docs/restructure/io-plan.md" = "docs/design/devices.md#copy-first-virtio"

[literal]                                 # exact text replacements, applied before every other rule
"docs/restructure/correctness-userspace.md:149, finding 1" = "docs/design/floating-point.md#x87-registers-hold-doubles"
```

- Matching rules (`scan`): a bare `docs/[A-Za-z0-9_./#-]+` counts only when the character before it is not
  `[A-Za-z0-9_./-]` (so URLs, `third_party/FEX/docs/…` and `$here/docs` style prefixes are excluded) and is resolved from
  the repository root; `(\.\./)+docs/…` counts anywhere and is resolved from the file's folder; in `.md` files a link
  `](target)` that is not a URL, not absolute and not `#…` counts when it resolves under `docs/`. Trailing `.,;:)` and a
  `:NNN` line suffix are stripped; a match followed by `*`, `<`, `{` or `?` is skipped (glob or placeholder); a target
  ending in `.rst` is skipped (no natemu page is reStructuredText; QEMU's are).
- `apply` rules: a `[literal]` key replaces exactly; a ref to a moved page gets the new path (relative links recomputed
  from the referring file); a ref to a retired page gets the `[reason]` target when one is given for `old#anchor` or
  `old`, else `docs/retired.md#<slug>` — but a ref with `is_reason()` true and no `[reason]`/`[literal]` rule makes
  `apply` stop and list it, changing nothing. Every `[reason]`/`[literal]`/`absorbed_by` anchor must exist in its target
  page (a GitHub heading slug or an `<a id>`), or `apply` stops. Rewritten bare paths keep their form (repo-root or
  `../`-relative) and drop the `:NNN` suffix.
- `retired.md` entry format (exact; entries sorted by old path inside the subsystem heading they were retired under):

```markdown
<a id="restructure-ovmf-plan-md"></a>
- `docs/restructure/ovmf-plan.md`: UEFI boot plan, stages P to 6; done in M3 (December 2, 2026). Absorbed by
  [design/boot.md](design/boot.md#uefi). Last commit holding it: `1fb0a85e` (`git show 1fb0a85e:docs/restructure/ovmf-plan.md`).
```

- [ ] **Step 1: Write the failing unit tests in `tools/test_docs_refs.py`**

Each test builds a throw-away git repository in `tmp_path` (`git init`, files, one commit) and calls the module.

```python
def test_slug():
    assert docs_refs.slug('docs/restructure/ovmf-plan.md') == 'restructure-ovmf-plan-md'
    assert docs_refs.slug('docs/research/investigations/INV-03-01.md') == 'research-investigations-inv-03-01-md'

def test_bare_path_found_and_resolved(repo):          # 'see docs/a.md#x.' in src/x.rs, docs/a.md exists
    [r] = docs_refs.scan(repo); assert (r.target, r.anchor, r.kind) == ('docs/a.md', 'x', 'path')

def test_dotdot_path_resolved_from_file_dir(repo):    # crates/c/src/t.rs: include_str!("../../../docs/a.md");
    [r] = docs_refs.scan(repo); assert r.target == 'docs/a.md'          # tools/s.sh: "$here/../docs/a.md" likewise

def test_markdown_relative_link_in_docs_resolved(repo):   # docs/sub/p.md: [x](../a.md) and [y](q.md#h)
    assert {r.target for r in docs_refs.scan(repo)} == {'docs/a.md', 'docs/sub/q.md'}

def test_anchor_line_suffix_and_punctuation_stripped(repo):  # "(docs/a.md:149, finding 1)" and "docs/a.md."
    assert all(r.target == 'docs/a.md' for r in docs_refs.scan(repo))

def test_foreign_paths_not_matched(repo):   # https://h/docs/a.md, third_party/FEX/docs/z.md, QEMU's docs/specs/p.rst, x/docs/z.md
    assert docs_refs.scan(repo) == []

def test_globs_and_placeholders_skipped(repo):  # docs/restructure/correctness-*.md, docs/<page>.md, docs/{a,b}.md
    assert docs_refs.dangling(repo) == []

def test_excluded_trees_retired_and_in_flight_skipped(repo):  # missing paths only under third_party/, target/, scratch/, docs/retired.md
    assert docs_refs.dangling(repo) == []

def test_directory_path_accepted(repo):   # "docs/guide/" with docs/guide/a.md present; "docs/nothere/" absent
    assert [r.target for r in docs_refs.dangling(repo)] == ['docs/nothere']

def test_missing_retired_anchor_is_dangling(repo):  # docs/retired.md has <a id="a-md"></a>; refs to #a-md and #b-md
    assert [r.anchor for r in docs_refs.dangling(repo)] == ['b-md']

def test_apply_move_rewrites_inbound_links(repo):   # README.md: [t](docs/testing.md#x); map moved docs/testing.md -> docs/dev/testing.md
    docs_refs.apply(repo, m, dry_run=False)
    assert '(docs/dev/testing.md#x)' in (repo / 'README.md').read_text() and (repo / 'docs/dev/testing.md').exists()

def test_apply_move_rewrites_links_inside_moved_file(repo):  # docs/testing.md holds [r](roadmap.md)
    docs_refs.apply(repo, m, dry_run=False)
    assert '[r](../roadmap.md)' in (repo / 'docs/dev/testing.md').read_text()

def test_apply_retire_writes_entry_with_head_hash(repo):
    head = git(repo, 'rev-parse', '--short=8', 'HEAD'); docs_refs.apply(repo, m_retire_a, dry_run=False)
    text = (repo / 'docs/retired.md').read_text()
    assert '<a id="a-md"></a>' in text and f'git show {head}:docs/a.md' in text and not (repo / 'docs/a.md').exists()
    assert 'docs/retired.md#a-md' in (repo / 'src/x.rs').read_text()

def test_reason_ref_to_retired_refused_without_override(repo):  # tests/f/family.toml: note = "x87 (docs/a.md)"
    with pytest.raises(docs_refs.ReasonRefs) as e: docs_refs.apply(repo, m_retire_a, dry_run=False)
    assert 'tests/f/family.toml' in str(e.value) and (repo / 'docs/a.md').exists()      # nothing changed

def test_literal_override_applied_first(repo):  # literal "docs/a.md:149, finding 1" -> "docs/b.md#x87"
    docs_refs.apply(repo, m_literal, dry_run=False)
    assert '"x87 (docs/b.md#x87)"' in (repo / 'tests/f/family.toml').read_text()

def test_override_anchor_must_exist(repo):  # reason target docs/b.md#nope, b.md has no such heading
    with pytest.raises(docs_refs.MissingAnchor): docs_refs.apply(repo, m_bad_anchor, dry_run=False)

def test_diffcheck_flags_non_path_change(repo):  # one line changes a path only, another also changes a word
    assert docs_refs.diffcheck(repo) == ['src/x.rs:2']

def test_verify_retired_detects_wrong_hash(repo):  # entry names a commit that does not hold the path
    assert docs_refs.verify_retired(repo) == ['docs/a.md: 0000000 does not hold it']

def test_in_flight_entries_exist():   # real repository: every IN_FLIGHT path exists, so the list cannot rot
    assert all((paths_root / p).exists() for p in docs_refs.IN_FLIGHT)
```

- [ ] **Step 2: Run them through the framework; expect failure**

Run: `tools/natemu-test run tests/unit -k test_docs_refs`
Expected: FAIL, `ModuleNotFoundError: No module named 'docs_refs'`.

- [ ] **Step 3: Implement `tools/docs_refs.py`** with the interfaces above. `apply` stages its moves and deletions with
  `git mv` / `git rm` so the commit records renames; `ReasonRefs` and `MissingAnchor` are its two exception classes.

- [ ] **Step 4: Run the unit tests; expect pass**

Run: `tools/natemu-test run tests/unit -k test_docs_refs`
Expected: PASS, every test above.

- [ ] **Step 5: Add the check runner and its case**

`tests/static/check_docs_refs.py`: starts with the `testenv` import line of its neighbours, calls
`testenv.require_framework(__file__)` first under `if __name__ == '__main__':`, then prints each `dangling()` ref as
`<file>:<line>: <text> -> <target>[#anchor] does not exist` and exits 1 if any, else prints `docs-refs: N references, 0
dangling` and exits 0. Case in `tests/static/family.toml`, in the `static` suite after `barriers`:

```toml
# Every docs/ path a tracked file mentions exists (tools/docs_refs.py; docs/retired.md lists the pages that left).
[suite.cases."docs-refs"]
argv = ["tests/static/check_docs_refs.py"]
smoke = true
```

`smoke = true` puts it in every `tools/natemu-test run`, docs-only changes included.

- [ ] **Step 6: Write `docs/retired.md` and `docs/README.md`**

`retired.md`: a three-line intro (what the page is; `git show <commit>:<path>` reads a retired page; entries are grouped
by the subsystem commit that retired them), then one `## <subsystem>` heading per later task, empty until filled.
`README.md` (the map): sections Guide, Design, Development, Work in flight, Roadmap, Retired pages, Superpowers; for
now it lists the existing top-level pages under their future section and one line each for `research/` and
`restructure/` ("being absorbed; see the clean-up plan"). Each later task adds its pages, one line each.

- [ ] **Step 7: Fix today's dangling references so the check can pass**

Run `python3 tools/docs_refs.py check` and resolve each listed ref; known today:
- pages on unlanded branches (`docs/restructure/pcid-design.md` ×21 in `crates/abi`, `crates/host`, `crates/runtime`,
  `testkit/artifacts.py`, `tests/bench/family.toml` and the `pcid-stage*.md` links; `lazy-exceptions.md`,
  `measurement-ground-truth.md`, `speedometer-critical-path.md`, `syscall-inline.md`): rewrite as plain text
  "`pcid-design.md` on branch `pcid-design-2`" (basename, branch named; no `docs/` prefix, no link). Task 5 re-points the
  PCID ones to `design/memory.md`.
- `testkit/tests/test_campaign_harness.py` lines 217, 270, 294: `docs/x.md` → `docs/roadmap.md` (fixture text only).
- `docs/restructure/m2-32bit-design.md`: `docs/research/32-bit-execution-cost.md` → plain text "(a Track01 note, retired)".
- `docs/research/reviews/INV-03-03-findings.md`: link `../investigations/INV-01-30.md:480` → `../investigations/INV-01-30.md`.
- the two research-reset files: retire them with a map (`[retired]` each, `absorbed_by = ""`, `what` = "research reset
  plan / design of September 2, 2026; done") via `python3 tools/docs_refs.py apply MAP.toml`.

- [ ] **Step 8: Run the case; expect pass**

Run: `tools/natemu-test run tests/static -k docs-refs`
Expected: PASS, `docs-refs: N references, 0 dangling`.

- [ ] **Step 9: Show the case fails on a planted dangling path, then re-run**

Append the line `planted: docs/planted-dangling.md` to the end of `docs/roadmap.md` (tracked, untouched by this task),
run `tools/natemu-test run tests/static -k docs-refs`: Expected FAIL listing
`docs/roadmap.md:<n>: docs/planted-dangling.md -> docs/planted-dangling.md does not exist`. Then
`git checkout -- docs/roadmap.md`, re-run: PASS. Record both outputs' last lines in the commit message.

- [ ] **Step 10: Run what the change concerns**

Run: `tools/natemu-test run` (a test-only change: the new case and unit file, the changed fixture; `tools/**` selects the
`static` family) and `tools/natemu-test -m pytest testkit/tests/test_campaign_harness.py -q`.
Expected: both PASS. No gate (test-only change, per `docs/testing.md`).

- [ ] **Step 11: Independent review** of `tools/docs_refs.py`, the tests and the case by a reviewer on a different model:
  scanner rules against the Review Focus list; that the check cannot pass with a dangling path. Fix substantive findings.

- [ ] **Step 12: Commit**

```bash
git add tools/docs_refs.py tools/test_docs_refs.py tests/static/check_docs_refs.py tests/static/family.toml \
  testkit/tests/test_campaign_harness.py docs crates testkit tests
git commit  # "docs: reference check (static case docs-refs), docs/README.md map, retired.md; dangling refs fixed"
```

---

## Task 2: Early moves for the parallel test-framework work

**Files:**
- Move: `docs/testing.md` → `docs/dev/testing.md`, `docs/benchmarks.md` → `docs/dev/benchmarks.md`,
  `docs/configuration.md` → `docs/guide/configuration.md`
- Modify: every file referencing them (47 outside `docs/`), including `crates/cli/src/config/tests.rs:1515`
  (`include_str!("../../../../docs/guide/configuration.md")`), `tests/README.md`, `AGENTS.md` (paths only),
  `docs/README.md`

**Interfaces:**
- Consumes: `apply`, `check`, `diffcheck` (Task 1).
- Produces: the three new paths; the parallel test-framework plan edits `docs/dev/testing.md` and
  `docs/guide/configuration.md` after this commit lands.

- [ ] **Step 1:** Write the map (`[moved]` three rows); `python3 tools/docs_refs.py apply MAP.toml --dry-run`; expected:
  only path rewrites, 0 reason refusals.
- [ ] **Step 2:** `python3 tools/docs_refs.py apply MAP.toml`; update `docs/README.md` (Guide: configuration;
  Development: testing, benchmarks).
- [ ] **Step 3:** Run `python3 tools/docs_refs.py diffcheck` → empty, and `tools/natemu-test run tests/static -k docs-refs` → PASS.
- [ ] **Step 4:** Run `tools/natemu-test run` (the `include_str!` path is Rust test code; this selects the `unit` family's
  Rust suites). Expected PASS, including the config test that reads the page.
- [ ] **Step 5:** Tell the owner/orchestrator in the commit message that the parallel plan may now edit the moved pages.
- [ ] **Step 6:** Commit: `docs: testing.md and benchmarks.md to dev/, configuration.md to guide/ (paths only)`.

---

## Shared procedure for the subsystem tasks (3 to 11)

Each subsystem task names its design page, its required sections, its sources (the appendix rows with that bucket and
fate "retire", "split" or "move"; rows with fate "move work/" are moved by Task 11 whatever their bucket, after the
bucket's task has absorbed what it needs), and its special references. The steps are the same in each; a task lists only what
differs.

- [ ] **S1 Inventory.** `python3 tools/docs_refs.py find --target <sources…>` and `… find --target <sources…> --reasons`.
  Record the reason refs: each needs a `[reason]` or `[literal]` row pointing into the new page.
- [ ] **S2 Read.** Each source's status line, "As built"/"Built" sections and decisions (not whole long pages); then the
  code the page will link (named per task). Where a source and the code disagree, the code is the truth; note it.
- [ ] **S3 Write the design page** with the task's required sections. It states what is true now and links code
  (`crates/...`, `tools/...` paths); history only where a decision needs its reason, ending in a link to
  `decisions.md` (from Task 3 on) or to a `retired.md` entry. Add an `<a id>` or heading for every `[reason]` target.
  Owner rulings and parked items found in the sources that Task 3 did not harvest are added to `decisions.md`
  (verbatim, dated, attributed; parked items under `#parked-work`); the page gets its paragraph in `design/overview.md`.
  Facts a later task's page owns are left for that task (the source page is retired once, by the task listed in the
  appendix).
- [ ] **S4 Map.** `[retired]` row per source (`what`: one line, with the landing date or "dropped"/"superseded";
  `absorbed_by`: the section that took its content), `[reason]`/`[literal]` rows from S1, `[moved]` rows for pages that move.
  `python3 tools/docs_refs.py apply MAP.toml --dry-run` → no `ReasonRefs`, no `MissingAnchor`.
- [ ] **S5 Apply.** `python3 tools/docs_refs.py apply MAP.toml`; add the new page(s) to `docs/README.md`; for
  `tests/**/family.toml` or `known-bugs.toml` files touched, run `tools/natemu-test check-lock <family dir>` (expected:
  nothing new reported, notes are not part of answers).
- [ ] **S6 Check.** `python3 tools/docs_refs.py diffcheck` → empty (changes outside `docs/` are paths and slugs only, so
  no gate and no affected run is needed: AGENTS.md, "docs-only changes … need none"; comments are docs);
  `tools/natemu-test run tests/static -k docs-refs` → PASS. A task that changes code beyond paths says so and runs the
  named tests instead.
- [ ] **S7 Independent review** (subagent on a different model, not the author). Brief: the retired pages as they were
  (`git show HEAD:<path>`), the new page, the `retired.md` entries, the reference diff. It checks page by page that what
  is still true in every retired page is in a current page; that no reference loses its meaning (each reason ref reads
  correctly at its new target); that the design page matches the code it links. Substantive findings are fixed and
  re-checked (S6); editorial ones fixed directly. Uncertain pages it finds are added to the owner list (Task 15).
- [ ] **S8 Commit** `docs: design/<page>.md; <n> pages retired (<subsystem>)`, body: the pages retired and where each
  went, uncertain pages kept in `work/`.

Doc pages another branch lands on `main` during this work (for example perf findings from `docs-perf-findings`) are
classified like the appendix rows when this branch rebases over them, and folded into the next subsystem task they
belong to.

`retired.md` hashes come from `git rev-parse HEAD` at S5 (the parent of the S8 commit), which lands on `main` unchanged
by fast-forward. After any rebase of this branch, run `python3 tools/docs_refs.py refresh-retired` and commit.

---

## Task 3: `design/decisions.md` (owner rulings, deviations, CPU profile) and the research tracks

**Files:** Create `docs/design/decisions.md`, `docs/design/overview.md` (a skeleton: one paragraph per subsystem
linking the page Tasks 4-10 will write, those links added as each page lands); `docs/work/questions.md`. Retire the
"decisions" rows of the appendix (INV-03-01 and its reviews, tracks 00-06, Track02/03 notes, `architecture-candidates`,
`cpu-features-plan`, `vm-restructure`, `implementation`, `track-01-frame-audit`, `track-03-charter-review`,
`question-backlog` after the split).

**Interfaces:** Produces anchors other tasks link: `decisions.md#owner-rulings`, `#accepted-deviations`, `#cpu-profile`,
`#parked-work`, `#research-history`.

- [ ] **Step 1 (S1-S2).** Harvest every owner ruling: `git grep -niE "owner (decision|decided|direction|ruling|correction)|\(owner,? (sept|oct|nov|dec)" -- docs AGENTS.md` (287 lines today across 25 pages,
  most in `boot-features-plan`, INV-03-01, `boot-handoff`, `perf-phase2-plan`, `pcid-plan`) plus the INV-03-01 sections
  "Current direction", "Fixed architecture and current conclusion", "Current design choices and evidence ownership",
  "Owner correction — performance-led selection", "CPU profile source pass", "CPU feature inventory", "MSR policy pass",
  and the roadmap's rulings. Read the CPU profile's code (`crates/*/src/**/cpuid*`, the MSR dispatch) for what is current.
- [ ] **Step 2 (S3).** Write `decisions.md` with sections:
  - **Owner rulings** — one entry per ruling still in force, quoted verbatim in quotation marks, then `(owner, <Month
    D, YYYY>)` and the page it came from as a `retired.md` link; grouped by subsystem; a ruling later overruled is
    listed under the one that replaced it, not alone.
  - **Accepted deviations from x86** — each with the rule natemu follows, where it is tested, and its ruling.
  - **CPU profile** — the CPUID leaves and MSRs natemu presents (from `cpu-features-plan` as built and INV-03-01's
    passes, checked against the code), MCE/MCA (landed in M3).
  - **Parked work** — one line each: what, why parked, the ruling (retention, compile-ahead, bigger units, carry
    hot set / flush policy, indirect cache, return prediction, PIC stage 4, split-check step B), linking the plan's
    retired entry. (These rows are filled as Tasks 4-10 retire the plans; this task writes the section with the items
    whose rulings it harvested.)
  - **Research history** — five lines: the tracks, what Track01 established (from `01-feasibility.md`), where INV-01/03
    pages went (`retired.md`).
- [ ] **Step 3.** `work/questions.md`: the question backlog's rows still open (not answered by a later page or the code),
  with their ids; the rest retired.
- [ ] **Steps 4-8:** S4-S8. AGENTS.md's routing links to INV-03-01, the tracks and `implementation.md` become
  `retired.md` links mechanically here; Task 14 replaces that routing.

## Task 4: `design/translation.md` (FEX, fexc, the code store, dispatch, linking, 32-bit code)

**Files:** Create `docs/design/translation.md`; move `docs/research/specs/arm64-execution-abi.md` →
`docs/design/arm64-execution-abi.md` (update its status line to say which parts `crates/abi` implements). Retire the
appendix's "translation" rows with fate "retire" (71 rows minus the `work/` ones).

**Required sections:** the FEX fork and fexc (compile server, per-request cost, admission, the code-shape check);
generated code layout and the resident trip (gate, return path, the `eret` as context synchronization); the unified code
store (requirements R1-R7, one copy for all vCPUs, kill on write, guard A, links in shared code, caps of the answer map
and the compile cache); the dispatcher (hashed L1 index, fast miss, page currency as revalidation source — link
memory.md); indirect branches and returns (what is built; what was reverted, linking `decisions.md#parked-work`);
REP strings, gathers in generated code, page-crossing stores; 32-bit code (compatibility mode, FS/GS limits, reuse and
PIC for 32-bit); precise faults and no-stop handling; what is open (from `perf-findings-2026-12.md`, linked in `work/`).
Code to read: `tools/fexc/`, `crates/abi/src/`, `crates/runtime/src/` (dispatch, store, link), `crates/host/src/execution.rs`,
`crates/host/src/compile_cache.rs`, `crates/host/src/admission/`.

- [ ] **Steps:** S1-S8. Special references: `tools/fexc/README.md` links to `slice1-contract.md` and
  `correctness-instruction-forms.md` (reason refs → translation.md anchors); the 33 code refs to `el0-sampler-plan.md`
  are left for Task 11 (it owns that page).

## Task 5: `design/memory.md` (shadow paging, page currency, PCID, mapped device memory)

**Files:** Create `docs/design/memory.md`; retire the "memory" rows.

**Required sections:** shadow paging and the shadow fault path (fault-around, writable drop on a code mark, the #PF walk
of current blocks only); page currency; PCID and INVPCID on Arm ASIDs (stages 1-3 as landed, check mode, the per-PCID
code TLB); mapped device memory; open exactness items (#PF and fractured large-page shadows, SDM 4.10.2.3 — unverified,
unfixed); what is parked (root retention) linking `decisions.md#parked-work`. Code: `crates/runtime/src/` shadow and
PCID modules, `crates/abi/src/shadow.rs`.

- [ ] **Steps:** S1-S8. Special references: the plain-text "`pcid-design.md` on branch `pcid-design-2`" mentions written
  in Task 1 (in `crates/abi/src/execution.rs`, `crates/abi/src/shadow.rs`, `crates/host/src/execution.rs`,
  `crates/runtime/src/execution.rs`, `testkit/artifacts.py`, `tests/bench/family.toml`) become
  `docs/design/memory.md#pcid` where the comment cites the design (comment text otherwise unchanged).

## Task 6: `design/interrupts-smp.md`

**Files:** Create `docs/design/interrupts-smp.md`; retire the "interrupts/SMP" rows.

**Required sections:** the interrupt controller (`hv_gic_*`, local APIC model, IPIs); asynchronous interrupts at guest
instruction boundaries; INIT and SIPI in the resident (parked vCPUs start in real mode); vCPU limits and capacity
(from `capacity.md`, checked against the code); memory ordering (TSO on the host, litmus results, the M1 efficiency-core
caveat from `dev/testing.md`); locks at 4 vCPUs. Code: `crates/runtime/src/` APIC/IPI modules, `crates/host/src/` vCPU
threads.

- [ ] **Steps:** S1-S8.

## Task 7: `design/interpreter.md` (the boot-time 16/32-bit interpreter)

**Files:** Create `docs/design/interpreter.md`; retire the "interpreter" rows.

**Required sections:** what the interpreter runs (reset vector to 64-bit mode, real and protected mode code) and why
it is interpreted (correctness over speed, roadmap "How performance is handled"); its place in the resident and the mode
transitions; the per-instruction case format and its references (`tests/interp`, case `references`); the real-code suites
(kvm-unit-tests, OVMF) as framework cases. Code: the interpreter crate/module under `crates/runtime/src/`.

- [ ] **Steps:** S1-S8.

## Task 8: `design/devices.md` (PCI, virtio, display, PS/2, platform devices, disks, network, control API internals)

**Files:** Create `docs/design/devices.md`; retire the "devices" rows (including `m1-config-and-qcow2-design.md`; its
user-facing parts are already in `guide/configuration.md`, check and add any missing there).

**Required sections:** PCI (configuration mechanism #1, multi-BAR multi-function, message interrupts, the 256 MiB
window below 4 GiB and its `vram_mib` limit); virtio over PCI and MMIO, the device interface, copy-first I/O and its open
windowless-copy race (device copy can publish before stale code is drained); block (raw, qcow2: the rules of
`crates/qcow/README.md`), network (slirp, forwarding), console, rng; Bochs display and mapped framebuffer; PS/2,
pvpanic, SMBIOS; the control API's internals (the user side is `guide/control-api.md`); flushes (`fsync`, `F_FULLFSYNC`
at power-off, owner ruling quoted via decisions.md). Code: `crates/host/src/virtio/`, `crates/host/src/pci/`,
`crates/qcow/`, `crates/host/src/pvpanic.rs`.

- [ ] **Steps:** S1-S8. Special references: `crates/host/src/virtio/README.md` (lines 64, 261, 363) and
  `crates/qcow/README.md:67` cite the plans for rules — reason refs to `devices.md` anchors.

## Task 9: `design/boot.md` and `guide/uefi-and-installers.md`

**Files:** Create `docs/design/boot.md`, `docs/guide/uefi-and-installers.md`; modify `tools/raw_root.py`,
`tests/io/run_io5.py:98`, `tools/correctness/vm.sh:4-8`; retire the "boot" rows.

**Required sections (boot.md):** direct Linux boot (bzImage, Multiboot) and the firmware mode; the firmware's AP part;
UEFI with stock OVMF and `[boot.uefi]`, persistent EFI variables (flushed at stop); which distributions boot and the
fixes that made them (from `distro-boot-design.md`); what M3 left for M4 (link the roadmap). **guide/uefi-and-installers.md:**
what a user runs to boot an installer ISO and install to a disk (from `ovmf-installers.md` and
`guide/configuration.md#booting-through-uefi`), what they will see, how long it takes (numbers only from the cases named
there, with case and machine).

- [ ] **Step 1 (before retiring `boot-handoff.md`).** Move the `F=` pin the two scripts read from the page into
  `tools/raw_root.py` as `PINNED_FEXC = 'fexc-ac479dd-20261119/obj/fexc'` (the value at `boot-handoff.md:106`);
  `tests/io/run_io5.py` uses `RAW_ROOT / PINNED_FEXC`; `vm.sh` reads it the way it reads `RAW_ROOT`
  (`python3 -c "from raw_root import PINNED_FEXC; print(PINNED_FEXC)"`). Verify: `bash -n tools/correctness/vm.sh`;
  `cd tools && python3 -c "from raw_root import PINNED_FEXC, RAW_ROOT; print(RAW_ROOT / PINNED_FEXC)"` prints the same
  path the old `sed` line produced. (Neither script is run by a suite; owner may prefer deleting them — see Task 15 list.)
- [ ] **Steps 2-9:** S1-S8; at S6 `diffcheck` lists the three changed script lines (expected, named in the commit).

## Task 10: `design/floating-point.md` and `guide/floating-point.md`

**Files:** Split `docs/floating-point.md` into `docs/guide/floating-point.md` (the user part: fast and accurate modes,
how to choose, what each costs) and `docs/design/floating-point.md` (internals); modify
`tests/lib/test_fp_deviations.py:10,23` to read `docs/design/floating-point.md`; retire the "floating point" rows.

**Required sections (design):** fast and accurate modes and the AFP fallback on M1/M2; x87 registers held as doubles
(anchor `x87-registers-hold-doubles`: what rounds, which tests list it as expected); the exact deviation list that
`tests/lib/fp_deviations.py` checks; open items (musl's 32-bit maths under the 64-bit x87 path; x87 64-bit integer
copies above 2^53 — "needs the owner's decision" per `m2-checkpoint-a-findings.md`).

- [ ] **Step 1 (S1).** `find --target docs/floating-point.md docs/restructure/correctness-userspace.md --reasons`: the 859
  notes in `tests/correctness/family.toml` group into ten texts (`…:149, finding 1)`, `…, finding 1): a long double…`,
  etc.); write one `[literal]` row per group, each → `docs/design/floating-point.md#x87-registers-hold-doubles`
  (dropping ", finding 1" and line numbers), and `[reason]` for the rest; the timing comments ("about 1,000 s …
  (correctness-userspace.md)") take the default `retired.md` entry.
- [ ] **Step 2.** The 61 refs to `docs/floating-point.md`: deviation/expected ones → design page, user-facing ones (README,
  configuration) → guide page; `[moved]` cannot split, so use `[reason]`/`[literal]` rows for the design ones and
  `[moved]` `docs/floating-point.md` → `docs/guide/floating-point.md` for the rest.
- [ ] **Steps 3-8:** S3-S8. At S6 also run `tools/natemu-test run tests/unit -k test_fp_deviations` → PASS (it reads the
  new design page), and `tools/natemu-test check-lock tests/correctness`.

## Task 11: Development pages, `work/`, and the research workflow

**Files:** Create `docs/dev/workflow.md`; move `docs/research/templates/*` → `docs/dev/templates/`,
`docs/retrospectives/*` → `docs/dev/retrospectives/`, the appendix's "move work/" rows → `docs/work/`
(`perf-findings-2026-12.md` and the uncertain pages); add a "Profiling" section to `docs/dev/benchmarks.md` (how to run
the EL0 sampler cases, from `el0-sampler-plan.md`) — a section only, no numbers moved; retire the "dev" rows (research
README, the finished superpowers test-framework spec and plans, campaign records, U-records, commit maps, test notes).

**Required sections (workflow.md):** how a plan is written and reviewed (a different model reviews; reviewers propose
alternatives; only substantive findings block); how a findings record is written (what a number must cite: case and
machine); experiments vs numbers; where pages go (`design/`, `work/`, `retired.md`); what still applies from
`docs/research/README.md` ("Review practice", "Evidence and direct references", "Identifiers") — the rest retired.
Lasting lessons of `2026-11-test-migration-findings.md` go here too.

- [ ] **Steps:** S1-S8. Special references: the 33 code refs to `el0-sampler-plan.md` →
  `docs/dev/benchmarks.md#profiling` (reason rows); `experiments/track01/README.md` and
  `experiments/track03/containment/README.md` links → `retired.md` entries (default); AGENTS.md's
  `docs/retrospectives/README.md` link → `docs/dev/retrospectives/README.md` (moved).

## Task 12: The remaining `guide/` pages

**Files:** Move `docs/viewer.md` → `docs/guide/viewer.md`, `docs/control-api.md` → `docs/guide/control-api.md`;
create `docs/guide/performance.md` (performance and CPU vulnerability mitigations as a user meets them: what natemu does
by default, the setting, the cost, linking `dev/benchmarks.md#cpu-vulnerability-mitigations`; content from today's README
and `benchmarks.md`, no new numbers).

- [ ] **Steps:** S4-S8 (no retirements; `[moved]` rows only). Review criterion: a newcomer finds each guide page from
  `docs/README.md` in one link.

## Task 13: `README.md`

**Files:** Modify `README.md`.

- [ ] **Step 1.** Correct M3: installer ISOs are tested (Debian and Fedora installers to the end through stock OVMF, cases
  `fw-install-{debian,fedora}-natemu`), UEFI variables persist (`[boot.uefi]`). Take each claim from
  `guide/uefi-and-installers.md`, `design/boot.md` or a named framework case; no new runs.
- [ ] **Step 2.** Shrink: keep what a newcomer runs and sees (requirements by chip, build, first boot, where to go next);
  move mechanism, deviation lists and measurement history to the `guide/` pages (link them). Every sentence must be
  understood by someone who has never seen the codebase (AGENTS.md README rules).
- [ ] **Step 3.** S6 check; S7 review by a reviewer told to read it as a newcomer and to list any sentence they could not
  act on; S8 commit `README: corrected for M3, links docs/guide/`.

## Task 14: `AGENTS.md` routing

**Files:** Modify `AGENTS.md` lines 1-18 (the routing section) and paths elsewhere.

- [ ] **Step 1.** Replace the routing paragraph with: read `docs/README.md`; then the subsystem's `docs/design/` page and
  `docs/design/decisions.md`; read `docs/dev/testing.md` before testing; `docs/dev/workflow.md` for plans and reviews;
  `docs/work/` for what is in flight. Keep the subagent and review paragraph and the git-history rule, adding the
  settled exception: "a page `docs/retired.md` lists may be read with `git show` when a reference leads there".
- [ ] **Step 2.** Every other line unchanged except paths: diff the file against `HEAD` and confirm each changed line
  outside the routing section differs only in a path. The sentence on "Older pages under `docs/restructure/` …
  ([docs/restructure/README.md](…))" keeps its words with the path `docs/retired.md` (a directory that will not exist
  cannot stay); note this one in the commit message.
- [ ] **Step 3.** S6, S7 (reviewer compares rules word for word), S8: `AGENTS.md: routing to docs/README.md and design/`.

## Task 15: Empty `research/` and `restructure/`, retire this work's spec and plan, verify

**Files:** Delete what remains in `docs/research/` and `docs/restructure/` (should be nothing; anything left is
classified first); retire `docs/superpowers/specs/2026-12-02-docs-cleanup-design.md` and this plan; remove both from
`IN_FLIGHT` in `tools/docs_refs.py`; modify the auto-memory notes under
`~/.claude/projects/-Users-liaozhiping-Documents-codex-natemu/memory/` that cite moved or retired pages (outside the repo).

- [ ] **Step 1.** `git ls-files docs/research docs/restructure` → empty; `python3 tools/docs_refs.py unmapped` → empty
  (every page is on the map).
- [ ] **Step 2.** Retire the spec and plan (map, `absorbed_by = ""`, `what` = "docs clean-up design / plan, MU, done");
  drop them from `IN_FLIGHT`; `tools/natemu-test run tests/unit -k test_docs_refs` → PASS (the in-flight test).
- [ ] **Step 3.** `python3 tools/docs_refs.py verify-retired` → empty; `tools/natemu-test run tests/static -k docs-refs` → PASS.
- [ ] **Step 4.** `grep -rn 'docs/' <memory dir>`; rewrite each moved/retired path in the notes to its new home or
  `retired.md` entry.
- [ ] **Step 5.** Write the owner list (in the PR description and in chat): every page flagged "uncertain" in the appendix
  and any the reviewers added, with where it now is and the question; the calls in "Open calls for the owner" below.
- [ ] **Step 6.** Just before landing: if the branch was rebased, `refresh-retired`, commit, `verify-retired` again; land by
  fast-forward.
- [ ] **Step 7.** Commit `docs: research/ and restructure/ empty; clean-up spec and plan retired`.

---

## Open calls for the owner (none blocks the work)

1. The pages flagged uncertain in the appendix go to `work/`, not retired: `contracts.md`, `correctness-backlog.md`,
   `flag-words-plan.md`, `programs.md`, `shadow-fault-cost.md`, `amx-sme-avx-candidates.md`; and retired-with-a-flag
   (parked or superseded, ruling recorded in `decisions.md#parked-work`): `flush-policy-plan.md`, `frame-keyed-plan.md`,
   `root-retention-plan.md`, `m2-x87-int64-survey.md`, `implementation.md`; `arm64-execution-abi.md` moves although it
   says "provisional draft 0".
2. The check skips the superpowers specs/plans of work in flight (`IN_FLIGHT`), because they name pages they will
   create; the spec named only `retired.md`.
3. `tests/io/run_io5.py` and `tools/correctness/vm.sh` read a `natemu-raw` compiler pin from a doc; the plan moves the
   pin into `tools/raw_root.py`. Deleting these natemu-raw-era scripts may be preferred.
4. References to pages that exist only on unlanded branches become plain text naming the branch.
5. AGENTS.md's "Older pages under `docs/restructure/` …" sentence keeps its words but must cite `docs/retired.md`.

## Appendix: inventory of `docs/` (December 2, 2026, 204 files + this plan)

Totals: retire 178; move to `dev/` 8, `guide/` 3, `design/` 1, `work/` 7; split 3 (`floating-point.md` guide+design,
`ovmf-installers.md` guide+retire, `question-backlog.md` work+retire); keep 4 (`roadmap.md`, `retire-natemu-raw` plan,
test-framework-cleanup spec, this work's spec — the last retired in Task 15 with this plan). Uncertain: 12 (marked).
By bucket: translation 71, dev 38, decisions 20, devices 19, memory 19, interrupts/SMP 11, boot 9, floating point 7,
interpreter 6, guide 3.

| Path (under `docs/`) | Bucket | Fate | Reason |
| --- | --- | --- | --- |
| `benchmarks.md` | dev | move dev/benchmarks.md | current numbers page; gains a profiling section (EL0 sampler) |
| `configuration.md` | guide | move guide/configuration.md | user reference; content edited by the parallel test-framework plan |
| `control-api.md` | guide | move guide/control-api.md | user reference for the JSON-RPC API |
| `fexc-compile-cost.md` | translation | retire | mechanism and per-request waste fixes landed (Nov 2026); numbers are experiments |
| `floating-point.md` | floating point | split guide/ + design/ | user part to guide/floating-point.md, deviation list and internals to design/floating-point.md (test_fp_deviations.py reads the list) |
| `implementation.md` | decisions | retire **(uncertain)** | Oct-Nov implementation order, superseded by roadmap.md; AGENTS.md routes to it today (routing replaced in Task 14) |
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
| `research/notes/2026-11-test-migration-findings.md` | dev | retire | test migration done; lasting lessons to dev/workflow.md |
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
| `restructure/boot-handoff.md` | boot | retire | phase handoff Nov 2; its F= pin line is read by tests/io/run_io5.py and tools/correctness/vm.sh (moved first) |
| `restructure/bulk-rep-plan.md` | translation | retire | first cut built Nov 24 |
| `restructure/capacity.md` | interrupts/SMP | retire | Nov 7 capacity checks; limits to design/interrupts-smp.md |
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
| `restructure/correctness-userspace.md` | floating point | retire | campaign done; finding 1 (x87 as doubles) cited 859x by tests/correctness/family.toml -> design/floating-point.md anchor |
| `restructure/correctness-x86-litmus.md` | interrupts/SMP | retire | done Nov 6; TSO facts to design/interrupts-smp.md |
| `restructure/cpu-features-plan.md` | decisions | retire | built; CPU profile to decisions.md, mechanism to design/overview.md |
| `restructure/cross-vcpu-reuse-plan.md` | translation | retire | design only, superseded by the unified store |
| `restructure/disk-cache-cap-plan.md` | translation | retire | compile cache cap landed (887ca572 and later) |
| `restructure/distro-boot-design.md` | boot | retire | landed on main a899956a; README links it today |
| `restructure/distro-boot-review.md` | boot | retire | review of the landed design |
| `restructure/el0-sampler-findings.md` | dev | retire | Nov 24 profile round; superseded by perf-findings-2026-12 |
| `restructure/el0-sampler-plan.md` | dev | retire | sampler built; how to use it -> dev/benchmarks.md profiling section (33 code refs) |
| `restructure/fast-miss-plan.md` | translation | retire | built |
| `restructure/fault-around-plan.md` | memory | retire | chunks 1-2 landed (2a35229b) |
| `restructure/firmware-mode.md` | boot | retire | built Nov 22 |
| `restructure/flag-words-plan.md` | translation | move work/ **(uncertain)** | design only, never built; not known to be dropped |
| `restructure/flush-policy-plan.md` | translation | retire **(uncertain)** | not built; owner parked it (prototype 1-4% slower); ruling in decisions.md |
| `restructure/frame-keyed-plan.md` | translation | retire **(uncertain)** | Nov 26 design, not built; superseded by the unified store and PCID code TLB |
| `restructure/gate-rehearsal.md` | dev | retire | rehearsal record of a finished migration |
| `restructure/gather-fast-path-plan.md` | translation | retire | built (section 7) |
| `restructure/guest-code-review-20261114.md` | translation | retire | superseded by sampler findings |
| `restructure/indirect-cache-plan.md` | translation | retire | step 1 reverted; decision to decisions.md |
| `restructure/initsipi-resident.md` | interrupts/SMP | retire | built Nov 22 |
| `restructure/interp-cases.md` | interpreter | retire | built; case format to design/interpreter.md |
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
| `restructure/m2-x87-int64-survey.md` | floating point | retire **(uncertain)** | survey; the open x87 64-bit-integer item goes to design/floating-point.md "Open" |
| `restructure/mapped-device-memory-plan.md` | memory | retire | built |
| `restructure/ovmf-installers.md` | boot | split guide/ + retire | user steps to guide/uefi-and-installers.md, install times to dev/benchmarks.md, rest retired |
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
| `restructure/real-code-suites.md` | interpreter | retire | suites are framework cases; facts to design/interpreter.md |
| `restructure/relink-plan.md` | translation | retire | never built; old link design removed in U1 (ecf8c6a7) |
| `restructure/return-prediction-plan.md` | translation | retire | removed Nov 24 at the owner's request |
| `restructure/root-retention-plan.md` | memory | retire **(uncertain)** | parked (no Speedometer gain); ruling to decisions.md |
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
| `restructure/u-baselines.md` | translation | retire | U5 baselines record |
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
| `superpowers/plans/2026-09-02-research-reset.md` | dev | retire | finished Sept 2 (retired in Task 1) |
| `superpowers/plans/2026-11-17-test-framework.md` | dev | retire | framework built; dev/testing.md describes it |
| `superpowers/plans/2026-11-18-campaign-onboarding.md` | dev | retire | campaigns onboarded |
| `superpowers/plans/2026-11-18-full-migration.md` | dev | retire | migration done |
| `superpowers/plans/2026-11-20-retire-natemu-raw.md` | dev | keep | planned, not started (open) |
| `superpowers/specs/2026-09-02-research-reset-design.md` | dev | retire | finished Sept 2 (retired in Task 1) |
| `superpowers/specs/2026-11-17-test-framework-design.md` | dev | retire | framework built |
| `superpowers/specs/2026-12-02-docs-cleanup-design.md` | dev | keep, retire at end | this work |
| `superpowers/specs/2026-12-02-test-framework-cleanup-design.md` | dev | keep | parallel work in flight |
| `testing.md` | dev | move dev/testing.md | current; parallel plan edits it after the move (Task 2) |
| `viewer.md` | guide | move guide/viewer.md | user reference |
| `vm-restructure.md` | decisions | retire | Oct 26 owner direction for the restructure, done; rulings quoted in decisions.md |
| `writable-drop.md` | memory | retire | stages 1-2 built Nov 20 |
| `superpowers/plans/2026-12-02-docs-cleanup.md` | dev | keep, retire at end | this plan (Task 15) |
