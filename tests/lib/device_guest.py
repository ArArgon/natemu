"""A VM of the device tests (tests/devices), not started: the kernel and the initramfs a script's `prepare` made."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json

from io_common import digest
from testkit.driver import build


def verified_inputs(ctx, name: str) -> pathlib.Path:
    """The folder the script's `prepare` made, its files as its inputs.json has them."""
    files = ctx.need(name)
    for f, sha in json.loads((files / 'inputs.json').read_text())['outputs'].items(): assert digest(files / f) == sha, f
    return files


def device_vm(ctx, case, inputs: str, cpio: str):
    """The case's VM, not started, on the kernel and the initramfs of `inputs`."""
    files = verified_inputs(ctx, inputs)
    launch = case.launch.set('boot.kernel.image', str(files / 'linux')).set('boot.kernel.initrd', str(files / cpio))
    launch.set('engine.fexc', str(ctx.need('fexc'))).set('engine.runtime', str(build('natemu')[1]))
    return ctx.natemu(launch)
