# Layout-check fixture (testkit/tests/test_layout.py): a script that starts natemu with flags. Never run.
import subprocess


def boot(n, kernel, out):
    return subprocess.run([n.stub, '--kernel', kernel, '--vcpus', '2', '--serial', out / 'serial.log'])


def program(a, work):
    return subprocess.run([a.host, a.runtime, 'run-program', a.fexc, work / 'program.txt', work] + ['--watchdog-ms', '600'])
