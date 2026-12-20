"""Benchmarks (spec R3.6, R3.7) and the debug tier's profiles (`tier = "debug"`): each runs its tools/bench or tests/bench
script unchanged, alone on the machine, and reports where its numbers are. Numbers are kept per
machine (<run>/bench/<machine>/<case>/) and never compared across machines. Baseline caching and the drift canary (R3.7) are not part of this wrapper yet.

    [[suite]] kind = "bench"  harness = "bench"  tier = "bench"  params = { timeout = SECONDS }
    [suite.cases.<name>]  argv = [...]  needs = ["{io5_inputs}/..."]  env = { NAME = "..." }  timeout = N
                          remote = true  (its VM runs on the x86 machine: no exclusive window; runs only when seeding,
                          TESTKIT_SEED_ANSWERS=1 NATEMU_X86_HOST=user@host, and is skipped otherwise)
Placeholders (in argv, env and needs): {out} {fexc} {natemu} {runtime} {host} {kernel}, and these, each built only
when a case of the suite uses it (and then prepared before the run starts):
    {bench_image}       the benchmark initramfs (artifacts.bench_image)
    {runtime_perf}      the resident built with its `perf` feature (artifacts.perf_runtime), for profile cases
    {runtime_profile}   the resident built with its `perf` and `profile` features (artifacts.profile_runtime), for
                        sampling cases (the EL0 sampler: `--sample-us`)
                        (both at the revision of a TESTKIT_BENCH_AT round, as its host and fexc: artifacts.runtime_at)
    {runtime_pcid}      the resident built with its `pcid-study` feature (artifacts.pcid_runtime), for the PCID study case
    {sample_us}         the sampling cases' interval in us: SAMPLE_US, or TESTKIT_SAMPLE_US for one run
    {natemu_entry}      this checkout's natemu build folder, laid out like cargo's target folder (artifacts.natemu)
    {io5_inputs}        a writable clone, in the case folder, of inputs.io5_inputs() (an APFS clone: no space until written)
    {paper_inputs}      inputs.paper_inputs(), read-only: the Paper and Mojang jars and the guest's Debian packages
    {geekbench_inputs}  inputs.geekbench_inputs(), read-only: Geekbench 7.1.2 unpacked into a read-only ext4 disk image
    {display_inputs}    inputs.display_inputs(), read-only: the display cases' kernel and initramfs with kms_pattern
    {glmark2_inputs}    inputs.glmark2_inputs(), read-only: the glmark2 cases' guest userland (glmark2, llvmpipe, Xvfb)
    {web_tooling_inputs}  inputs.web_tooling_inputs(), read-only: the Web Tooling case's guest userland (Node.js, the bundle)
    {speedometer_inputs}  inputs.speedometer_inputs(), read-only: the Speedometer cases' guest userland (Firefox, Speedometer)
    {desktop_inputs}    inputs.desktop_inputs(), read-only: the desktop profile's disk, initramfs and ELF files (KDE Plasma)
    {kernel_symbols}    inputs.kernel_symbols(), read-only: the booted kernel's text symbols (the EL0 sampler's report)
    {qemu_system}       the pinned qemu-system-x86_64 binary
    {qemu_img}          the pinned QEMU build's qemu-img (artifacts.qemu_system)
    {launch}            the case's launch file: [suite.launch] and [suite.cases.<name>.launch] (testkit.launchfile), rendered
                        with these placeholders, {compile_cache} and the matrix, written to {out}/launch.toml; a case with
                        a launch table needs builds that read it: a TESTKIT_BENCH_AT revision must have crates/launch/
                        (launch_error())

Benchmarks keep the machine they have always measured: a case that starts the `natemu` CLI (its argv names {natemu} or
{natemu_entry}, this run's build) gets the platform devices off (pvpanic, SMBIOS, the 8042: PLATFORM_OFF) as its
runner's `--natemu-set KEY=VALUE` (natemu's `--set`): each device whose key that build's source tree has (platform_off()). Cases that start natemu-host ({host}) need
nothing: its devices are off unless asked for.
"""
import os
import pathlib
import shutil
import subprocess
import sys
import time

from testkit import artifacts, host, inputs, launchfile, paths, resources
from testkit.family import Needs
from testkit.harness import CaseResult, Requirement, runner

