"""The stock Debian 13 cloud image as a guest (tests/io/run_io5.py, which pins it, tests/bench/run_paper.py and run_geekbench.py,
the firmware boots of tests/boot and tools/bench/fwboot.py): where its root partition is, the answers its first boot asks for, on
the kernel command line or written into a clone's root file system, and one boot logged in on the console."""
import os
import pathlib
import pty
import re
import select
import subprocess
import time

from testkit.launch import Natemu, stop_group


E2 = pathlib.Path('/opt/homebrew/opt/e2fsprogs/sbin')           # the framework's declared e2fsprogs (testkit.inputs.e2fsprogs)
ROOT_OFFSET = 262144 * 512                                       # partition 1 of the image's GPT (tests/io/run_io5.py)
# What systemd-firstboot would ask on the console ("Please configure your system! -- Press any key"), answered as run_io5.py
# answers it (there on the kernel command line) but as files in /etc/credstore, which the firmware boot's GRUB command line
# cannot carry: the same four credentials, written into this boot's clone before it starts (untimed).
CREDENTIALS = {'firstboot.locale': 'C.UTF-8', 'firstboot.timezone': 'UTC', 'firstboot.keymap': 'us', 'passwd.plaintext-password.root': 'natemu'}


def seed_first_boot(disk, work):
    """Write CREDENTIALS into the root file system of the clone `disk` (never the cached image)."""
    script = ['mkdir /etc/credstore', 'sif /etc/credstore mode 040700']      # the image has the (empty) directory: mkdir then says so
    for k, v in CREDENTIALS.items():
        f = work / f'cred-{k}'; f.write_text(v)
        script += [f'write {f} /etc/credstore/{k}', f'sif /etc/credstore/{k} mode 0100600']
    r = subprocess.run([str(E2 / 'debugfs'), '-w', '-f', '-', f'{disk}?offset={ROOT_OFFSET}'], input='\n'.join(script) + '\n',
                       capture_output=True, text=True)
    for k in CREDENTIALS: (work / f'cred-{k}').unlink(missing_ok=True)
    check = subprocess.run([str(E2 / 'debugfs'), '-R', 'ls -l /etc/credstore', f'{disk}?offset={ROOT_OFFSET}'], capture_output=True, text=True).stdout
    if not all(k in check for k in CREDENTIALS): raise SystemExit(f'debugfs could not seed /etc/credstore in {disk}: {r.stderr[-300:]} {r.stdout[-300:]}')


ROOT_PARTUUID = '19943023-2413-48ef-ae3d-c0972ee1b031'

DISK_BYTES = 16 << 30

CMDLINE = (f'root=PARTUUID={ROOT_PARTUUID} ro console=ttyS0,115200 consoleblank=0 '   # the image's grub entry minus tty0/earlyprintk
           'systemd.set_credential=firstboot.locale:C.UTF-8 systemd.set_credential=firstboot.timezone:UTC '
           'systemd.set_credential=firstboot.keymap:us systemd.set_credential=passwd.plaintext-password.root:natemu')
PASSWORD = 'natemu'


def stderr_log(work, phase):
    """A launch's standard error: WORK/PHASE/stderr.log (natemu's launch.toml and stdout.log beside it)."""
    return work / phase / 'stderr.log'


def launch(cmd, work, phase, host, limit, script='io5'):
    """Boot, log in on the console, run SCRIPT.sh PHASE HOST (served from `host`), power off. Returns (exit status, timed
    out, seconds). `cmd` is natemu (a `Natemu` whose launch puts COM1 on its pty console, serial.stdin) or another
    backend's command line, run on a pty here. The script's console markers start with "SCRIPT-upper-cased " ("IO5 ");
    tests/bench/run_paper.py runs its own script through this too."""
    tag = script.upper().encode()
    log = open(work / f'serial-{phase}.log', 'wb')
    # Host arrival time of each marker line on CLOCK_UPTIME_RAW, natemu's perf-log clock (Python's monotonic_ns counts from
    # process start on macOS).
    stamps = open(work / f'markers-{phase}.tsv', 'w'); pending = b''
    if isinstance(cmd, Natemu):
        p = cmd.start().proc; master = cmd.console
        assert master is not None, "natemu's launch must put COM1 on the console (serial.stdin)"
    else:
        stderr_log(work, phase).parent.mkdir(exist_ok=True)
        master, slave = pty.openpty()
        p = subprocess.Popen([str(c) for c in cmd], stdin=slave, stdout=slave, stderr=open(stderr_log(work, phase), 'wb'),
                             start_new_session=True)
        os.close(slave)
    t0 = time.time(); deadline = t0 + limit; buf = b''
    # The serial line ends lines with \r\r\n; the end marker is computed in the guest so the echoed command cannot match.
    steps = ((rb'login: $', 'root\n'), (rb'Password: $', PASSWORD + '\n'), (rb'# $',
             f'curl -fsS http://{host}/{script}.sh -o /root/{script}.sh && bash /root/{script}.sh {phase} {host}; '
             f'echo {tag.decode()}-$((40+2))-END\n'),
             (tag + rb'-42-END\r*\n', 'poweroff\n'))
    timed_out = False
    try:
        for pattern, text in steps:
            while not re.search(pattern, buf):
                if time.time() > deadline or p.poll() is not None: raise TimeoutError(pattern)
                if select.select([master], [], [], 1)[0]:
                    try: data = os.read(master, 65536)
                    except OSError: data = b''
                    log.write(data); log.flush(); buf = (buf + data)[-4096:]
                    pending += data; *lines, pending = pending.split(b'\n')
                    for line in lines:
                        if tag + b' ' in line:   # a terminal escape can precede the first marker after the command line
                            marker = line[line.index(tag + b' '):].decode(errors='replace').strip()
                            stamps.write(f'{time.clock_gettime_ns(time.CLOCK_UPTIME_RAW)}\t{marker}\n'); stamps.flush()
            buf = b''; os.write(master, text.encode())
        while p.poll() is None and time.time() < deadline:
            if select.select([master], [], [], 1)[0]:
                try: log.write(os.read(master, 65536))
                except OSError: pass
        timed_out = p.poll() is None
    except TimeoutError as e:
        timed_out = p.poll() is None
        print(f'  {phase}: no {e.args[0]!r}', flush=True)
    if isinstance(cmd, Natemu): cmd.stop()
    else:
        if p.poll() is None: stop_group(p)
        os.close(master)
    log.close(); stamps.close()
    return p.wait(), timed_out, round(time.time() - t0, 1)
