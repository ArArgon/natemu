"""What the 3D renderer's build scripts refuse (tools/renderer), before anything is built or fetched from the network."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent / 'renderer'


def run(*argv, env=None):
    return subprocess.run([str(a) for a in argv], capture_output=True, text=True, env=env)


class RendererScripts(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def test_a_source_comes_only_at_its_pinned_commit(self):
        source, pins = self.tmp / 'source', self.tmp / 'pins'
        git = ('git', '-C', source, '-c', 'user.name=t', '-c', 'user.email=t@localhost', '-c', 'commit.gpgsign=false')
        run('git', 'init', '-q', '-b', 'main', source)
        for n in ('pinned', 'newer'):
            run(*git, 'commit', '-q', '--allow-empty', '-m', n)
        commit = run(*git, 'rev-parse', 'HEAD^').stdout.strip()
        self.assertEqual(len(commit), 40)
        pins.write_text(f'good {commit}\nbranch main\nempty \n')

        def fetch(name):
            out = self.tmp / name
            r = run('sh', '-euc', 'work=$1 out=$2; . "$(dirname "$0")/common.sh"; fetch "$3" "$4" "$5"; git -C "$work/src/$3" rev-parse HEAD',
                    HERE / 'common.sh', out / 'work', out / 'out', name, source, pins)
            return r.returncode, r.stdout.strip(), r.stderr
        self.assertEqual(fetch('good')[:2], (0, commit))
        for name in ('missing', 'empty', 'branch'):
            with self.subTest(name):
                code, head, err = fetch(name)
                self.assertNotEqual(code, 0, f'took {head}')
                self.assertIn(f'{name}: no full commit', err)

    def test_another_framework_of_apples_is_not_d3dmetal(self):
        other = Path(run('xcode-select', '-p').stdout.strip()) / 'Library/Frameworks/Python3.framework'     # Apple's signature, version 3.9
        self.assertEqual(run('codesign', '--verify', '--strict', '-R=anchor apple', other).returncode, 0, other)
        stop = self.tmp / 'bin/python3'     # the first thing the build runs: a script that accepts the framework ends here
        stop.parent.mkdir()
        stop.write_text('#!/bin/sh\necho accepted >&2; exit 9\n')
        stop.chmod(0o755)
        r = run('sh', HERE / 'd3dmetal.sh', self.tmp / 'work', self.tmp / 'out', other, env={**os.environ, 'PATH': f'{stop.parent}:{os.environ["PATH"]}'})
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn("not Apple's D3DMetal.framework", r.stderr)
        self.assertFalse((self.tmp / 'out').exists())


if __name__ == '__main__':
    unittest.main()
