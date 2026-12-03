"""Every docs/ path mentioned in a tracked file exists, is listed in docs/retired.md, or is a known exception."""
import pathlib
import re
import subprocess
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent

ELSEWHERE = {    # paths that are not pages of this tree
    'docs/restructure/pcid-design.md': 'branch pcid-design-2',
    'docs/restructure/lazy-exceptions.md': 'branch lazy-exc',
    'docs/restructure/measurement-ground-truth.md': 'branch exp-ground-truth',
    'docs/restructure/speedometer-critical-path.md': 'branch exp-spd-critical',
    'docs/restructure/syscall-inline.md': 'an unlanded branch',
    'docs/research/32-bit-execution-cost.md': 'Track01 archive',
    'docs/x.md': 'testkit/tests fixture text',
}
IN_FLIGHT = (    # specs and plans of work in flight; they name pages that do not exist yet
    'docs/superpowers/specs/2026-12-02-docs-cleanup-design.md', 'docs/superpowers/plans/2026-12-02-docs-cleanup.md',
    'docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md',
    'docs/superpowers/plans/2026-12-02-test-framework-cleanup.md',
)
KEEP_OLD = {     # file -> old paths left until Task 14 (or for good, by the owner's choice)
    'docs/superpowers/plans/2026-12-02-docs-cleanup.md': ('docs/research/specs/arm64-execution-abi.md',),
    'tools/reference/crosscheck.py': ('docs/testing.md',),
    'AGENTS.md': ('docs/implementation.md', 'docs/research/investigations/INV-03-01.md'),
    'README.md': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/launch/src/config.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/cli/src/main.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/cli/src/config.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/cli/src/main.rs': ('docs/viewer.md', 'docs/control-api.md', 'docs/restructure/el0-sampler-plan.md'),
    'crates/host/src/control/mod.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/viewer/Cargo.toml': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/viewer/src/app.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/viewer/src/control.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/viewer/src/keys.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/viewer/src/main.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/viewer/src/picture.rs': ('docs/viewer.md', 'docs/control-api.md'),
    'crates/driver/src/drivers/program.rs': ('docs/restructure/interp-cases.md',),
    'crates/host/src/boot/firmware.rs': ('docs/restructure/real-code-suites.md',),
    'crates/host/src/execution.rs': ('docs/restructure/shadow-fault-cost.md', 'docs/restructure/frame-keyed-plan.md'),
    'crates/runtime/src/tables.rs': ('docs/restructure/shadow-fault-cost.md',),
    'crates/abi/src/shadow.rs': ('docs/restructure/shadow-fault-cost.md',),
    'crates/abi/src/execution.rs': ('docs/restructure/shadow-fault-cost.md',),
    'tests/bench/family.toml': ('docs/restructure/shadow-fault-cost.md', 'docs/restructure/el0-sampler-plan.md'),
    'tests/system/family.toml': ('docs/restructure/shadow-fault-cost.md',),
    'tests/system/run_k1.py': ('docs/restructure/shadow-fault-cost.md',),
    'tests/system/run_m1.py': ('docs/restructure/shadow-fault-cost.md',),
    'AGENTS.md': ('docs/retrospectives/README.md',),
    'crates/abi/src/fkeys.rs': ('docs/restructure/frame-keyed-plan.md',),
    'crates/abi/src/sample.rs': ('docs/restructure/el0-sampler-plan.md',),
    'crates/host/src/linux.rs': ('docs/restructure/el0-sampler-plan.md',),
    'crates/host/src/profile_port.rs': ('docs/restructure/el0-sampler-plan.md',),
    'crates/host/src/sampler.rs': ('docs/restructure/el0-sampler-plan.md',),
    'crates/host/src/vm.rs': ('docs/restructure/el0-sampler-plan.md',),
    'crates/runtime/Cargo.toml': ('docs/restructure/el0-sampler-plan.md',),
    'crates/runtime/src/bell.rs': ('docs/restructure/el0-sampler-plan.md',),
    'docs/design/decisions.md': ('docs/restructure/flush-policy-plan.md', 'docs/restructure/frame-keyed-plan.md', 'docs/restructure/perf-findings-2026-12.md'),
    'testkit/artifacts.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/census_harness.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/census_report.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/coldtrip_report.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/loop_compare.py': ('docs/restructure/u-baselines.md',),
    'tests/bench/plugins/indirect.c': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/run_census.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/run_sampler_cost.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/sample_report.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/sample_roles.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/sample_symbols.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/bench/sampler_check_judge.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/correctness/family.toml': ('docs/research/notes/2026-11-test-migration-findings.md',),
    'tests/fp/known-bugs.toml': ('docs/research/notes/2026-11-test-migration-findings.md',),
    'tests/io/run_io5.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/smp/known-bugs.toml': ('docs/research/notes/2026-11-test-migration-findings.md',),
    'tests/static/check_sample_roles.py': ('docs/restructure/el0-sampler-plan.md',),
    'tests/static/family.toml': ('docs/restructure/el0-sampler-plan.md',),
    'tests/unit/known-bugs.toml': ('docs/research/notes/2026-11-test-migration-findings.md',),
    'tools/bench/image/scripts/build.sh': ('docs/restructure/el0-sampler-plan.md',),
    'tools/bench/image/scripts/init': ('docs/restructure/el0-sampler-plan.md',),
    'tools/bench/image/src/coldtrip.c': ('docs/restructure/el0-sampler-plan.md',),
    'tools/bench/image/src/sampler_check.c': ('docs/restructure/el0-sampler-plan.md',),
    'tools/bench/run.py': ('docs/restructure/el0-sampler-plan.md',),
    'docs/README.md': ('docs/fexc-compile-cost.md',),
    'docs/design/translation.md': ('docs/fexc-compile-cost.md', 'docs/restructure/perf-findings-2026-12.md'),
    'tools/models/modes_model.py': ('docs/restructure/programs.md',),
}

