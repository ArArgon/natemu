"""One worker process of the run loop for a driver's case (`python -m testkit.worker SPEC`): runs whole groups, one after another,
and writes each group's checks to the unit's report file when the group is done. The controller (testkit/runloop.py) turns them
into the run's results, so a worker that dies loses only the group it was in.

Per group: the checks the driver reported, each once and under a name the lock has (testkit/groups.py compared `groups` with it);
else `missing`, `unlocked` or `duplicate`. An exception, clean-up included, is one more failing item, `GROUP(error)`. A
group that failed only through its checks runs once more where testkit/flaky.py allows it."""
import dataclasses
import json
import os
import pathlib
import shutil
import subprocess
import sys
import threading
import traceback

from testkit import artifacts, contention, driver as drivers, family, flaky, groups, host, launch as launching, launchfile, metrics, paths, settings, uses
from testkit.collect import check_id, sub_report
from testkit.harness import SubResult, driver as harness
from testkit.launchfile import LaunchFile


def row_result(name: str, outcome: str, diffs: list, where) -> SubResult:
    """A check's result from its outcome (testkit.results.OUTCOMES); `where` has what a cut message lacks."""
    t = '\n'.join(map(str, diffs))
    if len(t) > 2000: t = f'{t[:2000]}\n[{len(t) - 2000} characters cut: {where}]'
    return SubResult(name, 'passed' if outcome in ('match', 'deviated', 'excluded') else
                     'skipped' if outcome in ('unsupported', 'not-runnable') else 'failed', t,
                     category=outcome if outcome in ('unsupported', 'not-runnable') else None)


def needs_diff(log_text: str) -> bool:
    """A check's message says an answer locked as a hash only differed (answers.HASH_ONLY)."""
    return 'differs from the locked answer (hash only' in log_text


