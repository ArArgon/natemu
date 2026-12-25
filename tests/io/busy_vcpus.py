"""What serves a vCPU runs above it (docs/design/interrupts-smp.md, "Thread priority"): a guest with a vCPU per core of the Mac, all
of them spinning, still reads its disk, and no thread of natemu has a lower priority than the vCPUs, the compile cache's writer excepted.
With `servers`, the same for the fexc servers: child processes, which compile for the vCPUs under debug.translation.fexc_subprocess.

One VM. The guest reads READS blocks of 4 KB, one at a time and past its page cache, and prints its uptime before and after. With the
disk workers below the vCPUs this took 8 s and more on an M4 and 35 s and more on an M2 Max; above them, under 1 s on both."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import importlib.util
import os
import shutil
from dataclasses import dataclass

from io_common import ROOT
from raw_root import RAW_ROOT
from testkit.cache import clone
from testkit.driver import Check, Driver, Group

READS, LIMIT = 3000, 4.0
INPUTS = RAW_ROOT / 'io3-block-20261108-01/inputs-01'
INIT = f'''#!/bin/sh
export PATH=/bin
mount -t proc proc /proc; mount -t sysfs sysfs /sys; mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
modprobe virtio_mmio; modprobe virtio_blk
read_disk() {{
  read a rest < /proc/uptime
  dd if=/dev/vda of=/dev/null bs=4k count={READS} iflag=direct 2>/dev/null; status=$?
  read b rest < /proc/uptime
  echo "BUSY-READ $1 status=$status from=$a to=$b"
}}
echo "BUSY-CPUS $(nproc)"
read_disk idle
i=0; while [ $i -lt $(nproc) ]; do (while :; do :; done) & i=$((i+1)); done
sleep 2; echo BUSY-SPINNING; sleep 1
read_disk spinning
echo BUSY-END
stty -F /dev/console $(stty -F /dev/console -g)
poweroff -f
'''


def judge_threads(found, servers):
    """`found`: Natemu.threads()."""
    vcpus = [p for child, n, p in found if n.startswith('vcpu-')]
    if not vcpus: return ['no vCPU thread seen']
    if servers and not any(child for child, _, _ in found): return ['no fexc server seen']
    return [f'{"a child process" if child else "natemu"}: thread {n or "(no name)"} has priority {p}, below the vCPUs ({max(vcpus)})'
            for child, n, p in found if not n.startswith('vcpu-') and n != 'compile-cache' and p < max(vcpus)]


class BusyVcpus(Driver):
    @dataclass
    class Params:
        servers: bool = False

    def groups(self, ctx, case):
        yield Group('guest', checks=['disk', 'priorities'])

    def run(self, ctx, case, group):
        inputs, tree = INPUTS.resolve(strict=True), ctx.out / 'initramfs'
        clone(inputs / 'bootstrap', tree)
        shutil.rmtree(tree / 'newroot'); (tree / 'init').unlink()
        (tree / 'init').write_text(INIT); (tree / 'init').chmod(0o755)
        spec = importlib.util.spec_from_file_location('mkcpio', ROOT / 'tools/play/mkcpio.py')
        mkcpio = importlib.util.module_from_spec(spec); spec.loader.exec_module(mkcpio)
        mkcpio.main(str(tree), str(ctx.out / 'initramfs.cpio'))
        disk, cpus = ctx.out / 'disk.raw', os.cpu_count()
        disk.write_bytes(os.urandom(READS * 4096))
        launch = (case.launch.set('machine.vcpus', cpus).set('boot.kernel.image', str(inputs / 'linux'))
                  .set('boot.kernel.initrd', str(ctx.out / 'initramfs.cpio')).set('disk.disk0.path', str(disk)))
        with ctx.natemu(launch) as vm:
            spinning = vm.wait_for(r'BUSY-SPINNING', timeout=120)
            found = vm.threads() if spinning else []
            vm.wait_for(r'BUSY-END', timeout=150)
            read = vm.wait_for(r'BUSY-READ spinning status=0 from=([\d.]+) to=([\d.]+)', timeout=1)
            up = vm.wait_for(rf'BUSY-CPUS {cpus}\b', timeout=1)
        errors = [] if up else [f'the guest does not have {cpus} vCPUs']
        if not read: errors.append('no finished read with every vCPU spinning')
        elif (took := float(read[2]) - float(read[1])) > LIMIT:
            errors.append(f'{READS} reads of 4 KB took {took:.1f} s with every vCPU spinning; the limit is {LIMIT} s')
        ctx.check(Check('disk', 'fail' if errors else 'match', errors))
        errors = judge_threads(found, case.params.servers)
        ctx.check(Check('priorities', 'fail' if errors else 'match', errors))
