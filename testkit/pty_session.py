"""A VM driven over its serial console as a person types: natemu or another emulator on a pty."""
import os
import pathlib
import pty
import re
import select
import subprocess
import time
from typing import NamedTuple

from testkit.launch import Natemu, stop_group
from testkit.launchfile import LaunchFile


class NatemuCmd(NamedTuple):
    """natemu's start (a Session's `cmd` besides QEMU's argument list): the binary and its launch file."""
    binary: pathlib.Path
    launch: LaunchFile


def cmd_text(cmd) -> str:
    return ' '.join(str(c) for c in cmd) if isinstance(cmd, list) else f'{cmd.binary} --config <the run folder>/launch.toml'


ANSI = re.compile(r'\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][A-B0-2]|\x1b[=>78cM]')


def plain(raw: bytes) -> str:
    return ANSI.sub('', raw.decode(errors='replace').replace('\r', ''))


class Session:
    """A VM on a pty: COM1 is the pty. `expect` waits for a pattern in the (escape-stripped) text after the last match."""

    def __init__(self, cmd, work: pathlib.Path):
        self.work, self.raw, self.pos, self.t0 = work, b'', 0, time.time()
        master, slave = pty.openpty()
        self.master = master
        self.vm = None
        self.log = open(work / 'serial.log', 'wb')
        self.sent = open(work / 'transcript.txt', 'w')
        if isinstance(cmd, NatemuCmd):      # standard error in work/stderr.log, the launch in work/launch.toml
            self.err = None
            self.vm = Natemu(cmd.binary, cmd.launch, work, stdin=slave, stdout=slave).start()
            self.p = self.vm.proc
        else:
            self.err = open(work / 'stderr.log', 'wb')
            self.p = subprocess.Popen([str(c) for c in cmd], stdin=slave, stdout=slave, stderr=self.err, start_new_session=True)
        os.close(slave)

    def text(self) -> str:
        return plain(self.raw)

    def pump(self, seconds: float = 1.0) -> bool:
        """Read what COM1 has written (up to `seconds`); False when the VM's output has ended."""
        if not select.select([self.master], [], [], seconds)[0]: return True
        try: data = os.read(self.master, 65536)
        except OSError: return False
        if not data: return False
        self.raw += data; self.log.write(data); self.log.flush()
        return True

    def expect(self, pattern: str, timeout: float) -> bool:
        """Wait for `pattern` after the last match of `expect`; the position moves past it."""
        end = time.time() + timeout
        while True:
            m = re.search(pattern, self.text()[self.pos:])
            if m:
                self.pos += m.end()
                return True
            if time.time() > end or self.p.poll() is not None and not self.pump(0.2): return False
            self.pump(1.0)

    def send(self, text: str, pause: float = 0.3, key: float = 0.03):
        """Keys as a person types them, one at a time `key` seconds apart (GRUB's serial line has no flow control); `key`
        0 writes the text at once (Linux's tty: both UARTs take host input only as fast as their FIFO empties)."""
        self.sent.write(f'{time.time() - self.t0:8.1f}s send {text!r}\n'); self.sent.flush()
        if not key: os.write(self.master, text.encode()); self.pump(0.0)
        for ch in text if key else '':
            os.write(self.master, ch.encode())
            time.sleep(key)
            self.pump(0.0)
        time.sleep(pause)

    def settle(self, seconds: float):
        end = time.time() + seconds
        while time.time() < end and (self.p.poll() is None or self.pump(0.2)): self.pump(1.0)

    def mark(self, what: str):
        self.sent.write(f'{time.time() - self.t0:8.1f}s {what}\n'); self.sent.flush()

    def close(self):
        self.killed = self.p.poll() is None
        if self.vm: self.vm.stop()                  # also one that ended by itself: it confirms its settings
        elif self.killed: stop_group(self.p)
        for _ in range(20):
            if not self.pump(0.1): break
        os.close(self.master)
        for f in (self.log, self.sent, self.err):
            if f: f.close()
        return self.p.returncode
