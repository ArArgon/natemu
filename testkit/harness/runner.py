"""Runner scripts (spec R13.2): a case runs one tests/<family>/run_*.py invocation, unchanged in what it
checks, with its inputs from the framework's input root (testkit.inputs; NATEMU_RAW_ROOT points there, never at
natemu-raw), its writable state in the machine's state folder (NATEMU_STATE_ROOT), and its QEMU answers in locked mode
(NATEMU_ANSWERS=locked, the family's tests.lock [answers]): it never starts QEMU. Seeding is a run with
TESTKIT_SEED_ANSWERS=1 (QEMU runs, each case's answers go to <run>/answers/<case>.jsonl), then
`natemu-test lock FAMILY --from-run RUN [RUN ...]` (tools/reference/answers.py); two seeding runs keep only the provisional
answers both agree on. Each case reports per case where the runner
writes per-case results (`adapters` below); a runner that writes none is judged by its exit status alone, and says so.
A passed case's output folder is deleted when it ends (`drop_outputs`); a failed case's stays in <run>/out/<case>.

    [[suite]] kind = "judged"  harness = "runner"
    [suite.cases.<name>]  argv = ["tests/<family>/run_x.py", "--fexc", "{fexc}", "--out", "{out}", ...]   (also {raw}: the input root,
                          {natemu_entry}, {natemu_host}, {natemu_stub}, {natemu_runtime}: the framework's builds; {fex_asm}: FEX's
                          unittests/ASM at the pin; {fexc_base}: fexc as the checkout's merge base with main has it;
                          {runtime_profile}: the resident built with its `perf` and `profile` features)
                          needs = {...}  smoke = true  judge = "judges:name"  results = "results.json"
                          (the judge sees exit 1; judge_on_zero = true also sends it exit 0: a negative control)
                          timeout = N  (seconds, this case only; else the suite's params.timeout, default 3600)
    [suite.launch], [suite.cases.<name>.launch]   natemu's launch table (testkit.launchfile): rendered with the argv's
                          placeholders, {compile_cache} and the matrix, written to {out}/launch.toml before the case
                          starts and passed as {launch}; the case's log ends its header with the file

With --diff, a case that failed on an answer locked as a hash only (answers.HASH_ONLY: too large to keep inline, so
locked mode can say only that it differs) runs once more with live QEMU answers (NATEMU_ANSWERS=live), whose
field-by-field comparison says what differs; that rerun's log is added to the message and its verdict is not counted.
"""
import contextlib
import fcntl
import filecmp
import fnmatch
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time

from testkit import artifacts, launchfile, paths
from testkit.family import Needs
from testkit.harness import CaseResult, Requirement, SubResult

# The signed binaries of the framework's natemu build, where runners that build natemu themselves (`builds = true`: l1,
# l2, l2-iasl, boot-smoke) leave theirs: the worktree's target/. Those cases hold the worktree's build lock exclusively
# and put the signed binaries back afterwards; every other case holds it shared.
TARGET = Requirement('target', 'signed')
LAYOUT = ('release/natemu-host', 'release/natemu', 'aarch64-unknown-none/release/natemu-runtime')


def target_dir() -> pathlib.Path:
    return pathlib.Path(os.environ.get('CARGO_TARGET_DIR', paths.repo_root() / 'target'))


def install_signed(n) -> None:
    """Put the artifact's signed binaries into the worktree's target/ (clones, no copy cost)."""
    t = target_dir()
    for rel in LAYOUT:
        dst = t / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        tmp = dst.with_name(dst.name + f'.testkit-{os.getpid()}')
        subprocess.run(['cp', '-c', str(n.entry / rel), str(tmp)], check=True)
        os.chmod(tmp, 0o755)
        os.replace(tmp, dst)


@contextlib.contextmanager
def build_lock(exclusive: bool):
    f = paths.repo_root() / '.natemu' / 'build.lock'
    f.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(f, os.O_RDWR | os.O_CREAT, 0o644)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH); yield
    finally:
        fcntl.flock(fd, fcntl.LOCK_UN); os.close(fd)


def installed(n) -> bool:
    """The worktree's target/ already holds exactly the artifact's signed binaries."""
    t = target_dir()
    return all((t / rel).is_file() and filecmp.cmp(n.entry / rel, t / rel, shallow=False) for rel in LAYOUT)


def resolve_target(req) -> list:
    """Install the signed binaries, under the build lock held exclusively, unless they are in place already. Every
    running runner case holds that lock shared, so while another run is going an exclusive wait may not end (seen: a
    boot run's preparation waited 71 s behind a gate's cases): a run whose target/ is current does not wait at all."""
    n = artifacts.natemu()
    if installed(n): return []
    with build_lock(True):
        if not installed(n): install_signed(n)
    return []


