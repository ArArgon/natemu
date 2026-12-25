"""Which tests a run selects (spec R6): tiers, and change-based selection by declared path rules (R6.3b).

    smoke     unit suites, plus every family's smoke cases
    affected  smoke, plus every family whose `covers` rules match a changed file (the default of `natemu-test run`)
    gate      everything except campaign, bench and debug suites; a suite with `tier = "gate"` runs in no smaller tier but by its smoke cases
    campaign, bench, debug   only suites declaring that tier (`tier = "campaign"`); debug: profiling workloads, whose
              output is where the time goes, not a score (docs/dev/testing.md, "The debug tier")

Unit suites run in every tier (R6.3a), but one with `when_changed = [GLOB, ...]` only if a file matching it differs from
main (the framework's own tests), or if there is no main to compare with. A changed file matching a `shared` rule of tests/selection.toml selects every
family's smoke cases. A changed file no rule claims is listed, never guessed at. In the smoke tier alone, a driver's case
runs its smoke checks; the affected tier, which small changes merge on, runs every check of the same cases.
"""
import functools
import re
import subprocess
import tomllib

import pytest

from testkit import paths
from testkit.collect import CaseItem


@functools.cache
def _rx(glob: str):
    out, i = '', 0
    while i < len(glob):
        if glob.startswith('**/', i): out += '(?:.*/)?'; i += 3
        elif glob.startswith('**', i): out += '.*'; i += 2
        elif glob[i] == '*': out += '[^/]*'; i += 1
        elif glob[i] == '?': out += '[^/]'; i += 1
        else: out += re.escape(glob[i]); i += 1
    return re.compile(out + '(/.*)?$')          # a rule naming a folder covers everything in it


def matches(path: str, globs) -> bool:
    return any(_rx(g).match(path) for g in globs)


def changed_files(base: str | None = None) -> list[str]:
    root = str(paths.repo_root())

    def git(*a):
        return subprocess.run(['git', '-C', root, *a], capture_output=True, text=True).stdout.split('\n')
    if base is None:
        base = git('merge-base', 'HEAD', 'main')[0] or git('merge-base', 'HEAD', 'origin/main')[0]
        if not base:
            raise pytest.UsageError('--tier affected: no main or origin/main to compare with; pass --base REV')
    files = set(git('diff', '--name-only', base)) | set(git('ls-files', '--others', '--exclude-standard'))
    return sorted(f for f in files if f)


def shared_rules() -> list[str]:
    f = paths.repo_root() / 'tests' / 'selection.toml'
    return tomllib.loads(f.read_text()).get('shared', []) if f.exists() else []


def affected(families, changed: list[str], shared=None) -> tuple[set, list[str], bool]:
    """(families selected, unmapped files, whether shared machinery changed)."""
    shared = shared_rules() if shared is None else shared
    sel, unmapped, any_shared = set(), [], False
    for f in changed:
        hit = {fam.name for fam in families if matches(f, fam.covers)}
        if matches(f, shared): any_shared = True; hit.add('*')
        if not hit: unmapped.append(f)
        sel |= hit - {'*'}
    return sel, unmapped, any_shared


OPT_IN = ('campaign', 'bench', 'debug')     # tiers a suite runs in only when named: never in smoke, affected or the gate


def keep(item: CaseItem, tier: str, chosen: set) -> bool:
    t = item.suite.extra.get('tier')
    if tier in OPT_IN: return t == tier
    if t in OPT_IN: return False
    if item.suite.kind == 'units' or tier == 'gate': return True
    if item.get_closest_marker('smoke'): return True
    return tier == 'affected' and (item.whole_smoke_case or item.fam.name in chosen and t != 'gate')


@functools.cache
def due(when: tuple, base: str | None = None) -> bool:
    """Whether a suite with this `when_changed` runs."""
    if not when: return True
    try: return any(matches(f, when) for f in changed_files(base))
    except pytest.UsageError: return True


@pytest.hookimpl(trylast=True)
def pytest_collection_modifyitems(session, config, items):
    tier = config.getoption('tier') or ('gate' if config.getoption('gate') else None)
    if config.getoption('testkit_worker'): return
    if tier is None: return
    chosen = set()
    tr = config.pluginmanager.get_plugin('terminalreporter')
    if tier == 'affected':
        fams = {i.fam.name: i.fam for i in items if isinstance(i, CaseItem)}.values()
        changed = changed_files(config.getoption('base'))
        chosen, unmapped, _ = affected(list(fams), changed)
        if tr:
            tr.write_line(f'testkit: {len(changed)} changed file(s); families selected: {", ".join(sorted(chosen)) or "none"}')
            if unmapped:
                tr.write_line(f'testkit: {len(unmapped)} changed file(s) no family covers (widen with --tier gate or name them):')
                for f in unmapped[:20]: tr.write_line(f'    {f}')
    kept = [i for i in items if not isinstance(i, CaseItem) or keep(i, tier, chosen)]
    idle = {i for i in kept if isinstance(i, CaseItem) and not due(tuple(i.suite.extra.get('when_changed', ())), config.getoption('base'))}
    kept = [i for i in kept if i not in idle]
    if idle and tr:
        tr.write_line(f'testkit: not run, nothing they cover changed since main: {", ".join(sorted({f"{i.fam.name}/{i.suite.name}" for i in idle}))}')
    from testkit import plugin
    if (first := plugin.run_to_complete(config)) is not None:     # --complete RUN: only what that run could not run
        missing = {n for n, o in first.items() if o == 'not-runnable'} | {i.nodeid for i in kept if i.nodeid not in first}
        # (a case that could not run some of its own tests here, `case::test`, runs whole)
        kept = [i for i in kept if i.nodeid in missing or any(m.startswith(i.nodeid + '::') for m in missing)]
        if tr: tr.write_line(f'testkit: completing {config.getoption("complete")}: {len(kept)} of the {len(missing)} tests it did not run selected here')
    chosen_items = set(kept)
    dropped = [i for i in items if i not in chosen_items]
    if dropped: config.hook.pytest_deselected(items=dropped)
    items[:] = kept
    if not kept and tr:
        tr.write_line(f'testkit: nothing selected for tier {tier}', yellow=True)
