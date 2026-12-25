"""graphics/cts: Vulkan conformance cases (deqp-vk) in the guest, against the verdicts cts/LIST.DRIVER.csv holds for each case.

A case's verdict may be better than the list's, never worse, and none may be missing: Pass (with its warnings), then NotSupported, then
all others. Nothing is run twice. To refresh a list:
`run -k LIST --keep-outputs`, then write the LIST.DRIVER.csv of each boot's folder, in order, over it; the change is there to review."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import dataclasses
import re
import stat

from graphics_guest import boot, complaints
from testkit import guest_userland
from testkit.driver import Check, Driver, Group

LISTS = pathlib.Path(__file__).resolve().parent / 'cts'
PASS = ('Pass', 'QualityWarning', 'CompatibilityWarning', 'Waiver')


def rank(verdict: str) -> int:
    return 2 if verdict in PASS else 1 if verdict == 'NotSupported' else 0


def read(text: str) -> dict[str, str]:
    """{case: verdict} of a list, or of the lines after the guest's `CTS `."""
    lines = [l.rsplit(',', 1) for l in text.splitlines() if l.startswith('dEQP-VK.')]
    if len(d := dict(lines)) != len(lines): raise ValueError('a case is listed twice')
    return d


def results(serial: str) -> dict[str, str]:
    return read('\n'.join(re.findall(r'^CTS (dEQP-VK\.[^ ,]+,\w+)\r?$', serial, re.M)))


def judge(want: dict, got: dict, whys: dict) -> list[str]:
    worse = [f'{c}: {got.get(c, "no verdict")}, the list has {v}{": " + whys[c] if c in whys else ""}' for c, v in want.items()
             if c not in got or rank(got[c]) < rank(v)]
    return worse + [f'{c}: not in the list' for c in got if c not in want]


class Cts(Driver):
    @dataclasses.dataclass(frozen=True)
    class Params:
        list: str               # cts/LIST.DRIVER.csv
        driver: str
        boot: int = 400         # cases per boot, one group each

    def groups(self, ctx, case):
        p = case.params
        want = list(read((LISTS / f'{p.list}.{p.driver}.csv').read_text()).items())
        for i in range(0, len(want), p.boot): yield Group(f'{p.list}-{i // p.boot + 1}', data=dict(want[i:i + p.boot]))

    def run(self, ctx, case, group):
        want = group.data
        vm = boot(ctx, case, 'cts', [*guest_userland.dirs('cts'), ('cts/list', stat.S_IFREG | 0o644, ('\n'.join(want) + '\n').encode())], 1500)
        serial = vm.serial(); got = results(serial)
        (ctx.out / f'{case.params.list}.{case.params.driver}.csv').write_text(''.join(f'{c},{got.get(c, "Missing")}\n' for c in want))
        errors = judge(want, got, dict(re.findall(r'^CTS-WHY (dEQP-VK\.[^ :]+): (.*?)\r?$', serial, re.M))) + complaints(vm.stderr())
        if not re.search(rf'^CTS-END {len(want)}\r?$', serial, re.M) or vm.stop_reason != 'Power(1)': errors.append(f'the guest did not finish: natemu stopped with {vm.stop_reason}')
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