INPUTS = {'io5_inputs': 'io5-inputs',                                                          # placeholder -> input name
          'paper_inputs': 'paper-inputs', 'geekbench_inputs': 'geekbench-inputs',
          'display_inputs': 'display-inputs',
          'kernel_symbols': 'kernel-symbols', 'glmark2_inputs': 'glmark2-inputs',
          'web_tooling_inputs': 'web-tooling-inputs', 'speedometer_inputs': 'speedometer-inputs',
          'desktop_inputs': 'desktop-inputs'}
INPUT_FNS = {'io5-inputs': lambda: inputs.io5_inputs(), 'paper-inputs': lambda: inputs.paper_inputs(),
             'geekbench-inputs': lambda: inputs.geekbench_inputs(),
             'display-inputs': lambda: inputs.display_inputs(), 'kernel-symbols': lambda: inputs.kernel_symbols(),
             'glmark2-inputs': lambda: inputs.glmark2_inputs(), 'web-tooling-inputs': lambda: inputs.web_tooling_inputs(),
             'speedometer-inputs': lambda: inputs.speedometer_inputs(), 'desktop-inputs': lambda: inputs.desktop_inputs()}
# Given as a writable clone: run_io5.py run clones disk.raw (keeping its mode) and grows the clone to 16 GiB.
WRITABLE = {'io5_inputs'}


def _text(spec) -> str:
    return ' '.join([*spec['argv'], *spec.get('env', {}).values(), *spec.get('needs', []),
                     *(f'{{{p}}}' for p in launchfile.placeholders(spec.get('launch') or {}))])


def _with_suite(suite, spec) -> dict:
    """The spec with the suite's launch table merged under its own (what its placeholders see)."""
    return dict(spec, launch=launchfile.merge(suite.launch, spec.get('launch') or {})) if suite.launch else spec


def _uses(spec, name) -> bool:
    return '{' + name + '}' in _text(spec)


PLATFORM_KEYS = ('machine.pvpanic', 'machine.smbios', 'machine.ps2')
PLATFORM_OFF = tuple(f'{k}=false' for k in PLATFORM_KEYS)
CLI_CONFIG = 'crates/cli/src/config.rs'
LAUNCH_CONFIG = 'crates/launch/src/config.rs'    # where config.rs lives from the natemu-launch crate on


def platform_off(rev: str | None = None, root: pathlib.Path | None = None) -> list[str]:
    """`KEY=false` for each of PLATFORM_KEYS that the source tree a natemu build came from names in
    crates/cli/src/config.rs: the worktree's for this checkout's build (rev None; artifacts.natemu() builds the worktree
    as it is), the commit's for `rev` (artifacts.natemu_at: a TESTKIT_BENCH_AT round). Per key, so
    a commit that has some of the devices (each on by default) runs with those off. A text check of the tree, never a
    run of the build: an older build has no such keys and refuses an unknown --set key, so it gets none (and runs as it
    always did)."""
    root = root or paths.repo_root()
    text = ''
    for rel in (LAUNCH_CONFIG, CLI_CONFIG):
        if rev is None:
            f = root / rel
            text += f.read_text(errors='replace') if f.is_file() else ''
        else:
            # No config.rs at `rev` (an older tree) is no key; an unknown `rev` already fails in artifacts.natemu_at.
            r = subprocess.run(['git', '-C', str(root), 'show', f'{rev}:{rel}'], capture_output=True, text=True)
            text += r.stdout if r.returncode == 0 else ''
    return [f'{k}=false' for k in PLATFORM_KEYS if k in text]


def _platform_args(spec, rev: str | None) -> list[str]:
    """The runner options that turn the platform devices off in the case's natemu CLI builds (module docstring)."""
    out = []
    if _uses(spec, 'natemu') or _uses(spec, 'natemu_entry'):
        out += [w for kv in platform_off(rev) for w in ('--natemu-set', kv)]
    return out


VCPUS_ENV = 'TESTKIT_BENCH_VCPUS'  # {vcpus} in a case's argv (the guest benchmarks): 1 unless set
SAMPLE_US_ENV = 'TESTKIT_SAMPLE_US'  # {sample_us} in a case's argv (the EL0 sampler's interval in us): SAMPLE_US unless set
SAMPLE_US = '250'
AT_ENV = 'TESTKIT_BENCH_AT'      # a revision: the run measures natemu and fexc as committed there (the same cases and inputs)
# The placeholders a bench case's argv and launch table may use besides {launch}, {compile_cache} and the matrix.
NAMES = frozenset({'out', 'fexc', 'natemu', 'runtime', 'host', 'vcpus', 'sample_us', 'kernel', 'bench_image',
                   'natemu_entry', 'runtime_perf', 'runtime_profile', 'runtime_pcid', 'qemu_system',
                   'qemu_img', *INPUTS})


