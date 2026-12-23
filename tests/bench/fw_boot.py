"""The firmware-boot benchmarks (docs/restructure/ovmf-plan.md, P8) as a driver: tools/bench/fwboot.py's boots, one check per boot
(`EMU-Ncpu-PHASE`, the cache-filling boot `EMU-Ncpu-fill` too). A boot fails when it did not reach its last console line, or
when another VM ran meanwhile. The firmware and the disk are the framework's inputs (`uses`): the same stock OVMF image the boot
family's `ovmf` suite builds."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import types
from dataclasses import dataclass

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tools' / 'bench'))
import fwboot  # noqa: E402

from testkit import driver as drivers  # noqa: E402
from testkit.driver import Check, Driver, Group  # noqa: E402


class FwBoot(Driver):
    @dataclass
    class Params:
        emu: str = 'natemu'             # natemu | qemu
        arch: str = 'x86_64'            # arm64: the reference of another guest architecture (qemu only)
        firmware: str = 'ovmf'          # ovmf | ovmf-24mhz (x86_64)
        vcpus: str = '1,4'
        phases: str = 'cold,warm'       # qemu: cold alone
        reps: int = 1
        cap: float = 900
        until: str = 'login'
        debug_log: bool = False
        analyze: bool = False
        kernel_args: str = ''
        qemu_modern: bool = False
        qemu_i8042: bool = False

    def _boots(self, p):
        phases = ['cold'] if p.emu == 'qemu' else p.phases.split(',')
        for n in (int(x) for x in p.vcpus.split(',')):
            for phase in phases:
                if phase == 'warm': yield f'{p.emu}-{n}cpu-fill'
                for r in range(p.reps): yield f'{p.emu}-{n}cpu-{phase if p.reps == 1 else f"{phase}{r}"}'

    def groups(self, ctx, case):
        yield Group('boots', checks=tuple(dict.fromkeys(self._boots(case.params))))

    def run(self, ctx, case, group):
        p = case.params
        if p.arch == 'arm64':
            q = ctx.need('qemu-arm64')
            qemu, fw = q / 'bin' / 'qemu-system-aarch64', q / 'share' / 'qemu' / 'edk2-aarch64-code.fd'
            disk = ctx.need('debian-cloud-arm64') / 'disk.raw'
        else:
            qemu = ctx.need('qemu-system') / 'qemu-system-x86_64' if p.emu == 'qemu' else None
            fw, disk = ctx.need(p.firmware) / 'OVMF.fd', ctx.need('io5-inputs') / 'disk.raw'
        natemu = p.emu == 'natemu'
        a = types.SimpleNamespace(out=str(ctx.out), emu=p.emu, arch=p.arch, disk=str(disk), firmware=str(fw), vcpus=p.vcpus,
                                  phases=p.phases, reps=p.reps, cap=p.cap, ram=None, qemu=qemu and str(qemu),
                                  launch=str(ctx.launch_file) if natemu else None,
                                  natemu=str(drivers.natemu().stub) if natemu else None, natemu_set=[], debug_log=p.debug_log,
                                  analyze=p.analyze, kernel_args=p.kernel_args, qemu_modern=p.qemu_modern,
                                  qemu_i8042=p.qemu_i8042, until=p.until)
        ended = ''
        try: fwboot.campaign(a)
        except SystemExit as e: ended = str(e.code); print(e, flush=True)
        log = ctx.out / 'fwboot.jsonl'
        records = {r['name']: r for r in map(json.loads, log.read_text().splitlines())} if log.exists() else {}
        for name in group.checks:
            r = records.get(name)
            if r is None: problems = [f'not booted: {ended}']
            else:
                problems = [] if r['reached'] else [f"{p.until} not reached (exit status {r['rc']}); {r['stderr'][-300:]!r}"]
                if r['contended']: problems.append(f"contended: another VM ran during the measurement: {r['contended']}")
            ctx.check(Check(name, 'fail' if problems else 'match', problems))
