"""The groups of a driver's cases (testkit/driver.py) and `tests/<family>/checks.lock`, the list of all their checks.

`groups` runs once per case in each run, in a process of its own while the run is prepared (`python -m testkit.groups SPEC`), for
every variant selected: what the driver caches is computed once for all of them. Each group is stored as one compressed record, so
a worker loads only its own. The checks they announce must be exactly the ones in the lock, or nothing of the case runs.

checks.lock is plain text, so a lost check is a deleted line in review:

    [slice1/i7] max_block=0 | max_block=1           a case, and the variants that have exactly these checks
      i7-edge-lock@low/unmap-0x200000000"""
import dataclasses
import functools
import json
import os
import pathlib
import pickle
import subprocess
import sys
import time
import traceback
import zlib

from testkit import driver as drivers, family, settings
from testkit.launchfile import LaunchFile, matrix_values

FILE = 'checks.lock'
HEAD = '# Every check of this family\'s drivers. Written by `natemu-test lock`; do not edit (docs/dev/testing.md, "A test driver").\n'


class GroupsError(Exception):
    pass


# --- the lock ---

@functools.cache
def _parsed(f: pathlib.Path, _stamp) -> dict:
    out, here = {}, []
    for n, line in enumerate(f.read_text().splitlines(), 1):
        if line.startswith('  '):
            for names in here: names.append(line[2:])
        elif line.startswith('['):
            case, _, variants = f'{line[1:]} '.partition('] ')         # a case's name may hold brackets itself
            here = [out.setdefault((case, v.strip()), []) for v in variants.split(' | ')]
        elif line.strip() and not line.startswith('#'): raise family.FamilyError(f'{f}:{n}: not a line of a checks.lock')
    return out


def lock(folder: pathlib.Path) -> dict[tuple[str, str], list[str]]:
    """{(`suite/case`, variant id): its checks}."""
    f = pathlib.Path(folder) / FILE
    return _parsed(f, f.stat().st_mtime_ns) if f.exists() else {}


def write_lock(folder: pathlib.Path, checks: dict[tuple[str, str], list[str]]) -> None:
    text, cases = HEAD, {}
    for (case, variant), names in checks.items(): cases.setdefault(case, {}).setdefault(tuple(names), []).append(variant)
    for case, lists in sorted(cases.items()):
        for names, variants in lists.items():
            text += f'\n[{case}] {" | ".join(variants)}'.rstrip() + '\n' + ''.join(f'  {n}\n' for n in names)
    (pathlib.Path(folder) / FILE).write_text(text)


def differs(made: list[str], locked: list[str]) -> str:
    """How the checks `groups` announces differ from the locked ones, or ''."""
    new, old = set(made), set(locked)
    some = lambda names: ', '.join(sorted(names)[:5]) + (f' and {len(names) - 5} more' if len(names) > 5 else '')
    return '; '.join(([f'{len(old - new)} locked check(s) that `groups` does not make: {some(old - new)}'] if old - new else [])
                     + ([f'{len(new - old)} check(s) not in the lock: {some(new - old)}'] if new - old else []))


# --- one case and variant's groups, made ---

@dataclasses.dataclass
class Made:
    """The stored groups of one case and variant: name -> (its checks, where its record is, the record's length)."""
    file: pathlib.Path
    groups: dict = dataclasses.field(default_factory=dict)
    error: str = ''

    @classmethod
    def read(cls, file: pathlib.Path) -> 'Made':
        d = json.loads(pathlib.Path(file).with_suffix('.json').read_text())
        return cls(pathlib.Path(file), {n: (tuple(c), at, size) for n, c, at, size in d['groups']}, d['error'])

    @property
    def checks(self) -> list[str]:
        return [c for names, _, _ in self.groups.values() for c in names]

    def load(self, name: str) -> drivers.Group:
        _, at, size = self.groups[name]
        with open(self.file, 'rb') as f:
            f.seek(at)
            return pickle.loads(zlib.decompress(f.read(size)))


def _store(file: pathlib.Path, groups) -> list:
    index, seen, names, at = [], set(), set(), 0
    with open(file, 'wb') as f:
        for g in groups:
            checks = tuple(g.checks) or (g.name,)
            if g.name in names: raise GroupsError(f'two groups are named {g.name}')
            names.add(g.name)
            for c in checks:
                if c in seen: raise GroupsError(f'two checks are named {c}')
                if not c or c != c.strip() or '\n' in c or '::' in c: raise GroupsError(f'{c!r} is no name for a check')
                seen.add(c)
            record = zlib.compress(pickle.dumps(g, pickle.HIGHEST_PROTOCOL), 1)
            f.write(record)
            index.append([g.name, checks, at, len(record)])
            at += len(record)
    if not index: raise GroupsError('`groups` made nothing')
    return index


