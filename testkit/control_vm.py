"""One VM driven over its control socket (docs/guide/control-api.md): natemu started with a socket, the case's driver on a
thread, and what the VM left for the judge."""
import dataclasses
import os
import re
import shutil
import tempfile
import threading
import time
from pathlib import Path

from testkit.control_client import Control, RpcError
from testkit.launch import Natemu, stop_group


VM_SECONDS = 240
CMDLINE = 'console=ttyS0 earlyprintk=serial mitigations=off nokaslr'
SUN_PATH = 103                  # the longest socket path macOS takes
SOCKET_MARGIN = 16              # natemu makes the socket as DIR/.cPIDn/s first (docs/guide/control-api.md: about 10 bytes)

READY_SECONDS = 150             # boot, modprobe and the readers, at most


@dataclasses.dataclass(frozen=True)
class Run:
    """What one VM left for its judge."""
    case: str
    vcpus: int
    serial: str                     # COM1, with \r removed
    stderr: str
    returncode: int | None
    timeout: bool                   # killed at VM_SECONDS, or after the driver ended with the VM still running
    control: dict                   # what the driver sent and got: answers, errors, the `stopped` reason


class Driver:
    """The host's side of one run: the socket, the serial log, and whether natemu still runs."""
    def __init__(self, sock: Path, serial: Path, process):
        self.sock, self.serial, self.process, self.control = sock, serial, process, {}

    def alive(self) -> bool:
        return self.process.poll() is None

    def text(self) -> str:
        return self.serial.read_text(errors='replace').replace('\r', '') if self.serial.exists() else ''

    def until(self, test, seconds: float, what: str):
        """Waits until test(serial text) is true; raises if natemu ends or `seconds` pass first."""
        end = time.monotonic() + seconds
        while not test(self.text()):
            if not self.alive(): raise RuntimeError(f'natemu exited while waiting for {what}')
            if time.monotonic() >= end: raise RuntimeError(f'no {what} within {seconds} s')
            time.sleep(0.1)

    def connect(self) -> Control:
        return Control.connect(self.sock, timeout=READY_SECONDS, alive=self.alive)

    def ready(self) -> Control:
        """A connection once the guest's readers are ready."""
        vm = self.connect()
        self.until(lambda t: re.search(r'^CONTROL-READY$', t, re.M), READY_SECONDS, 'CONTROL-READY from the guest')
        return vm

    def quit(self):
        vm = self.connect()
        self.control['quit'] = vm.call('quit')
        self.control['stopped'] = vm.wait_stopped()
        vm.close()


def answer(call):
    """A call's result, or its error as {'code', 'data'}."""
    try: return call()
    except RpcError as e: return {'code': e.code, 'data': e.data}


def socket_folder(work: Path) -> tuple[Path, bool]:
    """Where the socket goes: the case's folder if the path (with natemu's temporary folder) fits sun_path, else a
    private folder the runner makes (and removes): (folder, made)."""
    if len(str(work.resolve() / 'c.sock').encode()) + SOCKET_MARGIN <= SUN_PATH: return work.resolve(), False
    folder = Path(tempfile.mkdtemp(prefix='nm-'))
    if len(str(folder / 'c.sock').encode()) + SOCKET_MARGIN > SUN_PATH:     # a long TMPDIR
        shutil.rmtree(folder)
        folder = Path(tempfile.mkdtemp(prefix='nm-', dir='/tmp'))
    return folder, True


def attend(vm: Natemu, name: str, cases, key: str, driver=Driver) -> Run:
    """Starts `vm` for case `name`, its driver on a thread; stopped at VM_SECONDS, or 20 s after the driver ended.
    The caller passes its cases, command-line key and Driver."""
    case = cases[name]
    work, launch = vm.workdir, vm.launch
    folder, made = socket_folder(work)
    sock = folder / 'c.sock'
    serial = work / 'serial.log'
    launch.set('control.socket', str(sock))
    launch.set('boot.kernel.cmdline', ' '.join([CMDLINE, *getattr(case, 'words', ()), f'{key}={name}']))
    started, timeout = time.monotonic(), False
    try:
        with vm:
            process = vm.proc
            driver = driver(sock, serial, process)

            def drive():
                try: case.drive(driver)
                except Exception as e: driver.control['error'] = f'{type(e).__name__}: {e}'
            thread = threading.Thread(target=drive, daemon=True)
            thread.start()
            driver_end = None
            try:
                while process.poll() is None:
                    if driver_end is None and not thread.is_alive(): driver_end = time.monotonic()
                    if time.monotonic() - started >= VM_SECONDS or (driver_end and time.monotonic() - driver_end >= 20):
                        timeout = True
                        stop_group(process)
                        break
                    time.sleep(0.1)
            except BaseException:
                stop_group(process)
                raise
            thread.join(30)
            if thread.is_alive(): driver.control.setdefault('error', 'the driver did not finish 30 s after natemu exited')
        socket_left = os.path.lexists(sock)
    finally:
        if made: shutil.rmtree(folder, ignore_errors=True)
    control = dict(driver.control, socket_left=socket_left)
    if socket_left: control.setdefault('error', f'the socket {sock} is still there after natemu exited')
    return Run(name, launch.get('machine.vcpus'), serial.read_text(errors='replace').replace('\r', '') if serial.exists() else '',
               (work / 'stderr.log').read_text(errors='replace'), process.returncode, timeout, control)
