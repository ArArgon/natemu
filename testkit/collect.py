"""Collect `family.toml` files into pytest items: one CaseItem per (suite, case, variant), or, for a driver's suite, one
CheckItem per check of checks.lock and variant. Exclusions, placement and lock state are decided here, so an item that will
not run says why before anything starts (spec R2.13, R5.4)."""
import os
import pathlib

import pytest

from testkit import family, host, known_bugs, settings, uses
from testkit.harness import CaseResult

KEY = pytest.StashKey[dict]()       # session stash: nodeid -> CaseResult, filled a batch at a time


class FamilyFile(pytest.File):
    def collect(self):
        from testkit import groups
        fam = family.load(pathlib.Path(self.path))
        known_bugs.check(fam.dir)
        uses.check_names(fam)
        if gone := groups.check_lock(fam)[1]: raise family.FamilyError('\n'.join(gone))
        h = host.detect()
        require_real = frozenset(self.config.getoption('require_real') or ())
        for suite in fam.suites:
            harness = family.harness_for(fam, suite)
            if suite.driver:
                if self.config.getoption('testkit_worker'): continue        # its checks run in testkit/worker.py, never here
                for case in suite.extra['cases']:
                    yield DriverCase.from_parent(self, name=f'{suite.name}/{case}', fam=fam, suite=suite, case=case, harness=harness,
                                                 places={v: family.placement(v, h, require_real) for v in family.expand(suite)})
                continue
            status = harness.lock_status(fam, suite) if hasattr(harness, 'lock_status') else 'ok'
            cases = harness.cases(fam, suite)
            if status != 'ok' and not cases: cases = ['(unlocked)']
            locked_ex = harness.locked_exclusions(fam, suite) if status == 'ok' and hasattr(harness, 'locked_exclusions') else None
            for v in family.expand(suite):
                place = family.placement(v, h, require_real)
                if locked_ex is not None and fam.rules:
                    met = {k[5:]: ('real' if v.get(k) else 'hidden') for k, _ in v.params if k.startswith('host.')}
                    now = sorted(c for c in cases if fam.rules(suite.name, c, v, met))
                    if now != sorted(locked_ex.get(v.id, [])):
                        yield ExclusionCheck.from_parent(self, name=f'{suite.name}/(exclusions)[{v.id}]',
                                                         why=f'{len(now)} excluded now, {len(locked_ex.get(v.id, []))} in the lock')
                for case in cases:
                    name = f'{suite.name}/{case}' + (f'[{v.id}]' if v.id else '')
                    yield CaseItem.from_parent(self, name=name, fam=fam, suite=suite, case=case, variant=v,
                                               place=place, harness=harness, lock_status=status)


def seed_only_skip(spec: dict, env=None) -> tuple[str, str] | None:
    """A case declared `seed_only = true` records QEMU's answers for the lock and judges nothing: it is excluded
    from every run that is not seeding (TESTKIT_SEED_ANSWERS=1), the gate included. Returns the skip, or None."""
    env = os.environ if env is None else env
    if spec.get('seed_only') is True and env.get('TESTKIT_SEED_ANSWERS') != '1':
        return 'excluded', 'seed-only case: it runs only with TESTKIT_SEED_ANSWERS=1 (docs/dev/testing.md, Seeding and locks)'
    return None


def decide(fam, suite, case, variant, place, harness, lock_status) -> tuple:
    """(why the case does not run here, as (category, reason), or None; its launch table's error or None)."""
    skip = None
    if not place.runnable: skip = ('not-runnable', place.reason)
    elif (skip := seed_only_skip(suite.extra.get('cases', {}).get(case, {}))): pass
    elif lock_status != 'ok': skip = ('stale-lock', f'{suite.name}: lock {lock_status} (run natemu-test lock {fam.dir.name})')
    elif fam.rules and (why := fam.rules(suite.name, case, variant, dict(place.met))): skip = ('excluded', why)
    # A launch table the harness cannot render (testkit.launchfile): this case fails before anything starts.
    # So does one whose harness starts nothing from a launch, where the run has a `--set` it would ignore.
    if skip: return skip, None
    if hasattr(harness, 'launch_error'): return None, harness.launch_error(fam, suite, case, variant, place)
    return None, f'--set {settings.RUN.sets[0]}: this test has no launch and no parameters' if settings.RUN.sets else None


