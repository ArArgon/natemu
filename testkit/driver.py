"""What a test is made of (docs/dev/testing.md, "A test driver"): one class per script, in the script's family folder.

    class X(Driver):
        @dataclass
        class Params: corpus: str; max_block: int = 0           # the case's `params`; an unknown key is an error
        def groups(self, ctx, case): ...                        # what there is to check; starts no VM
        def run(self, ctx, case, group): ...                    # only a test that boots or reacts to a guest needs its own
        def judge(self, ctx, case, group, results): ...         # {run name: Result} -> Checks

family.toml names it with `driver = "MODULE:CLASS"`. Everything else (preparing, packing groups into workers, reruns, results)
is the framework's: testkit/groups.py, testkit/worker.py, testkit/runloop.py."""
import copy
import dataclasses
import functools
import hashlib
import importlib
import itertools
import json
import os
import pathlib
import resource
import signal
import subprocess
import sys
import time
import types
import urllib.parse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from typing import Any, Iterable

from testkit import artifacts, inputs, launch as launching, metrics, paths, program_harness, resources, results, settings, uses
from testkit.launchfile import LaunchFile


@dataclass
class Case:
    name: str
    variant: str                # '' without a matrix
    params: Any                 # the driver's Params
    launch: LaunchFile          # the settings its VMs start from (testkit.settings)


@dataclass
class Run:
    """One `natemu-host run-program`."""
    name: str
    program: str
    options: tuple = ()         # run-program's own
    sets: dict = field(default_factory=dict)        # settings of this run alone (layer 4)
    build: str = 'natemu'       # or hooks, perf-runtime, ... (the case names it in `uses`)
    deadline: float | None = None                   # seconds; None: the case's timeout alone
    timed: bool = False         # under /usr/bin/time -lp, its times in stderr; the group is killed at the deadline


@dataclass
class Group:
    name: str
    checks: tuple = ()          # empty: one check, named like the group
    runs: tuple = ()
    data: Any = None            # what the judge needs; it is pickled


@dataclass
class Result:
    """How a run ended. One that failed or timed out is a result, not an exception."""
    launch: LaunchFile          # the settings it ran with: its own `sets` and `--set` included
    status: int | str           # 'timeout' when killed at its deadline
    report: dict | None
    stdout: str
    stderr: str
    elapsed: float
    work: pathlib.Path


@dataclass
class Check:
    name: str
    outcome: str = ''           # testkit.results.OUTCOMES; not given: match, which has no diffs
    diffs: tuple | list = ()
    note: str = ''

    def __post_init__(self):
        if self.diffs and not self.outcome: raise ValueError(f'{self.name}: diffs without an outcome')
        self.outcome = self.outcome or 'match'


class Driver:
    @dataclass
    class Params:
        pass

    def groups(self, ctx, case: Case) -> Iterable[Group]:
        raise NotImplementedError

    def run(self, ctx, case: Case, group: Group) -> None:
        for c in self.judge(ctx, case, group, ctx.programs(group.runs)): ctx.check(c)

    def judge(self, ctx, case: Case, group: Group, results: dict) -> Iterable[Check]:
        raise NotImplementedError


# --- a driver from family.toml ---

def load(name: str, folder: pathlib.Path) -> Driver:
    """The driver `MODULE:CLASS` of the family in `folder`."""
    paths.use_test_scripts()
    if str(folder) not in sys.path: sys.path.insert(1, str(folder))
    module, cls = name.split(':')
    return getattr(importlib.import_module(module), cls)()


def params(driver: Driver, suite, case: str, variant):
    """The driver's Params: the suite's, the case's, the variant's `param.x`, then the run's `--set param.x`."""
    given = {**suite.params, **suite.extra['cases'][case].get('params', {})}
    fixed = {k.removeprefix('param.'): v for k, v in variant.params if k.startswith('param.')}
    fields = dataclasses.fields(driver.Params)
    known = {f.name: f.default if f.default is not dataclasses.MISSING else f.default_factory() for f in fields
             if f.default is not dataclasses.MISSING or f.default_factory is not dataclasses.MISSING}
    if bad := sorted({*given, *fixed} - {f.name for f in fields}):
        raise TypeError(f'{suite.name}/{case}: no parameter {", ".join(bad)} (there are {", ".join(f.name for f in fields) or "none"})')
    if gone := [f.name for f in fields if f.name not in {*known, *given, *fixed}]:
        raise TypeError(f'{suite.name}/{case}: params lacks {", ".join(gone)}')
    if clash := sorted(set(given) & set(fixed)): raise TypeError(f'{suite.name}/{case}: the matrix gives {", ".join(clash)} too')
    out = settings.params({**known, **given, **fixed})
    if beaten := [k for k in fixed if out[k] != fixed[k]]: raise settings.SettingsError(f'--set param.{beaten[0]}: the variant fixes it')
    return driver.Params(**out)


