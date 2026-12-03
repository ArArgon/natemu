# Layout-check fixture (testkit/tests/test_layout.py): flag-like words that start no natemu (its own options, sub-scripts,
# the compiler). The script does start natemu (n.stub), from a launch file. Never run.
import argparse
import subprocess
import sys

from testkit.launch import Natemu


def main(n):
    ap = argparse.ArgumentParser()
    ap.add_argument('--kernel'); ap.add_argument('--vcpus', type=int)
    for o in ('--fexc', '--runtime', '--ram'): ap.add_argument(o, required=True)
    a = ap.parse_args()
    subprocess.run([sys.executable, 'tests/x/run_y.py', '--fexc', a.fexc, '--runtime', a.runtime, '--ram', '8'])
    py = [sys.executable, 'tests/x/run_z.py']
    subprocess.run(py + ['run', '--fexc', a.fexc, '--vcpus', '2'])
    subprocess.run([a.fexc, '--profile', 'slice1', '--file', 'x.src'])
    return Natemu(n.stub, a.launch, a.out)