def reads_launch_files(rev: str, root: pathlib.Path | None = None) -> bool:
    """The build at `rev` has crates/launch/, so it reads the launch format the framework renders."""
    return subprocess.run(['git', '-C', str(root or paths.repo_root()), 'cat-file', '-e', f'{rev}:crates/launch'],
                          capture_output=True).returncode == 0


class Bench:
    def cases(self, fam, suite):
        return list(suite.extra.get('cases', {}))

    def case_timeout(self, fam, suite, case):
        """The case's own `timeout` (seconds), else None: the suite's `params.timeout` applies (as the runner harness)."""
        return suite.extra['cases'][case].get('timeout')

    def case_needs(self, fam, suite, case, variant=None):
        if suite.extra['cases'][case].get('remote'):       # `remote = true`: the case's VM runs on another machine and times
            return Needs(cores=1)                          # nothing here (io5-solo32-reference); it only waits, on one core
        return Needs(exclusive=True, why='measures wall-clock time: nothing else may run')

    def launch_error(self, fam, suite, case, variant, place):
        spec = suite.extra['cases'][case]
        settings = place.natemu_settings()
        why = launchfile.collection_error(suite, spec, variant, settings, NAMES, any('{launch}' in a for a in spec['argv']))
        if why or launchfile.case_launch(suite, spec, settings) is None: return why
        rev = os.environ.get(AT_ENV)
        if rev and not reads_launch_files(rev):
            return f'{rev} has no crates/launch/: a build before crates/launch cannot read this launch format'
        return None

    def requirements(self, fam, suite, variant):
        reqs = [Requirement('artifact', 'natemu'), Requirement('artifact', 'fexc'), Requirement('resource', 'debian-kernel'),
                runner.TARGET]
        for spec in suite.extra.get('cases', {}).values():
            spec = _with_suite(suite, spec)
            if _uses(spec, 'bench_image'): reqs.append(Requirement('artifact', 'bench-image'))
            if _uses(spec, 'runtime_perf'): reqs.append(Requirement('artifact', 'perf-runtime'))
            if _uses(spec, 'runtime_profile'): reqs.append(Requirement('artifact', 'profile-runtime'))
            if _uses(spec, 'runtime_pcid'): reqs.append(Requirement('artifact', 'pcid-runtime'))
            reqs += [Requirement('input', n) for p, n in INPUTS.items() if _uses(spec, p)]
            if _uses(spec, 'qemu_img') or _uses(spec, 'qemu_system'): reqs.append(Requirement('artifact', 'qemu-system'))
        return list(dict.fromkeys(reqs))

    def resolve(self, req):
        if req.kind == 'resource': return [resources.fetch(req.name)]
        if req == runner.TARGET: return runner.resolve_target(req)
        if req.kind == 'input': return [INPUT_FNS[req.name]()]
        return artifacts.resolve(req.name)

    def _subst(self, s, d):
        return s.format(**d)

    def _values(self, spec, d, n, fexc, rev=None) -> dict:
        vals = {'out': d, 'fexc': fexc, 'natemu': n.stub, 'runtime': n.runtime, 'host': n.host, 'vcpus': os.environ.get(VCPUS_ENV, '1'), 'sample_us': os.environ.get(SAMPLE_US_ENV, SAMPLE_US),
                'kernel': resources.fetch('debian-kernel'),
                'bench_image': artifacts.bench_image() if _uses(spec, 'bench_image') else ''}
        if _uses(spec, 'natemu_entry'): vals['natemu_entry'] = n.entry
        # A TESTKIT_BENCH_AT round (`rev`) runs the profiling residents of that revision too, beside its host.
        if _uses(spec, 'runtime_perf'): vals['runtime_perf'] = artifacts.runtime_at(rev, 'perf-runtime') if rev else artifacts.perf_runtime()
        if _uses(spec, 'runtime_profile'):
            vals['runtime_profile'] = artifacts.runtime_at(rev, 'profile-runtime') if rev else artifacts.profile_runtime()
        if _uses(spec, 'runtime_pcid'): vals['runtime_pcid'] = artifacts.pcid_runtime()
        if _uses(spec, 'qemu_system'): vals['qemu_system'] = artifacts.qemu_system() / 'qemu-system-x86_64'
        if _uses(spec, 'qemu_img'): vals['qemu_img'] = artifacts.qemu_system() / 'qemu-img'
        for p, name in INPUTS.items():
            if not _uses(spec, p): continue
            src = INPUT_FNS[name]()
            if p in WRITABLE:
                dest = d / 'inputs-src' / name
                if dest.exists(): shutil.rmtree(dest)
                dest.parent.mkdir(parents=True, exist_ok=True)
                inputs.writable_clone(src, dest)
                src = dest
            vals[p] = src
        return vals

    def run(self, batch, config):
        from testkit import runloop
        n, fexc = artifacts.natemu(), artifacts.fexc()
        rev = os.environ.get(AT_ENV) or None
        if rev: n, fexc = artifacts.natemu_at(rev), artifacts.fexc_at(rev)     # a baseline round
        h = host.detect()
        out = {}
        for it in batch:
            spec = it.suite.extra['cases'][it.case]
            d = runloop.run_dir(config) / 'bench' / h.machine_id / it.case
            d.mkdir(parents=True, exist_ok=True)
            spec = dict(spec, argv=[*spec['argv'], *_platform_args(_with_suite(it.suite, spec), rev)])
            vals = self._values(_with_suite(it.suite, spec), d, n, fexc, rev)
            missing = [p for p in (self._subst(x, vals) for x in spec.get('needs', [])) if not pathlib.Path(p).exists()]
            if missing:
                out[it.nodeid] = CaseResult('skipped', f'needs {missing[0]} (not on this machine)', 'not-runnable'); continue
            if spec.get('remote') and not (os.environ.get('TESTKIT_SEED_ANSWERS') and os.environ.get('NATEMU_X86_HOST')):
                out[it.nodeid] = CaseResult('skipped', 'records a reference on the x86 machine: only with TESTKIT_SEED_ANSWERS=1 '
                                                       'NATEMU_X86_HOST=user@host', 'not-runnable'); continue
            table = launchfile.case_launch(it.suite, spec, runner.placement_settings(it))   # checked at collection
            launch = None
            if table is not None:
                launch = vals['launch'] = launchfile.write(
                    launchfile.render(table, dict(vals, compile_cache=artifacts.compile_cache(n)),
                                      launchfile.matrix_values(it.variant)), d / 'launch.toml')
            argv = [self._subst(a, vals) for a in spec['argv']]
            env = dict(os.environ, NATEMU_PREBUILT='1', NATEMU_VM_LOCK_HELD='1',
                       **{k: self._subst(v, vals) for k, v in spec.get('env', {}).items()})
            # this interpreter's folder first, as the runner harness does: a case's `python3` must find testkit's
            # dependencies (tomli_w), not an older system python3 without them
            env['PATH'] = f'{pathlib.Path(sys.executable).parent}:{env.get("PATH", "")}'
            t0 = time.time()
            with open(d / 'log.txt', 'wb') as f:
                if launch: f.write(runner.command_header(argv, env, launch).encode()); f.flush()
                r = subprocess.run(argv, cwd=paths.repo_root(), env=env, stdout=f, stderr=subprocess.STDOUT)
            took = time.time() - t0
            tail = (d / 'log.txt').read_text(errors='replace').strip().splitlines()[-6:]
            if r.returncode == 3:
                out[it.nodeid] = CaseResult('failed', f'contended: another VM ran during the measurement; {d}'); continue
            if r.returncode != 0:
                out[it.nodeid] = CaseResult('failed', f'exit {r.returncode} after {took:.0f} s; log {d / "log.txt"}\n' + '\n'.join(tail))
                continue
            built = ''
            if vals['bench_image']:
                bt = pathlib.Path(vals['bench_image']).parent / 'builder.txt'
                built = f'; image built by {bt.read_text().strip()}' if bt.exists() else ''
            out[it.nodeid] = CaseResult('passed', f'{took:.0f} s on {h.chip}{built}; numbers in {d}', 'measured')
        return out


HARNESS = Bench()