def make_here(spec: dict) -> None:
    """In the process of its own: every variant's groups, stored; an error of one is in its index."""
    out = pathlib.Path(spec['out'])
    settings.configure(spec['settings'])
    fam = family.load(pathlib.Path(spec['family']))
    suite, driver = fam.suite(spec['suite']), None
    from testkit import uses
    from testkit.harness.driver import BUILDS
    ctx = drivers.GroupsCtx(out, uses.declared(suite, spec['case']))        # one for all variants: what the driver caches by it is shared
    for v in family.expand(suite):
        if v.id not in spec['variants']: continue
        file, index, error = out / f'{drivers.folder_name(v.id or "-")}.bin', [], ''
        try:
            driver = driver or drivers.load(suite.extra['cases'][spec['case']].get('driver', suite.driver), fam.dir)
            of = settings.for_case(suite, suite.extra['cases'][spec['case']], v, {})
            table = of.render({n: '{' + n + '}' for n in (*BUILDS, 'compile_cache')}, matrix_values(v)).resolve().table if of else {}
            case = drivers.Case(spec['case'], v.id, drivers.params(driver, suite, spec['case'], v), LaunchFile(table))
            index = _store(file, driver.groups(ctx, case))
        except (Exception, SystemExit): index, error = [], traceback.format_exc()
        file.with_suffix('.json').write_text(json.dumps({'groups': index, 'error': error}))


def make(jobs: list[tuple], out: pathlib.Path, env, at_once: int = 1, done=lambda job, seconds, ok: None) -> dict:
    """{(suite name, case, variant id): Made} for `jobs`, each (family, suite, case, [variant ids]); `env(job)` is its process's
    environment and `done` hears of each when it ends."""
    from testkit.runloop import WORKER_GRACE
    waiting, running, result = list(jobs), [], {}
    try:
        while waiting or running:
            while waiting and len(running) < at_once:
                job = fam, suite, case, variants = waiting.pop(0)
                d = out / drivers.folder_name(f'{fam.name}-{suite.name}-{case}')
                d.mkdir(parents=True)
                (d / 'spec.json').write_text(json.dumps({'family': str(fam.dir / 'family.toml'), 'suite': suite.name, 'case': case, 'variants': variants,
                                                         'out': str(d), 'settings': settings.RUN.given()}))
                with open(d / 'log', 'wb') as log:
                    p = subprocess.Popen([sys.executable, '-m', 'testkit.groups', str(d / 'spec.json')], env=env(job), stdout=log, stderr=subprocess.STDOUT)
                running.append((job, d, p, time.time()))
            for r in list(running):
                (fam, suite, case, variants), d, p, t0 = r
                if p.poll() is None: continue
                running.remove(r)
                for v in variants:
                    file = d / f'{drivers.folder_name(v or "-")}.bin'
                    try: m = Made.read(file)
                    except (OSError, ValueError):
                        m = Made(file, error=f'its process ended with status {p.returncode}: {(d / "log").read_text(errors="replace")[-3000:]}')
                    result[suite.name, case, v] = m
                done(r[0], time.time() - t0, not any(result[suite.name, case, v].error for v in variants))
            time.sleep(0.05)
    finally:
        for _, _, p, _ in running: p.terminate()
        for _, _, p, _ in running:
            try: p.wait(WORKER_GRACE)
            except subprocess.TimeoutExpired: p.kill(); p.wait()
    return result


# --- the lock command ---

def lock_family(fam, want: set) -> int:
    """checks.lock's part of `natemu-test lock FAMILY [SUITE ...]`: the checks `groups` announces now."""
    import tempfile
    from testkit import uses
    from testkit.harness import driver as harness
    mine = [s for s in fam.suites if s.driver]
    jobs = [(fam, s, c, [v.id for v in family.expand(s)]) for s in mine if not want or s.name in want for c in s.extra['cases']]
    if not jobs and not lock(fam.dir): return 0
    for name in dict.fromkeys(n for _, s, c, _ in jobs for n in uses.declared(s, c)):
        if r := uses.requirement(name): uses._Resolver.resolve(r)
    known = {f'{s.name}/{c}': s.name for s in mine for c in s.extra['cases']}
    checks = {k: v for k, v in lock(fam.dir).items() if want and k[0] in known and known[k[0]] not in want}      # the other suites' stay
    with tempfile.TemporaryDirectory(prefix='natemu-groups-') as t:
        t = pathlib.Path(t)
        made = make(jobs, t / 'groups', lambda j: harness.environment(j[0], j[1], j[2], t), min(4, os.cpu_count()))
        bad = [(k, m.error) for k, m in made.items() if m.error]
        for (s, c, v), e in bad: print(f'{fam.name}/{s}/{c}{f"[{v}]" if v else ""}: {e}')
        if bad: return 1
        for (s, c, v), m in made.items():
            old = lock(fam.dir).get((f'{s}/{c}', v), [])
            checks[f'{s}/{c}', v] = m.checks
            print(f'{fam.name}/{s}/{c}{f"[{v}]" if v else ""}: {len(m.checks)} checks' + (f'; {d}' if old and (d := differs(m.checks, old)) else ''))
    write_lock(fam.dir, checks)
    return 0


def check_lock(fam) -> tuple[list[str], list[str]]:
    """Cases without a list in checks.lock, and lists without a case. (Every run compares the lists themselves.)"""
    due = {(f'{s.name}/{c}', v.id) for s in fam.suites if s.driver for c in s.extra['cases'] for v in family.expand(s)}
    name = lambda k: f'{fam.name}/{k[0]}' + (f'[{k[1]}]' if k[1] else '')
    have = set(lock(fam.dir))
    return [f'{name(k)}: {FILE} missing' for k in sorted(due - have)], [f'{name(k)}: {FILE} stale: no such case' for k in sorted(have - due)]


if __name__ == '__main__':
    from testkit import groups          # not this copy: records are pickled and errors raised under the module's own name
    groups.make_here(json.loads(pathlib.Path(sys.argv[1]).read_text()))