def check_id(path: str, suite: str, case: str, check: str, variant: str) -> str:
    """A driver's check's node id. The variant comes last, as pytest has it, so that `SUITE/CASE` and `SUITE/CASE::CHECK` select
    every variant."""
    return f'{path}::{suite}/{case}::{check}' + (f'[{variant}]' if variant else '')


class DriverCase(pytest.Collector):
    """A driver's case: an item per check and variant."""
    def __init__(self, *, fam, suite, case, harness, places, **kw):
        super().__init__(**kw)
        self.fam, self.suite, self.case, self.harness, self.places = fam, suite, case, harness, places

    def collect(self):
        from testkit import groups
        spec = self.suite.extra['cases'][self.case]
        want = spec.get('smoke', self.suite.smoke)
        for v, place in self.places.items():
            checks = groups.lock(self.fam.dir).get((self.name, v.id))
            decided = decide(self.fam, self.suite, self.case, v, place, self.harness, 'ok' if checks else 'missing')
            checks = checks or ['(unlocked)']
            smoke = set(checks) if want is True else {checks[i * len(checks) // want] for i in range(want)}
            for c in checks:
                yield CheckItem.from_parent(self, name=c + (f'[{v.id}]' if v.id else ''), of=self, check=c, variant=v, place=place,
                                            decided=decided, smoke=c in smoke)


class CaseItem(pytest.Item):
    whole_smoke_case = False            # CheckItem: its case has smoke checks
    def __init__(self, *, fam, suite, case, variant, place, harness, lock_status, **kw):
        super().__init__(**kw)
        self.fam, self.suite, self.case, self.variant, self.place, self.harness = fam, suite, case, variant, place, harness
        self.unit_key = (fam.name, suite.name, variant.id) + ((case,) if suite.kind == 'bench' else ())
        if suite.smoke is True or (isinstance(suite.smoke, list) and case in suite.smoke) or \
                (hasattr(harness, 'is_smoke') and harness.is_smoke(case)) or \
                suite.extra.get('cases', {}).get(case, {}).get('smoke') is True:
            self.add_marker('smoke')
        self.add_marker(suite.kind)
        self.set_decided(*decide(fam, suite, case, variant, place, harness, lock_status))

    def set_decided(self, skip, launch_error):
        self.preset, self.launch_error = skip, launch_error
        if skip:
            self.user_properties.append(('testkit', skip[0]))
            self.add_marker(pytest.mark.skip(reason=f'{skip[0]}: {skip[1]}'))

    def runtest(self):
        results = self.session.stash.setdefault(KEY, {})
        if self.nodeid not in results:
            if self.launch_error: raise CaseFailure(f'launch: {self.launch_error}')
            batch = [i for i in self.session.items if isinstance(i, CaseItem) and i.unit_key == self.unit_key
                     and not i.preset and not i.launch_error and i.nodeid not in results]
            results.update(self.harness.run(batch, self.config))
        r: CaseResult = results.get(self.nodeid) or CaseResult('failed', 'the harness reported nothing for this case')
        for s in r.sub:
            emit_sub(self, s)
        fails = self.settings_verdict() if r.outcome != 'skipped' else []
        # a run without the settings asked for is a failure of its own: no category and no known bug hides it
        if r.category and not fails: self.user_properties.append(('testkit', r.category))
        if getattr(r, 'own', False) or fails: self.user_properties.append(('testkit-own-failure', '1'))
        if r.record: self.user_properties.append(('testkit-record', r.record))
        if r.category in ('measured', 'flaky'): self.user_properties.append(('testkit-note', r.message))
        if r.outcome == 'skipped': pytest.skip(f'{r.category or "skipped"}: {r.message}')
        if r.outcome == 'failed' or fails: raise CaseFailure('\n'.join(x for x in (r.message, *fails) if x))

    def settings_verdict(self) -> list[str]:
        """With `--set` (testkit.settings): notes what the case's VMs ran with, returns why it fails."""
        from testkit import runloop
        if not settings.RUN.words(): return []
        given = self.harness.given_settings(self.suite, self.case) if hasattr(self.harness, 'given_settings') else ()
        fails, notes = settings.verdict(runloop.run_dir(self.config) / 'settings.jsonl', self.nodeid, given)
        self.user_properties += [('testkit-settings', n) for n in notes]
        return fails

    def repr_failure(self, excinfo):
        if isinstance(excinfo.value, CaseFailure): return str(excinfo.value)
        # pytest's own repr lists each frame's arguments; under subprocess.run(..., env=...) that is the environment
        # (tokens), so a harness error is shown without them, and without locals even under --showlocals
        style = self.config.getoption('tbstyle', 'auto')
        return excinfo.getrepr(funcargs=False, showlocals=False, style='long' if style == 'auto' else style,
                               tbfilter=True)

    def reportinfo(self):
        return self.path, 0, self.name


class CheckItem(CaseItem):
    """One check of a driver. The run loop runs its whole group in a worker (testkit/worker.py)."""
    def __init__(self, *, of, check, variant, place, decided, smoke, **kw):
        pytest.Item.__init__(self, **kw)
        self.fam, self.suite, self.case, self.harness = of.fam, of.suite, of.case, of.harness
        self.check, self.variant, self.place = check, variant, place
        self.made = self.group = None               # testkit.groups.Made and the name of its group, once `groups` ran
        self.unit_key = (of.fam.name, of.suite.name, variant.id, of.case)
        self.whole_smoke_case = bool(of.suite.extra['cases'][of.case].get('smoke', of.suite.smoke))
        if smoke: self.add_marker('smoke')
        self.add_marker(of.suite.kind)
        self.set_decided(*decided)

    def runtest(self):
        raise CaseFailure(f'launch: {self.launch_error}' if self.launch_error else 'a driver\'s check runs only through the run loop')


class ExclusionCheck(pytest.Item):
    """The family's rule excludes other cases than the lock records (R2.13): a gate failure, never a quiet pass."""
    def __init__(self, *, why, **kw):
        super().__init__(**kw)
        self.user_properties.append(('testkit', 'exclusion-changed'))
        self.add_marker(pytest.mark.skip(reason=f'exclusion-changed: {why} (re-lock if intended)'))

    def runtest(self): pass

    def reportinfo(self): return self.path, 0, self.name


class CaseFailure(Exception):
    pass


def sub_report(path, nodeid: str, s):
    """One check's result as a report under its own node id (with its category, if any)."""
    from _pytest.reports import TestReport
    longrepr = None if s.outcome == 'passed' else ((str(path), 0, s.longrepr or s.outcome) if s.outcome == 'skipped'
                                                   else s.longrepr or 'failed')
    cat = getattr(s, 'category', None)
    props = [('testkit-record', s.record)] if getattr(s, 'record', None) else []
    if getattr(s, 'own', False): props.append(('testkit-own-failure', '1'))
    props += ([('testkit', cat)] if cat else []) + ([('testkit-note', s.longrepr)] if s.longrepr and (cat or s.outcome == 'passed') else [])
    return TestReport(nodeid, (str(path), None, nodeid), {}, s.outcome, longrepr, 'call', duration=s.duration, user_properties=props)


def emit_sub(item, s):
    """A per-test result of a units or campaign suite."""
    item.ihook.pytest_runtest_logreport(report=sub_report(item.path, f'{item.nodeid}::{s.name}', s))
