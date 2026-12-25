"""graphics/desktop: a compositor in the guest draws on the Mac's GPU, and the picture of its screen is judged, not only what the programs print
(a desktop says it is ready while it still shows its splash screen)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib
import re
import shutil
import stat
import time
from dataclasses import dataclass

from graphics_guest import complaints
from testkit import cache, guest_userland
from testkit.control_client import Control, Image, snapshot
from testkit.control_vm import socket_folder
from testkit.driver import Check, Driver, Group

VENUS = r'zink Vulkan [\d.]+\(Virtio-GPU Venus \(Apple .*\)'          # what an OpenGL program on Zink on Venus calls its renderer

# guest/weston: weston.ini's background and quads.c's window, 160 x 160 pixels of each colour
BACKGROUND, SIDE = (0x33, 0x66, 0x99), 160
QUADS = {'top left': (230, 40, 20), 'top right': (20, 200, 60), 'bottom left': (40, 80, 220), 'bottom right': (240, 220, 30)}


def box(img: Image, histogram: dict, colour, tolerance: int = 2) -> tuple | None:
    """(pixels, left, top, right, bottom) of the colour in the picture, None if it has none."""
    near = {k for k in histogram if all(abs(a - b) <= tolerance for a, b in zip(k, colour))}
    if not near: return None
    at = [i // 3 for i in range(0, len(img.rgb), 3) if img.rgb[i:i + 3] in near]
    xs = [i % img.width for i in at]
    return len(at), min(xs), at[0] // img.width, max(xs), at[-1] // img.width


@contextlib.contextmanager
def screen(ctx, launch, name: str = 'vm'):
    """(the running VM, a function that connects to its control socket)."""
    folder, made = socket_folder(ctx.out)
    launch.set('control.socket', str(folder / 'c.sock'))
    try:
        with ctx.natemu(launch, name) as vm: yield vm, lambda: Control.connect(folder / 'c.sock', timeout=30, alive=lambda: vm.exit_status is None)
    finally:
        if made: shutil.rmtree(folder, ignore_errors=True)


def judge_squares(img: Image, histogram: dict, shown=tuple) -> list[str]:
    """The four squares, whole and in their places; `shown`: a square's colour on the screen."""
    errors, at = [], {}
    for name, colour in QUADS.items():
        colour = shown(colour)
        b = box(img, histogram, colour)
        if not b or b[0] != SIDE * SIDE or (b[3] - b[1], b[4] - b[2]) != (SIDE - 1, SIDE - 1): errors.append(f'{name} square {colour}: (pixels, left, top, right, bottom) = {b}')
        else: at[name] = b[1:3]
    if len(at) == 4:
        x, y = at['top left']
        want = {'top left': (x, y), 'top right': (x + SIDE, y), 'bottom left': (x, y + SIDE), 'bottom right': (x + SIDE, y + SIDE)}
        if at != want: errors.append(f'the squares are at {at}')
    return errors


def judge_background(img: Image, histogram: dict, least: float) -> list[str]:
    n = histogram.get(bytes(BACKGROUND), 0)
    return [] if n >= least * img.width * img.height else [f'background {BACKGROUND}: {n} of {img.width * img.height} pixels']


def judge_weston(img: Image) -> list[str]:
    histogram = img.histogram()
    return judge_squares(img, histogram) + judge_background(img, histogram, 0.85)


def by_kwin(colour) -> tuple:
    """An sRGB colour on KWin's screen: Chromium says its picture is sRGB, KWin takes the display's transfer function to be a gamma of 2.2."""
    linear = [c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4 for c in (v / 255 for v in colour)]
    return tuple(round(255 * c ** (1 / 2.2)) for c in linear)


def judge_kde(img: Image) -> list[str]:
    """The desktop in its one colour, its panel at the bottom, and the page's squares in Chromium's window."""
    return judge_plasma(img) + judge_squares(img, img.histogram(), by_kwin)


def judge_plasma(img: Image) -> list[str]:
    histogram = img.histogram()
    h = 24
    strip = Image(img.width, h, img.rgb[3 * img.width * (img.height - 12 - h):3 * img.width * (img.height - 12)]).histogram()
    bare = strip.get(bytes(BACKGROUND), 0) / (img.width * h)
    errors = [f'no panel: {bare:.0%} of the bottom is background, {len(strip)} colours'] if bare > 0.5 or len(strip) < 50 else []
    return errors + judge_background(img, histogram, 0.3)


