# Layout-check fixture (testkit/tests/test_layout.py): a script that starts natemu from a launch file. Never run.
import subprocess

from testkit.launch import Natemu, sets
from testkit.launchfile import LaunchFile


def boot(n, launch, kernel, out):
    with Natemu(n.stub, LaunchFile.load(launch).set('boot.kernel.image', kernel), out) as vm:
        vm.wait_for('login: ', 300)


def program(n, launch, fexc, work):
    return subprocess.run([n.host, '--config', launch, *sets({'engine.fp': 'accurate', 'machine.vcpus': 1}), n.runtime,
                           'run-program', fexc, work / 'program.txt', work])