def folder_name(name: str) -> str:
    """A check's, group's or run's name as one folder name; two names never share one."""
    s = urllib.parse.quote(name, safe=" @=,+#[]()")
    if s.startswith('.'): s = '%2E' + s[1:]
    return s if len(s) <= 150 else f'{s[:110]}~{hashlib.sha256(name.encode()).hexdigest()[:24]}'


# --- the way to the outside ---

class GroupsCtx:
    """`ctx` in `groups`: what does not depend on this Mac or on a VM."""

    def __init__(self, out: pathlib.Path, names: list[str]):
        self.out, self.uses = out, names

    def __getattr__(self, name):
        if name in ('program', 'programs', 'natemu', 'check', 'metric'):
            raise RuntimeError(f'ctx.{name}: `groups` gives the same answer on every Mac and starts no VM')
        raise AttributeError(name)

    def _used(self, name: str) -> None:
        if name not in self.uses: raise KeyError(f'{name} is not in the case\'s `uses`')

    def need(self, name: str) -> pathlib.Path:
        """The path of something the case's `uses` names: a build's or an input's folder or file, a download."""
        self._used(name)
        return _need(name)

    @property
    def x86_host(self) -> str:
        """The x86-64 Linux machine (user@host) a seeding run asks for native answers: NATEMU_X86_HOST."""
        if h := os.environ.get('NATEMU_X86_HOST'): return h
        raise RuntimeError('needs an x86-64 Linux machine: NATEMU_X86_HOST=user@host')

    def run(self, tool, *args, timeout: float | None = None, text: bool = True, **kw) -> subprocess.CompletedProcess:
        """A tool's result: a program of a tool in `uses`, or a path (one `need` gave). For `input` and `cwd` see subprocess.run."""
        if isinstance(tool, str):
            decls = [uses.tools()[n] for n in self.uses if n in uses.tools()]
            known = {p for d in decls for e in d.get('programs', []) for p in ([e] if isinstance(e, str) else e)}
            if tool not in known: raise KeyError(f'{tool} is no program of a tool in the case\'s `uses`')
        return subprocess.run([str(tool), *map(str, args)], capture_output=True, text=text, timeout=timeout, **kw)


def revision() -> str | None:
    """The commit whose natemu and fexc a benchmark measures (TESTKIT_BENCH_AT), None for this checkout."""
    return os.environ.get('TESTKIT_BENCH_AT') or None


def natemu() -> artifacts.Natemu:
    return artifacts.natemu_at(rev) if (rev := revision()) else artifacts.natemu()


@functools.cache
def _need(name: str) -> pathlib.Path:
    r = uses.requirement(name)
    if r is None: raise KeyError(f'{name} is a tool: ctx.run starts it')
    if rev := revision():
        if name == 'natemu': return natemu().entry
        if name == 'fexc': return artifacts.fexc_at(rev)
        if name in artifacts.RUNTIME_FEATURES: return artifacts.runtime_at(rev, name)
    return resources.fetch(name) if r.kind == 'resource' else inputs.RESOLVERS[name]() if r.kind == 'input' else artifacts.resolve(name)[0]


def build(name: str) -> tuple[pathlib.Path, pathlib.Path]:
    """(natemu-host, resident) of the build `name`."""
    if name == 'natemu': n = natemu()
    elif name == 'hooks': n = artifacts.hooks()
    elif name in artifacts.RUNTIME_FEATURES: return natemu().host, _need(name)
    else: raise KeyError(f'no build {name} to run a program with')
    return n.host, n.runtime