class Weston(Driver):
    def groups(self, ctx, case):
        yield Group('weston', checks=('weston-renderer', 'weston-client', 'weston-picture'))

    def run(self, ctx, case, group):
        launch = case.launch.set('boot.kernel.image', str(ctx.need('debian-kernel'))).set('boot.kernel.initrd', str(ctx.need('weston-guest') / 'guest.cpio.zst'))
        launch.set('engine.renderer', str(ctx.need('renderer')))
        with screen(ctx, launch) as (vm, control):
            end = vm.wait_for(r'(?m)^WESTON-(READY|FAIL.*)', 90)
            for name, line in (('weston-renderer', 'RENDERER'), ('weston-client', 'CLIENT')):
                got = re.search(rf'^WESTON-{line} (.*?)\r?$', vm.serial(), re.M)
                ok = got and re.match(VENUS, got[1])
                ctx.check(Check(name, 'match' if ok else 'fail', [] if ok else [got[1] if got else 'no line']))
            if not end or 'READY' not in end[0]: errors = [end[0].strip() if end else 'WESTON-READY did not come']
            else: errors = judge_weston(snapshot(control(), ctx.out / 'weston.png'))
        errors += complaints(vm.stderr())
        ctx.check(Check('weston-picture', 'fail' if errors else 'match', errors))


class Kde(Driver):
    """KDE Plasma with the graphics guests' Mesa over Debian's, or with `stock` Debian as installed, whose KWin must then draw on the CPU."""
    @dataclass(frozen=True)
    class Params:
        stock: bool = False

    def groups(self, ctx, case):
        yield Group('kde', checks=('kde-renderer', 'kde-picture') if case.params.stock else ('kde-renderer', 'kde-webgl', 'kde-picture'))

    def run(self, ctx, case, group):
        stock = case.params.stock
        disk, guest = ctx.need('desktop-inputs'), pathlib.Path(__file__).resolve().parent / 'guest' / 'kde'
        files = [*sorted(guest.iterdir()), *([] if stock else [ctx.need('guest-mesa') / 'mesa.tar.zst'])]
        initrd = guest_userland.append(disk / 'initrd.img', ctx.out / 'initrd', guest_userland.cpio(
            [*guest_userland.dirs('de-harness'), *((f'de-harness/{f.name}', stat.S_IFREG | 0o755, f.read_bytes()) for f in files)]))
        cache.clone(disk / 'disk.raw', ctx.out / 'disk.raw'); (ctx.out / 'disk.raw').chmod(0o644)
        launch = case.launch.set('boot.kernel.image', str(ctx.need('debian-kernel'))).set('boot.kernel.initrd', str(initrd))
        launch.set('disk.root.path', str(ctx.out / 'disk.raw')).set('engine.renderer', str(ctx.need('renderer')))
        try:
            with screen(ctx, launch) as (vm, control):
                end = vm.wait_for(r'(?m)^KDE-(END|FAILED)', 300)
                serial = vm.serial()
                got = re.search(r'(?m)^KDE-RENDERER (.*?)\r?$', serial)
                ok = got and re.match('llvmpipe' if stock else VENUS, got[1])
                ctx.check(Check('kde-renderer', 'match' if ok else 'fail', [] if ok else [got[1] if got else 'no line']))
                web = re.findall(r'(?m)^WEB (webgl2? .*?)\r?$', serial)
                bad = [] if len(web) == 4 and all('Virtio-GPU Venus (Apple' in l for l in web[::2]) and all(' PASS ' in l for l in web[1::2]) else web or ['no line']
                if not stock: ctx.check(Check('kde-webgl', 'fail' if bad else 'match', bad))
                errors, c = re.findall(r'(?m)^KDE-FAIL .*', serial) or [] if end else ['KDE-END did not come'], control()
                until = time.monotonic() + (0 if errors else 60)        # the window comes onto the screen a little later
                while (seen := (judge_plasma if stock else judge_kde)(snapshot(c, ctx.out / 'kde.png'))) and time.monotonic() < until: time.sleep(1)
                errors += seen
        finally:
            for n in ('disk.raw', 'initrd'): (ctx.out / n).unlink(missing_ok=True)
        errors += complaints(vm.stderr())
        ctx.check(Check('kde-picture', 'fail' if errors else 'match', errors))
