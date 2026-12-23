"""Direct HVF probe. The normal resident assigns disjoint ASIDs and cannot exercise this case."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402
import subprocess
from testkit import paths, resources, runloop
from testkit.harness import CaseResult, Requirement


def build(out, inputs):
    source, plist = inputs
    binary = out / 'hvf-asid'
    subprocess.run(['xcrun', 'clang', '-O2', '-Wall', '-Werror', source, '-framework', 'Hypervisor',
                    '-o', binary], check=True)
    subprocess.run(['codesign', '--force', '--sign', '-', '--entitlements', plist, binary], check=True)


def probe():
    return resources.derived('hvf-asid', build, [pathlib.Path(__file__).with_suffix('.c'),
                             paths.repo_root() / 'crates/host/entitlements.plist'])


class Probe:
    def cases(self, fam, suite):
        return ['private-asids']

    def requirements(self, fam, suite, variant):
        return [Requirement('hvf-asid', 'probe')]

    def resolve(self, req):
        return [probe()]

    def run(self, batch, config):
        item, = batch
        log = runloop.run_dir(config) / 'hvf-asid.log'
        with log.open('w') as out:
            for mode in ('wrong', 'stale', 'fixed', 'distinct', 'same', 'solo', 'tagged', 'global',
                         'private7', 'private8', 'shared7', 'shared8', 'cnp7', 'cnp8',
                         'shared-peer', 'cnp-peer'):
                p = subprocess.run([probe() / 'hvf-asid', mode], timeout=90, stdout=subprocess.PIPE,
                                   stderr=subprocess.STDOUT, text=True)
                out.write(p.stdout)
                if mode.startswith('cnp') and p.returncode == 77:
                    out.write(f'SKIP {mode} FEAT_TTCNP unavailable\n')
                    continue
                if mode in ('wrong', 'stale'):
                    step = 0 if mode == 'wrong' else 4
                    ok = p.returncode == 2 and f'mapping mismatch cpu=0 step={step}/{step} ' in p.stdout
                else:
                    ok = p.returncode == 0 and 'PASS' in p.stdout
                if not ok:
                    return {item.nodeid: CaseResult('failed', f'{mode}: {p.returncode} {p.stdout[-1200:]}')}
        return {item.nodeid: CaseResult('passed')}