# The placeholders a runner case's argv and launch table may use besides {launch}, {compile_cache} and the matrix.
NAMES = frozenset({'fexc', 'out', 'natemu_entry', 'natemu_host', 'natemu_stub', 'natemu_runtime', 'raw', 'fex_asm',
                   'fexc_base', 'runtime_profile'})


def placement_settings(it) -> dict:
    """The settings the item's placement gives natemu (a hidden host feature), as dotted keys."""
    return dict(getattr(getattr(it, 'place', None), 'settings', ()))


def _state_root() -> pathlib.Path:
    d = paths.state_dir() / 'runner-state'
    d.mkdir(parents=True, exist_ok=True)
    return d


def _input_root():
    try:
        from testkit import inputs
    except ImportError:
        return None
    return inputs.root()


# --- per-case adapters: each turns one results shape into [(name, outcome, message)] or returns None ---

def _shape_results_list(d):
    if isinstance(d, dict) and isinstance(d.get('results'), list) and d['results'] and 'name' in d['results'][0]:
        out = []
        for r in d['results']:
            o = r.get('outcome') or ('match' if r.get('ok') else 'fail')
            out.append((r['name'], 'passed' if o in ('match', 'ok', 'pass', 'deviated', 'excluded') else
                        'skipped' if o in ('unsupported', 'skip') else 'failed',
                        '; '.join(map(str, r.get('diffs') or r.get('problems') or r.get('errors') or []))[:2000]))
        return out
    return None


def _shape_top_list(d):
    if isinstance(d, list) and d and isinstance(d[0], dict) and 'name' in d[0]:
        out = []
        for r in d:
            bad = r.get('problems') or r.get('errors') or ([] if r.get('ok', True) else ['not ok'])
            out.append((r['name'], 'failed' if bad else 'passed', '; '.join(map(str, bad))[:2000]))
        return out
    return None


def _shape_pass_map(d):
    if isinstance(d, dict) and isinstance(d.get('pass'), (list, dict)):
        p = d['pass']
        if isinstance(p, dict):
            return [(k, 'passed' if v else 'failed', '; '.join(d.get('reasons', {}).get(k, []))) for k, v in p.items()]
    return None


def _shape_single(d):
    """One whole-run result, {"pass": bool, "errors": [...]} (run_io_stress, run_io_lifecycle_stress): a single entry."""
    if isinstance(d, dict) and isinstance(d.get('pass'), bool):
        return [('result', 'passed' if d['pass'] else 'failed', '; '.join(map(str, d.get('errors') or [])))]
    return None


ADAPTERS = (_shape_results_list, _shape_top_list, _shape_pass_map, _shape_single)


def per_case(out_dir: pathlib.Path, name: str) -> list | None:
    f = out_dir / name
    if not f.exists(): return None
    try: d = json.loads(f.read_text())
    except ValueError: return None
    for a in ADAPTERS:
        if (r := a(d)) is not None: return r
    return None


def drop_outputs(o: pathlib.Path) -> None:
    """A passed case's output folder goes (gate runs left 4 GB of them); its log in <run>/runner/ stays. A failed case
    keeps its outputs, and TESTKIT_KEEP_OUTPUTS=1 (`run --keep-outputs`) keeps every case's."""
    if os.environ.get('TESTKIT_KEEP_OUTPUTS') == '1': return
    for d in (o, o.with_name(o.name + '.first')):
        shutil.rmtree(d, ignore_errors=True)