class Worker:
    def __init__(self, spec: dict):
        settings.configure(spec['settings'])
        self.fam = family.load(pathlib.Path(spec['family']))
        self.suite, self.name = self.fam.suite(spec['suite']), spec['case']
        self.variant = next(v for v in family.expand(self.suite) if v.id == spec['variant'])
        self.spec, self.uses = harness.spec_of(self.suite, self.name), uses.declared(self.suite, self.name)
        self.given, self.path, self.rundir = spec, spec['path'], pathlib.Path(spec['rundir'])
        self.made = groups.Made.read(spec['made'])
        v = f'[{self.variant.id}]' if self.variant.id else ''
        self.out = self.rundir / 'out' / drivers.folder_name(f'{self.fam.name}-{self.suite.name}-{self.name}{v}')
        if self.suite.kind == 'bench': self.out = self.rundir / 'bench' / host.detect().machine_id / drivers.folder_name(self.name + v)
        self.log = self.rundir / 'settings.jsonl'
        self.driver = drivers.load(self.spec.get('driver', self.suite.driver), self.fam.dir)
        self.params = drivers.params(self.driver, self.suite, self.name, self.variant)
        place = family.placement(self.variant, host.detect(), frozenset(spec['require_real'])).natemu_settings()
        self.settings = settings.for_case(self.suite, self.spec, self.variant, place, harness.defaults(self.suite), log=self.log)
        if self.settings:
            cache = artifacts.compile_cache(drivers.natemu()) if {'natemu', 'hooks', *artifacts.RUNTIME_FEATURES} & set(self.uses) else 'off'
            self.settings = self.settings.render({**harness.launch_values(self.suite, self.name, self.uses), 'compile_cache': cache},
                                                 launchfile.matrix_values(self.variant))
        self.report = open(spec['report'], 'a', buffering=1)

    def id(self, check: str) -> str:
        return check_id(self.path, self.suite.name, self.name, check, self.variant.id)

    def tell(self, **event) -> None:
        self.report.write(json.dumps(event) + '\n')

    def group(self, name: str) -> None:
        self.tell(kind='group', name=name, state='start')
        g = self.made.load(name)
        due, out = self.made.groups[name][0], self.out / drivers.folder_name(name)
        first = last = self.attempt(g, due, out)
        checks = first.checks
        if not first.ok and not flaky.excusable(first) and self.spec.get('rerun', self.suite.rerun):
            out.rename(out.with_name(out.name + '.first'))
            self.tell(kind='group', name=name, state='start')       # its time starts again
            last = self.attempt(g, due, out)
            checks = flaky.merge(first, last)
        if self.given.get('diff') and (hashed := [c for c in checks if c.outcome == 'failed' and needs_diff(c.longrepr)]):
            self.tell(kind='group', name=name, state='start')
            said = self.diff(name, out)
            for c in hashed: c.longrepr += '\n--diff, rerun with live QEMU answers: ' + said(self.id(c.name))
        fails, notes = [], []
        if settings.RUN.words():         # also of a case without a launch: a `--set` it would ignore
            # a QEMU benchmark that takes its vCPUs from the run: its driver passed them on, and no natemu can confirm it
            passed = self.suite.kind == 'bench' and 'natemu' not in self.uses and getattr(self.params, 'vcpus', 1) is None
            fails, notes = settings.verdict(self.log, self.id(name), {'machine.vcpus'} if passed else ())
        keep = os.environ.get('TESTKIT_KEEP_OUTPUTS') == '1' or bool(fails) or not first.ok or self.suite.kind == 'bench'    # its numbers
        for c in checks:
            if fails: c.outcome, c.longrepr, c.category, c.own = 'failed', '\n'.join([c.longrepr, *fails]).strip(), None, True
            if keep: c.record = {**c.record, 'out': os.path.relpath(out, self.rundir)}
            rep = sub_report(self.path, self.id(c.name), c)
            rep.user_properties += [('testkit-settings', n) for n in notes]
            self.tell(kind='report', data={**rep._to_json(), '$report_type': 'TestReport'})
        if not keep: shutil.rmtree(out, ignore_errors=True)
        self.tell(kind='group', name=name, state='end')

    def diff(self, name: str, out: pathlib.Path):
        """--diff: the group once more with live QEMU answers, `groups` too, in a process of its own; a function that gives what a
        check said then. Its verdict does not count."""
        d = out.with_name(out.name + '.diff')
        d.mkdir(parents=True)
        spec, report = d / 'spec.json', d / 'report.jsonl'
        spec.write_text(json.dumps(dict(self.given, made=None, groups=[name], rundir=str(d), report=str(report), diff=False)))
        try: env = harness.environment(self.fam, self.suite, self.name, d, live=True)
        except Exception as e: return lambda check: f'not possible here: {type(e).__name__}: {e}'       # QEMU's inputs need a download or a build
        with open(d / 'log', 'wb') as log:
            p = subprocess.Popen([sys.executable, '-m', 'testkit.worker', str(spec)], stdout=log, stderr=subprocess.STDOUT, start_new_session=True, env=env)
            try: p.wait(0.9 * harness.HARNESS.case_timeout(self.fam, self.suite, self.name))
            except subprocess.TimeoutExpired: pass
            finally: launching.stop_group(p)
        reps = [e['data'] for l in (report.read_text().splitlines() if report.exists() else ()) if (e := json.loads(l))['kind'] == 'report']
        got = {r['nodeid']: r['longrepr'] if r['outcome'] == 'failed' else 'it passes. Either the locked answer is stale (reseed it with natemu-test '
               'lock) or natemu fails only sometimes (rerun without --diff to tell)' for r in reps}
        return lambda check: got.get(check, 'it did not get that far') + f'; log {d / "log"}'

    def attempt(self, g: drivers.Group, due: tuple, out: pathlib.Path) -> flaky.Attempt:
        """The group once, in a new folder `out`: its checks as SubResults, and `error` when something else than a check failed."""
        shutil.rmtree(out, ignore_errors=True)
        out.mkdir(parents=True)
        launch, table = None, LaunchFile()
        if self.settings:
            launch = dataclasses.replace(self.settings, case=self.id(g.name)).save(out / 'launch.toml')
            table = LaunchFile.load(launch)
        ctx = drivers.Ctx(out, self.uses, launch, self.id)
        case, errors = drivers.Case(self.name, self.variant.id, self.params, table), []
        for step in (lambda: self.driver.run(ctx, case, g), lambda: ctx.close()):
            try: step()
            except (Exception, SystemExit): errors.append(traceback.format_exc()); print(errors[-1], flush=True)
        found = {}
        for c, seconds in ctx.checks: found.setdefault(c.name, []).append((c, seconds))
        checks, wrong = [], ['an exception'] if errors else []
        for name in dict.fromkeys([*due, *found]):
            got = found.get(name, [])
            if len(got) == 1 and name in due:
                c, seconds = got[0]
                r = row_result(name, c.outcome, list(c.diffs), out)
                r.longrepr = '\n'.join(x for x in (r.longrepr, c.note if r.outcome != 'failed' else '') if x)
                r.duration = seconds
            else:
                what, why = ('missing', 'not reported: ' + (errors[0].strip().splitlines()[-1] if errors else 'the driver never named it')) if not got else \
                    ('unlocked', f'reported by group {g.name}, which does not announce it') if name not in due else \
                    ('duplicate', f'reported {len(got)} times: {", ".join(c.outcome for c, _ in got)}')
                r = SubResult(name, 'failed', why, sum(s for _, s in got), category=what, own=True)
                wrong.append(f'{name} is {what}')
            checks.append(r)
        if errors: checks.append(SubResult(f'{g.name}(error)', 'failed', '\n'.join(errors)[-4000:], own=True))
        ok = all(c.outcome != 'failed' for c in checks)
        if (out / 'metrics.jsonl').exists():
            bench = self.suite.kind == 'bench'
            busy = contention.seen() if bench else {}
            metrics.collect(self.rundir, out, check=self.id(g.name), commit=metrics.measured_commit(drivers.revision()), inputs=self.inputs(),
                            launch=table.table, valid=ok and busy == {},
                            # recorded per vCPU count: another count is no experiment
                            asked=[w for w in settings.RUN.words() if not (bench and w.startswith('--set=machine.vcpus='))])
            if ok and busy != {}:
                why = f'the machine was not idle: {contention.summary(busy)}' if busy else 'nobody watched for other work'
                for r in checks:
                    if r.outcome == 'passed': r.category, r.longrepr = 'measured', f'{r.longrepr}\nits numbers are recorded as invalid: {why}'.strip()
        return flaky.Attempt(ok, '', checks, '; '.join(wrong))

    def inputs(self) -> dict:
        """What the guest runs on: each content-keyed cache entry the case names."""
        rs = [r for n in self.uses if (r := uses.requirement(n)) and (r.kind != 'artifact' or n == 'bench-image')]
        return {r.name: os.path.relpath(drivers._need(r.name), paths.cache_root()) for r in rs}


def main(file: str) -> int:
    from testkit import runloop
    from testkit.harness import campaign
    if pid := int(os.environ.get('TESTKIT_CONTROLLER_PID', '0')):
        threading.Thread(target=runloop.Worker.watch, args=(pid,), daemon=True).start()
    campaign._on_term()                     # stopped: its VMs first
    spec = json.loads(pathlib.Path(file).read_text())
    if not spec['made']:                    # --diff: `groups` with this process's answers
        fam = family.load(pathlib.Path(spec['family']))
        job = fam, fam.suite(spec['suite']), spec['case'], [spec['variant']]
        made, = groups.make([job], pathlib.Path(spec['rundir']) / 'groups', lambda _: os.environ).values()
        if made.error: print(made.error); return 1
        spec['made'] = str(made.file)
    w = Worker(spec)
    for name in spec['groups']: w.group(name)
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1]))
