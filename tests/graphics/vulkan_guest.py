"""graphics/vulkan: guest/vulkan's initramfs, whose init runs /venus-test and powers off; judged from its VENUS- lines. graphics/dx and graphics/cts
boot the same guest with another /venus-test over it (guest/dx, guest/cts)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import re

from graphics_guest import boot, complaints
from testkit.driver import Check, Driver, Group

# Every step of venus-test.c. One that the device does not offer is a VENUS-SKIP, which is a failure here: KosmicKrisp has them all.
STEPS = ['instance', 'devices', 'features', 'device', 'map', 'fill', 'compute-pipeline', 'compute', 'image', 'graphics-pipeline', 'triangle',
         'triangle-points', 'triangle-image', 'timeline-host', 'timeline-gpu', 'buffer-address', 'dynamic-image', 'dynamic-pipeline',
         'dynamic-rendering', 'synchronization2', 'kernel-fence', 'sync-fd']


def judge(serial: str, stop: str | None) -> list[str]:
    """Both of the guest's runs of venus-test, before and after the driver let the device go."""
    first, again, second = serial.replace('\r', '').partition('VENUS-AGAIN')
    errors = [f'{name}: {e}' for name, text in (('first', first), ('after the reset', second)) for e in judge_run(text)] if again else [*judge_run(first), 'the driver did not take the device again']
    if stop != 'Power(1)': errors.append(f'natemu stopped with {stop}')
    return errors


def judge_run(serial: str) -> list[str]:
    lines = [l for l in serial.splitlines() if l.startswith('VENUS-')]
    errors = [l for l in lines if l.startswith(('VENUS-FAIL', 'VENUS-SKIP'))]
    done = [l.split()[1] for l in lines if l.startswith('VENUS-OK ')]
    if done != STEPS: errors.append(f'steps: missing {[s for s in STEPS if s not in done]}, unknown {[s for s in done if s not in STEPS]}, ran {len(done)}')
    if not re.search(r'^VENUS-DEVICE 0 name="Virtio-GPU Venus \(Apple .*driver="venus"', '\n'.join(lines), re.M): errors.append("the device is not the Mac's GPU through Venus")
    if not lines or lines[-1] != 'VENUS-PASS': errors.append(f'last line: {lines[-1] if lines else "none"}')
    return errors


class Vulkan(Driver):
    def groups(self, ctx, case):
        yield Group('venus-test')

    def run(self, ctx, case, group):
        vm = boot(ctx, case)
        errors = judge(vm.serial(), vm.stop_reason) + complaints(vm.stderr())
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))


DX_STEPS = ['device', 'triangle', 'depth-clip', 'compute']         # guest/dx/dx-test.cpp's


def judge_dx(serial: str, stop: str | None) -> list[str]:
    lines = [l for l in serial.replace('\r', '').splitlines() if l.startswith('DX-')]
    errors = [l for l in lines if l.startswith('DX-FAIL')]
    if (done := [l.split()[1] for l in lines if l.startswith('DX-PASS')]) != DX_STEPS: errors.append(f'steps passed: {done}')
    if not any(re.match(r'DX-ADAPTER "Virtio-GPU Venus \(Apple ', l) for l in lines): errors.append("the adapter is not the Mac's GPU through Venus")
    if lines[-2:] != ['DX-DONE 0 failed', 'DX-EXIT 0'] or stop != 'Power(1)': errors.append(f'ended with {lines[-2:]}, natemu with {stop}')
    return errors


class Dx(Driver):
    def groups(self, ctx, case):
        yield Group('dx-test')

    def run(self, ctx, case, group):
        vm = boot(ctx, case, 'dx')
        errors = judge_dx(vm.serial(), vm.stop_reason) + complaints(vm.stderr())
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