class Runner:
    def cases(self, fam, suite):
        return list(suite.extra.get('cases', {}))

    def _spec(self, suite, case):
        return suite.extra['cases'][case]

    def case_timeout(self, fam, suite, case):
        """The case's own `timeout` (seconds), else None: the suite's `params.timeout` applies."""
        return self._spec(suite, case).get('timeout')

    def case_needs(self, fam, suite, case, variant=None):
        n = dict(self._spec(suite, case).get('needs', {}))
        return Needs(**n) if n else suite.needs

    def is_smoke(self, case):
        return False

    def launch_error(self, fam, suite, case, variant, place):
        spec = self._spec(suite, case)
        return launchfile.collection_error(suite, spec, variant, dict(getattr(place, 'settings', ())), NAMES,
                                           any('{launch}' in a for a in spec['argv']))

    def requirements(self, fam, suite, variant):
        reqs = [Requirement('artifact', 'natemu'), Requirement('artifact', 'fexc'), TARGET,
                Requirement('artifact', 'qemu-system'), Requirement('artifact', 'fex-asm')]
        return reqs + [Requirement('input-root', 'root')]

    def resolve(self, req):
        if req.kind == 'input-root':
            r = _input_root()
            return [r] if r else []
        if req == TARGET: return resolve_target(req)
        return artifacts.resolve(req.name)

    def run(self, batch, config):
        from testkit import runloop
        out = {}
        n, fexc = artifacts.natemu(), artifacts.fexc()
        rundir = runloop.run_dir(config)
        root = _input_root()
        if root is None: raise RuntimeError('the input root (testkit.inputs) is not available: runner cases need it')
        for it in batch:
            spec = self._spec(it.suite, it.case)
            o = rundir / 'out' / it.case
            table = launchfile.case_launch(it.suite, spec, placement_settings(it))     # checked at collection
            used = launchfile.placeholders(table) if table else set()
            uses = lambda name: name in used or any('{' + name + '}' in x for x in spec['argv'])
            extra = {'fex_asm': artifacts.fex_asm()}        # FEX's unittests/ASM at the pin ({fex_asm}, NATEMU_FEX_ASM)
            # {fexc_base}: fexc as this checkout's base commit has it (the replay check's old compiler).
            # ponytail: built here, at its case's turn (about 30 s once per base, then cached), not among the requirements:
            # those are per suite, and one case of one suite wants it.
            if uses('fexc_base'): extra['fexc_base'] = artifacts.fexc_at(artifacts.base_rev())
            # {runtime_profile}: the resident built with its `perf` and `profile` features (the static stack check of the
            # sampler's IRQ path); built at its case's turn, as {fexc_base}.
            if uses('runtime_profile'): extra['runtime_profile'] = artifacts.profile_runtime()
            vals = dict(fexc=fexc, out=o, natemu_entry=n.entry, natemu_host=n.host, natemu_stub=n.stub, natemu_runtime=n.runtime,
                        raw=root, **extra)
            write_launch = None
            if table is not None:
                vals['launch'] = o / 'launch.toml'
                rendered = dict(vals, compile_cache=artifacts.compile_cache(n))
                matrix = launchfile.matrix_values(it.variant)
                write_launch = lambda d, table=table, rendered=rendered, matrix=matrix: launchfile.write(
                    launchfile.render(table, dict(rendered, out=d), matrix), d / 'launch.toml')
            argv = [a.format(**vals) for a in spec['argv']]
            if argv[0].endswith('.py'): argv = [sys.executable, *argv]
            env = dict(os.environ, NATEMU_PREBUILT='1', NATEMU_VM_LOCK_HELD='1', NATEMU_STATE_ROOT=str(_state_root()),
                       NATEMU_ANSWERS='locked', NATEMU_ANSWERS_LOCK=str(it.fam.dir / 'tests.lock'),
                       NATEMU_REFERENCE_BACKEND='apple', NATEMU_COMPILE_CACHE=str(artifacts.compile_cache(n)),
                       **{k: str(v) for k, v in spec.get('env', {}).items()})
            if root: env['NATEMU_RAW_ROOT'] = str(root)
            (rundir / 'answers-used').mkdir(exist_ok=True)     # the lock keys this case looked up (pruning a lock)
            env['NATEMU_ANSWERS_USED'] = str(rundir / 'answers-used' / f'{it.case}.txt')
            env['NATEMU_FEX_ASM'] = str(extra['fex_asm'])
            if os.environ.get('TESTKIT_SEED_ANSWERS') == '1':     # seeding (`natemu-test lock FAMILY --from-run RUN`)
                (rundir / 'answers').mkdir(exist_ok=True)
                env.update(NATEMU_ANSWERS='seed', NATEMU_ANSWERS_LOG=str(rundir / 'answers' / f'{it.case}.jsonl'))
            qbin = artifacts.qemu_system()           # the pinned QEMU 11.1.2 build (system mode and qemu-img)
            env.update(NATEMU_QEMU_SYSTEM=str(qbin / 'qemu-system-x86_64'), NATEMU_QEMU_IMG=str(qbin / 'qemu-img'),
                       NATEMU_QEMU_PIN='qemu-system 11.1.2 src',
                       # this interpreter's folder too: a case written `env X=... python3 tools/run_x.py` and a runner's own `python3` children
                       # must not get an older system python3 (/usr/bin's 3.9 has no tomllib, which locked answers read)
                       PATH=f'{qbin}:{pathlib.Path(sys.executable).parent}:{env.get("PATH", "")}')
            builder = spec.get('builds', False)
            if not builder: env['CARGO_TARGET_DIR'] = str(n.entry)   # runners that find natemu in the target folder get this build
            attempts = 2 if spec.get('rerun', it.suite.rerun) else 1
            notes, ok = [], False
            for k in range(attempts):
                with build_lock(builder):
                    ok, note = self.once(argv, env, o, rundir, it.case, k, spec, it, write_launch)
                    if builder: install_signed(n)
                notes.append(note)
                if ok: break
            last = rundir / 'runner' / (it.case + ('.rerun' if k else '') + '.log')
            if not ok and config.getoption('diff', False) and last.exists() and needs_diff(last.read_text(errors='replace')):
                notes.append(self.diff_rerun(argv, env, o, rundir, it.case, write_launch))
            subs = per_case(o, spec.get('results', 'results.json'))
            if subs is None:
                notes.append('no per-case results')
            res = CaseResult('passed' if ok else 'failed', ' | '.join(notes),
                             sub=[SubResult(name, oc, msg) for name, oc, msg in (subs or [])])
            out[it.nodeid] = res
            if ok and all(oc != 'failed' for _, oc, _ in subs or []): drop_outputs(o)
        return out

    def diff_rerun(self, argv, env, o, rundir, case, write_launch=None) -> str:
        """--diff: run the case once more with live QEMU answers, into `<out>.diff`; the log's last lines say what differs."""
        log = rundir / 'runner' / f'{case}.diff.log'
        log.parent.mkdir(parents=True, exist_ok=True)
        live = {k: v for k, v in env.items() if k not in ('NATEMU_ANSWERS_LOCK', 'NATEMU_ANSWERS_USED')}
        live['NATEMU_ANSWERS'] = 'live'
        argv = [a.replace(str(o), str(o) + '.diff') for a in argv]
        if write_launch: write_launch(o.with_name(o.name + '.diff'))
        with open(log, 'wb') as f:
            r = subprocess.run(argv, cwd=paths.repo_root(), env=live, stdout=f, stderr=subprocess.STDOUT)
        if r.returncode == 0:
            return (f'--diff: rerun with live QEMU answers, the case passes. Either the locked answer is stale (natemu and '
                    f'QEMU agree now; reseed it with natemu-test lock) or natemu fails only sometimes (rerun the case '
                    f'without --diff to tell); log {log}')
        tail = [l for l in log.read_text(errors='replace').splitlines() if l.strip()][-DIFF_LINES:]
        return f'--diff, rerun with live QEMU answers (exit {r.returncode}; log {log}), what differs:\n' + '\n'.join(tail)

    def once(self, argv, env, o, rundir, case, attempt, spec, it, write_launch=None):
        log = rundir / 'runner' / (case + ('.rerun' if attempt else '') + '.log')
        log.parent.mkdir(parents=True, exist_ok=True)
        if attempt and o.exists(): o.rename(o.with_name(o.name + '.first'))
        launch = write_launch(o) if write_launch else None       # written just before the case starts, each attempt
        t0 = time.time()
        with open(log, 'wb') as f:
            f.write(command_header(argv, env, launch).encode()); f.flush()
            r = subprocess.run(argv, cwd=paths.repo_root(), env=env, stdout=f, stderr=subprocess.STDOUT)
        took = f'{time.time() - t0:.0f} s'
        text = log.read_text(errors='replace')
        if 'ANSWER-MISSING' in text:
            return False, f'answers not seeded for this runner (ANSWER-MISSING); log {log}'
        judged_zero = r.returncode == 0 and spec.get('judge') and spec.get('judge_on_zero')
        if r.returncode == 0 and not judged_zero: return True, f'exit 0 ({took})'
        if (r.returncode == 1 or judged_zero) and spec.get('judge'):
            from testkit import family as fammod
            mod, fn = spec['judge'].split(':')
            j = getattr(fammod._load_module(it.fam.dir / f'{mod}.py', f'testkit_judges_{it.fam.name}'), fn)
            ok, why = j(o)
            return ok, (f'judged: {why} ({took})' if ok else f'judge: {why}; log {log}')
        return False, f'exit {r.returncode} after {took}; log {log}'


def command_header(argv, env, launch: pathlib.Path | None = None) -> str:
    """The log's first lines: the command, the settings the framework gave it and the case's launch file (what to look at
    when debugging a case)."""
    import shlex
    keys = sorted(k for k in env if k.startswith(('NATEMU_', 'TESTKIT_')) or k == 'CARGO_TARGET_DIR')
    text = ('# testkit ran: ' + shlex.join(map(str, argv)) + '\n'
            + ''.join(f'#   {k}={env[k]}\n' for k in keys))
    if launch:
        text += f'# launch.toml: {launch}\n' + ''.join(f'#   {l}\n' for l in pathlib.Path(launch).read_text().splitlines())
    return text + '\n'


DIFF_LINES = 40


def needs_diff(log_text: str) -> bool:
    """The runner's log says an answer locked as a hash only differed (answers.HASH_ONLY)."""
    return 'differs from the locked answer (hash only' in log_text


HARNESS = Runner()