class Ctx(GroupsCtx):
    """`ctx` in `run` and `judge`: one group's. `launch` is the group's launch file, None for a case that starts no natemu;
    `check_id(check)` a check's full name."""

    def __init__(self, out: pathlib.Path, names: list[str], launch: pathlib.Path | None, check_id):
        super().__init__(out, names)
        self._launch, self._id = launch, check_id
        self.checks: list[tuple[Check, float]] = []         # each with its seconds: since the one before, or the start
        self._vms: list[VM] = []
        self._since = time.monotonic()

    def _work(self, name: str) -> pathlib.Path:
        """A new folder for the run or VM `name`: a race's later attempts get `name~2`, `name~3`, ..."""
        for n in itertools.count(1):
            try: (d := self.out / (folder_name(name) + (f'~{n}' if n > 1 else ''))).mkdir()
            except FileExistsError: continue
            return d

    @property
    def launch_file(self) -> pathlib.Path:
        """The case's rendered launch, for a test whose functions start natemu themselves (testkit.program_harness)."""
        if self._launch is None: raise RuntimeError('neither the suite nor the case has a `launch` table in family.toml')
        return self._launch

    def program(self, run: Run) -> Result:
        self._used(run.build)
        return self._program(run, self._work(run.name))

    def _program(self, run: Run, work: pathlib.Path) -> Result:
        (work / 'program.txt').write_text(run.program)
        words = launching.sets(run.sets)
        used = settings.Case.beside(self.launch_file).resolve(work.name, words)
        lf = LaunchFile(used.table)
        for k, v in run.sets.items():
            if f'{k}={settings.word(v)}' in used.words: lf.set(k, v)
        cmd = program_harness.command(*build(run.build), self.need('fexc'), work / 'program.txt', work, self._launch, words, run.options)
        t0 = time.monotonic()
        if run.timed:       # execute's timeout would kill /usr/bin/time alone
            status, late = program_harness.logged(['/usr/bin/time', '-lp', *cmd], work, run.deadline)
            out, err = ((work / f).read_text(errors='replace') for f in ('stdout.log', 'stderr.log'))
            r = program_harness.Run('timeout' if late else status, json.loads(out) if status == 0 and not late and out.strip() else None, out, err)
        else:
            r = program_harness.execute(cmd, run.deadline)
            for file, text in (('stdout.log', r.stdout), ('stderr.log', r.stderr)): (work / file).write_text(text)     # what a failure is explained from
        return Result(lf, r.returncode, r.report, r.stdout, r.stderr, time.monotonic() - t0, work)

    def programs(self, runs: Iterable[Run], concurrent: int = 1) -> dict[str, Result]:
        """{run name: Result}, `concurrent` of them at once (the case's `needs` claims the cores)."""
        runs = list(runs)
        names = [r.name for r in runs]
        if twice := sorted({n for n in names if names.count(n) > 1}): raise ValueError(f'runs named twice: {", ".join(twice)}')
        for r in runs: self._used(r.build)
        works = [self._work(n) for n in names]
        with ThreadPoolExecutor(concurrent) as pool: return dict(zip(names, pool.map(self._program, runs, works)))

    def natemu(self, launch: LaunchFile | None = None, name: str | pathlib.Path = 'vm', file_limit: int | None = None) -> 'VM':
        """A VM for a `with` block, its files in out/NAME (or in `name` itself, a path under `out`): `launch` is the case's
        (`case.launch`) with what the test sets, None the case's own; it runs the framework's fexc and resident unless the launch
        names others. `file_limit`: no file it writes may pass that many bytes (a full disk). Whatever still runs when the
        group ends is stopped."""
        self._used('natemu')
        launch = copy.deepcopy(launch) if launch else LaunchFile.load(self.launch_file)      # a VM writes its paths into its own
        n = natemu()
        if 'fexc' in self.uses:
            for key, file in (('engine.fexc', self.need('fexc')), ('engine.runtime', n.runtime)):
                if not launch.get(key): launch.set(key, str(file))
        vm = VM(n.stub, launch, name if isinstance(name, pathlib.Path) else self._work(name), file_limit)
        self._vms.append(vm)
        return vm

    def check(self, c: Check) -> None:
        if c.outcome not in results.OUTCOMES: raise ValueError(f'{c.name}: no outcome {c.outcome!r}')
        now = time.monotonic()
        self.checks.append((c, now - self._since))
        self._since = now
        print(f'{c.name}: {c.outcome} {"; ".join(map(str, c.diffs))[:300]} {c.note}'.rstrip(), flush=True)

    def metric(self, name: str, value, unit: str, check: str | None = None, better: str | None = None, labels: dict | None = None,
               note: str = '') -> None:
        """One number (testkit/metrics.py), of `check` or, without it, of the group; `better` is `lower` or `higher`. The guest's
        vCPUs, RAM and command line come from the case's launch."""
        lf = LaunchFile.load(self.launch_file)
        metrics.record(self.out, name, value, unit, better, labels=labels, note=note, check=check and self._id(check),
                       settings={'vcpus': lf.get('machine.vcpus', 1), 'ram_mib': program_harness.ram_bytes(types.SimpleNamespace(launch=self._launch)) >> 20,
                                 'cmdline': lf.get('boot.kernel.cmdline')})

    def close(self) -> None:
        for vm in self._vms: vm.close()


class VM(launching.Natemu):
    """testkit.launch.Natemu, stopped with its worker. With `serial.stdin` in the launch, `proc.stdin` writes to the guest's
    console and its output is in serial.log as for any other."""

    def __init__(self, binary, launch, workdir, file_limit: int | None = None):
        def limited():
            signal.signal(signal.SIGXFSZ, signal.SIG_IGN)       # the write fails, as on a full disk
            resource.setrlimit(resource.RLIMIT_FSIZE, (file_limit, file_limit))
        super().__init__(binary, launch, workdir, preexec_fn=limited if file_limit else None)
        if self.launch.get('serial.stdin'): self.stdin = subprocess.PIPE

    def start(self) -> 'VM':
        from testkit.harness import campaign        # stops it when this worker is told to stop, or is killed outright
        super().start()
        campaign._LIVE.add(self.proc); campaign._record_group(self.proc, str(self.binary))
        return self

    def stop(self) -> int | None:
        from testkit.harness import campaign
        status = super().stop()
        if self.proc is not None: campaign._LIVE.discard(self.proc); campaign._record_group(self.proc, '')
        return status

    def close(self) -> None:
        if self.proc is None: return
        self.stop()
        if self.proc.stdin:
            try: self.proc.stdin.close()
            except BrokenPipeError: pass

    def __exit__(self, *exc) -> None:
        self.close()