SKIP_DIRS = ('third_party/', 'target/', 'scratch/')
PATH = r'docs/[A-Za-z0-9_./#-]+'
BARE = re.compile(r'(?<![A-Za-z0-9_./-])(' + PATH + ')')
REL = re.compile(r'((?:\.\./)+' + PATH + ')')
LINK = re.compile(r'\]\(([^)\s]+)\)')


def clean(target):
    target = target.split('#')[0]
    target = re.sub(r':\d+$', '', target)
    return target.rstrip('.,;:)')


def scan_text(name, text, retired):
    """(line number, matched text, repo path) for each docs path in a file; '' path means not a docs path."""
    folder = pathlib.PurePosixPath(name).parent
    found = []
    for n, line in enumerate(text.splitlines(), 1):
        cands = []
        for m in BARE.finditer(line):
            cands.append((m.group(1), m.end(), False))
        for m in REL.finditer(line):
            cands.append((m.group(1), m.end(), True))
        if name.endswith('.md'):
            for m in LINK.finditer(line):
                t = m.group(1)
                if t.startswith(('http:', 'https:', '#', 'mailto:', '/')): continue
                cands.append((t, m.end(), True))
        for raw, end, rel in cands:
            if line[end:end + 1] in ('*', '<', '{', '?'): continue
            target = clean(raw)
            if target.endswith('.rst'): continue
            if rel:
                parts = list(folder.parts)
                for seg in target.split('/'):
                    if seg == '..':
                        if parts: parts.pop()
                    elif seg and seg != '.': parts.append(seg)
                target = '/'.join(parts)
            if not target.startswith('docs/'): continue
            found.append((n, raw, target))
    return found


def retired_paths():
    paths = set()
    for line in (ROOT / 'docs/retired.md').read_text().splitlines():
        m = re.match(r'- `((?:docs|experiments)/[^`]*)`', line)
        if m: paths.add(m.group(1).rstrip('/'))
    return paths


def accepted(target, name, retired):
    target = target.rstrip('/')
    if (ROOT / target).exists() or target in ELSEWHERE or target in KEEP_OLD.get(name, ()):
        return True
    return any(target == p or target.startswith(p + '/') for p in retired)


class DocsPaths(unittest.TestCase):
    def test_no_dangling_docs_paths(self):
        files = subprocess.run(['git', 'ls-files'], cwd=ROOT, capture_output=True, text=True, check=True).stdout.splitlines()
        retired = retired_paths()
        bad = []
        for name in files:
            if name.startswith(SKIP_DIRS) or name in ('docs/retired.md', 'tools/test_docs_paths.py') or name in IN_FLIGHT: continue
            path = ROOT / name
            if not path.is_file(): continue
            try: text = path.read_text()
            except (UnicodeDecodeError, OSError): continue
            for n, raw, target in scan_text(name, text, retired):
                if not accepted(target, name, retired):
                    bad.append(f'{name}:{n}: {raw}')
        self.assertFalse(bad, 'docs paths that do not exist and are not in docs/retired.md:\n' + '\n'.join(bad))

    def test_in_flight_files_exist(self):
        for name in IN_FLIGHT:
            self.assertTrue((ROOT / name).exists(), name)

    def test_scanner_rules(self):
        def targets(name, text):
            return [t for _, _, t in scan_text(name, text, set())]
        self.assertEqual(targets('a.md', 'see https://h/docs/a.md'), [])
        self.assertEqual(targets('a.md', 'third_party/FEX/docs/z.md'), [])
        self.assertEqual(targets('a.md', 'docs/specs/p.rst'), [])
        self.assertEqual(targets('a.md', 'docs/restructure/correctness-*.md'), [])
        self.assertEqual(targets('tools/s.sh', '"$here/../docs/a.md"'), ['docs/a.md'])
        self.assertEqual(targets('a.md', '(docs/a.md:149, finding 1)'), ['docs/a.md'])
        retired = {'docs/old.md'}
        self.assertTrue(accepted('docs/old.md', 'a.md', retired))
        self.assertFalse(accepted('docs/olld.md', 'a.md', retired))


if __name__ == '__main__':
    unittest.main()
