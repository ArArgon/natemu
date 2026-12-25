"""The small guest of tests/graphics (guest/vulkan), whose init runs /venus-test and powers off, booted with a program over it (guest/dx, guest/cts)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import re

from testkit import guest_userland


def complaints(stderr: str) -> list[str]:
    """What natemu says on its standard error when 3D went wrong though the guest may have gone on: a fence it gave up, a renderer that hung or
    was started again. (A refused command is not among them: a conformance case may ask for what a device must refuse.)"""
    return re.findall(r'(?m)^natemu: venus: .*(?:its fence never came|the renderer has not answered|the renderer starts anew).*$', stderr)


def boot(ctx, case, overlay: str | None = None, files: list = (), seconds: float = 200):
    """The guest's VM after its power-off, with the archive of the input OVERLAY-guest and `files` (guest_userland.cpio's) unpacked over it."""
    guest, initrd = ctx.need('vulkan-guest') / 'guest.cpio.zst', ctx.out / 'initrd'
    launch = case.launch.set('boot.kernel.image', str(ctx.need('debian-kernel'))).set('boot.kernel.initrd', str(initrd))
    launch.set('debug.display.venus', str(ctx.need('renderer-moltenvk' if 'renderer-moltenvk' in ctx.uses else 'renderer')))
    guest_userland.append(guest, initrd, (ctx.need(f'{overlay}-guest') / f'{overlay}.cpio.zst').read_bytes() + guest_userland.cpio(files) if overlay else b'')
    try:
        with ctx.natemu(launch) as vm: vm.wait(seconds)
    finally: initrd.unlink()
    return vm
