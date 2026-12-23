"""A timed disk launch, watched: natemu or QEMU run to its end under a time and a log limit, with the host's CPU time and the
arrival times of the guest's marker lines; DEVICE is QEMU's disk, set up as natemu's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import resource
import subprocess
import time
from io_common import write_json
from testkit.launch import stop_group

DEVICE = ('virtio-blk-pci,drive=disk,disable-legacy=on,num-queues=1,queue-size=128,'
          'indirect_desc=off,event_idx=off,packed=off,queue_reset=off,discard=off,'
          'write-zeroes=off,write-cache=on,config-wce=off,logical_block_size=512,physical_block_size=512')


def execute(case, limit, command=None, vm=None):
    """One launch, watched: `vm` is a testkit.launch.Natemu (natemu), or `command` a QEMU command line. The host
    user/system CPU time is the process tree's rusage, wall time is real."""
    if command: write_json(case / 'command.json', command)
    ru = resource.getrusage(resource.RUSAGE_CHILDREN)
    began = time.monotonic(); timeout = limited = False
    markers, offset, pending = [], 0, ''
    def observe():
        nonlocal offset, pending
        serial = case / 'serial.log'
        if serial.exists():
            with serial.open(errors='replace') as f: f.seek(offset); pending += f.read(); offset = f.tell()
            lines = pending.split('\n'); pending = lines.pop()
            for line in lines:
                line = line.replace('\r', '')
                if line.startswith(('IO-MATRIX-BEGIN', 'IO-MATRIX-ROOT ', 'IO-MATRIX-MARK', 'IO-MATRIX-PASS')):
                    markers.append({'host_seconds': time.monotonic() - began, 'line': line})
        return sum(p.stat().st_size for p in case.glob('*.log')) > 32 << 20
    out = err = None
    if vm is None:
        out, err = (case / 'stdout.log').open('wb'), (case / 'stderr.log').open('wb')
        p = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=err, start_new_session=True)
        stop = lambda: p.poll() is None and stop_group(p)
    else:
        p, stop = vm.start().proc, vm.stop
    try:
        while p.poll() is None:
            timeout = time.monotonic() - began >= limit; limited = observe()
            if timeout or limited: break
            try: p.wait(timeout=0.25)
            except subprocess.TimeoutExpired: pass
    finally:
        stop()                          # also one that ended by itself: natemu's settings are confirmed there
        if out: out.close(); err.close()
    limited |= observe()
    done = resource.getrusage(resource.RUSAGE_CHILDREN)
    timing = {'real': time.monotonic() - began, 'user': done.ru_utime - ru.ru_utime, 'sys': done.ru_stime - ru.ru_stime}
    return {'seconds': time.monotonic() - began, 'returncode': p.returncode, 'timeout': timeout, 'log_limit': limited,
            'host_time': timing, 'markers': markers, 'marker_note': 'host first-observation times, polled at250ms; guest uptime retained separately; not exact boot instruction timing'}
