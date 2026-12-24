"""The drivers' harness: what the framework decides per case. Its checks run in testkit/worker.py, their groups come from
testkit/groups.py; there is no `cases` or `run` here because every check of checks.lock is an item of its own."""
import os
import pathlib
import subprocess
import sys

from testkit import artifacts, driver as drivers, inputs, launchfile, paths, settings, uses
from testkit.family import Needs


def spec_of(suite, case: str) -> dict:
    return suite.extra['cases'][case]


# The placeholders a driver's launch table may use besides {compile_cache} and the matrix, each with the build that must be in `uses` and
# its file. A benchmark's are the revision's it measures (testkit/driver.py).
BUILDS = {'fexc_base': ('fexc-base', lambda: artifacts.fexc_base()),
          'hooks_host': ('hooks', lambda: artifacts.hooks().host), 'hooks_runtime': ('hooks', lambda: artifacts.hooks().runtime),
          **{'runtime_' + n.removesuffix('-runtime').replace('-', '_'): (n, lambda n=n: drivers.build(n)[1]) for n in artifacts.RUNTIME_FEATURES},
          'fexc': ('fexc', lambda: drivers._need('fexc')), 'natemu_runtime': ('natemu', lambda: drivers.natemu().runtime)}
NATEMU_BUILDS = {'natemu', 'hooks', *artifacts.RUNTIME_FEATURES}        # a case that starts a natemu has one in `uses`
PLATFORM_KEYS = ('machine.pvpanic', 'machine.smbios', 'machine.ps2')
CLI_CONFIG = 'crates/cli/src/config.rs'
LAUNCH_CONFIG = 'crates/launch/src/config.rs'    # where config.rs lives from the natemu-launch crate on


def platform_off(rev: str | None = None, root: pathlib.Path | None = None) -> list[str]:
    """Each of PLATFORM_KEYS that the source tree a natemu build came from names in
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
    return [k for k in PLATFORM_KEYS if k in text]


def reads_launch_files(rev: str, root: pathlib.Path | None = None) -> bool:
    """The build at `rev` has crates/launch/, so it reads the launch format the framework renders."""
    return subprocess.run(['git', '-C', str(root or paths.repo_root()), 'cat-file', '-e', f'{rev}:crates/launch'],
                          capture_output=True).returncode == 0


def launch_values(suite, case: str, names: list) -> dict:
    """The values of the placeholders the case's launch table uses."""
    used = launchfile.placeholders(launchfile.merge(suite.launch, spec_of(suite, case).get('launch') or {}))
    return {p: str(value()) for p, (build, value) in BUILDS.items() if p in used and build in names}


def defaults(suite) -> dict:
    """The framework's launch defaults: a benchmark keeps the machine it has always measured, without the platform devices."""
    return launchfile._nest({k: False for k in platform_off(drivers.revision())}) if suite.kind == 'bench' else {}


def _state_root() -> pathlib.Path:
    d = paths.state_dir() / 'runner-state'
    d.mkdir(parents=True, exist_ok=True)
    return d


def answers_env(fam, rundir: pathlib.Path, name: str) -> dict:
    """What tools/reference/answers.py reads: the family's locked answers, or where a seeding run records the case `name`'s."""
    (rundir / 'answers-used').mkdir(exist_ok=True)              # the lock keys the case looked up (pruning a lock)
    env = dict(NATEMU_ANSWERS='locked', NATEMU_ANSWERS_LOCK=str(fam.dir / 'tests.lock'), NATEMU_REFERENCE_BACKEND='apple',
               NATEMU_QEMU_PIN='qemu-system 11.1.2 src', NATEMU_ANSWERS_USED=str(rundir / 'answers-used' / f'{name}.txt'))
    if os.environ.get('TESTKIT_SEED_ANSWERS') == '1':           # `natemu-test lock FAMILY --from-run RUN`
        (rundir / 'answers').mkdir(exist_ok=True)
        env.update(NATEMU_ANSWERS='seed', NATEMU_ANSWERS_LOG=str(rundir / 'answers' / f'{name}.jsonl'))
    return env


def environment(fam, suite, case: str, rundir: pathlib.Path, live: bool = False) -> dict:
    """The environment of a process that runs the driver's code: what the libraries it shares with the older scripts still read
    from there, each only for a case whose `uses` names it. `live`: with QEMU's own answers instead of the locked ones (--diff)."""
    names = uses.declared(suite, case)
    env = dict(os.environ, NATEMU_VM_LOCK_HELD='1', NATEMU_STATE_ROOT=str(_state_root()), NATEMU_REF_CACHE='off',
               NATEMU_ASM_CACHE='off', NATEMU_QEMU_CACHE='off', **answers_env(fam, rundir, case))
    if live: env['NATEMU_ANSWERS'] = 'live'; del env['NATEMU_ANSWERS_LOCK'], env['NATEMU_ANSWERS_USED']
    env['NATEMU_RAW_ROOT'] = str(inputs.root() if 'input-root' in names or env['NATEMU_ANSWERS'] != 'locked' else
                                 paths.cache_root() / 'input-root' / 'not-in-uses')
    if suite.kind != 'bench': env.pop('TESTKIT_BENCH_AT', None)           # only a benchmark measures another revision
    first = [str(pathlib.Path(sys.executable).parent)]
    if 'fex-asm' in names: env['NATEMU_FEX_ASM'] = str(artifacts.fex_asm())
    if 'qemu-system' in names:
        q = artifacts.qemu_system()
        env.update(NATEMU_QEMU_SYSTEM=str(q / 'qemu-system-x86_64'), NATEMU_QEMU_IMG=str(q / 'qemu-img'))
        first.insert(0, str(q))
    env['PATH'] = ':'.join([*first, env.get('PATH', '')])
    return env


class Harness:
    def case_timeout(self, fam, suite, case) -> float:
        """Seconds one group may take."""
        return spec_of(suite, case).get('timeout', suite.timeout)

    def case_needs(self, fam, suite, case, variant=None) -> Needs:
        if n := spec_of(suite, case).get('needs'): return Needs(**n)        # also a benchmark's whose VM runs elsewhere
        return Needs(exclusive=True, why='measures wall-clock time: nothing else may run') if suite.kind == 'bench' else suite.needs

    def launch_error(self, fam, suite, case, variant, place) -> str | None:
        if suite.kind == 'bench' and (rev := drivers.revision()) and not reads_launch_files(rev):
            return f'{rev} has no crates/launch/: a build before crates/launch cannot read this launch format'
        if settings.RUN and (why := self.set_error(fam, suite, case, variant)): return why
        return launchfile.collection_error(suite, spec_of(suite, case), variant, place.natemu_settings(),
                                           set(BUILDS), defaults(suite))

    def set_error(self, fam, suite, case, variant) -> str | None:
        """Why the case cannot take the run's `--set`, whatever its launch says: a parameter it has not, or a setting for natemu
        where it starts none from a launch. A QEMU benchmark whose vCPUs are the run's (`vcpus` left open) takes machine.vcpus."""
        spec = spec_of(suite, case)
        try: params = drivers.params(drivers.load(spec.get('driver', suite.driver), fam.dir), suite, case, variant)
        except settings.SettingsError as e: return str(e)
        if (suite.launch or spec.get('launch')) and NATEMU_BUILDS & set(uses.declared(suite, case)): return None
        taken = {'machine.vcpus'} if suite.kind == 'bench' and getattr(params, 'vcpus', 1) is None else set()
        return next((f'--set {s}: this test starts no natemu from a launch' for s in settings.RUN if s.param is None and s.key not in taken), None)


HARNESS = Harness()
