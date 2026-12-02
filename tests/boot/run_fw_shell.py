#!/usr/bin/env python3
"""OVMF (the framework's `ovmf` input: edk2-stable202608, OvmfPkgX64, DEBUG) in natemu's firmware boot mode from the
reset vector to the EFI shell: milestone P-A of the UEFI plan (docs/restructure/ovmf-plan.md).

    tests/boot/run_fw_shell.py --natemu NATEMU --runtime RUNTIME --fexc FEXC --out DIR [--vcpus N] [--ram SIZE]

One VM through the `natemu` CLI: `--firmware OVMF.fd`, 1 vCPU, 3 GiB, no disk, the Bochs display, the debug console
(`debug.debugcon`, port 402H) into DIR/debug.log, COM1 into DIR/serial.log, the control socket (docs/control-api.md).
With nothing to boot, the firmware's boot manager ends in the EFI shell, which waits five seconds for a key before its
start-up script and then prints its prompt on every console, COM1 included.

Pass:
- the debug log reaches BDS (the boot manager's `[Bds]` lines) with no `ASSERT` line;
- the shell prompt `Shell> ` appears on COM1;
- the run ends by the runner's `quit` (`natemu: Cancelled`, exit status 2).
Recorded, not judged (DIR/fw-shell.json, and printed): the display at the prompt (a `snapshot` written to
DIR/shell.png: its size and how many colours it has), and what the shell answers to `ver` and `time` typed through the
control API's `send_input` (the firmware's PS/2 keyboard driver; the answers are read from COM1), and the firmware's
PCI resource lines and errors from the debug log.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, os, re, shutil, subprocess, tempfile, threading, time

from control_client import Control, RpcError, tap, type_text
from io_common import stop_group

INPUT = 'NATEMU_INPUT_OVMF'
VM_SECONDS = 900                    # the whole run
PROMPT_SECONDS = 780                # reset to the prompt
ANSWER_SECONDS = 30                 # a typed command's answer
PROMPT = 'Shell> '
BDS = '[Bds]'
ESCAPES = re.compile(r'\x1b\[[0-9;?]*[A-Za-z]')


def plain(serial: bytes) -> str:
    """COM1's text without the terminal's escape sequences and carriage returns."""
    return ESCAPES.sub('', serial.decode(errors='replace')).replace('\r', '')


def png_colours(data: bytes) -> tuple:
    """(width, height, distinct pixel values) of a snapshot's PNG."""
    import png                  # pypng (testkit/requirements.lock)
    w, h, rows, info = png.Reader(bytes=data).asRGB8()
    seen = set()
    for row in rows: seen.update(zip(*[iter(bytes(row))] * 3))
    return w, h, len(seen)


def judge(debug: str, serial: str, returncode, last_line: str, error) -> list:
    """Differences from the pass (empty: pass)."""
    d = []
    if BDS not in debug: d.append(f'the debug log never reached BDS (no {BDS} line); its last line: {debug.strip().splitlines()[-1:]}')
    if (bad := [l for l in debug.splitlines() if 'ASSERT' in l]): d.append(f'the firmware asserted: {bad[0][:200]!r}')
    if PROMPT not in serial: d.append(f'no shell prompt on COM1; its last line: {serial.strip().splitlines()[-1:]}')
    if error: d.append(f'driver: {error}')
    if (returncode, last_line) != (2, 'natemu: Cancelled'):
        d.append(f'natemu ended with status {returncode} and {last_line!r}, expected 2 and "natemu: Cancelled" (the runner\'s quit)')
    return d


class Driver:
    def __init__(self, out: pathlib.Path, sock: pathlib.Path, process):
        self.out, self.sock, self.process, self.notes, self.error = out, sock, process, {}, None

    def serial(self) -> str:
        p = self.out / 'serial.log'
        return plain(p.read_bytes()) if p.exists() else ''

    def debug(self) -> str:
        p = self.out / 'debug.log'
        return p.read_text(errors='replace').replace('\r', '') if p.exists() else ''

    def until(self, test, seconds: float, what: str):
        end = time.monotonic() + seconds
        while not test():
            if self.process.poll() is not None: raise RuntimeError(f'natemu exited while waiting for {what}')
            if 'ASSERT' in self.debug(): raise RuntimeError(f'the firmware asserted while the runner waited for {what}')
            if time.monotonic() >= end: raise RuntimeError(f'no {what} within {seconds} s')
            time.sleep(0.2)

    def typed(self, vm, text: str, answer: str) -> bool:
        """Types `text` and Enter on the PS/2 keyboard; whether COM1 then shows a new `answer` line and a new prompt."""
        before = self.serial()
        type_text(vm, text + '\n')
        try:
            self.until(lambda: re.search(answer, self.serial()[len(before):]) and self.serial()[len(before):].rstrip('\n').endswith(PROMPT.rstrip())
                       , ANSWER_SECONDS, f'the answer to {text!r}')
            return True
        except RuntimeError as e:
            if 'exited' in str(e): raise
            return False

    def drive(self):
        vm = Control.connect(self.sock, timeout=60, alive=lambda: self.process.poll() is None)
        started = time.monotonic()
        try:
            # The shell's five-second wait before startup.nsh: any key but Escape runs the script at once, Escape skips it.
            self.until(lambda: 'Press ESC in' in self.serial() or PROMPT in self.serial(), PROMPT_SECONDS, 'the EFI shell on COM1')
            self.notes['shell_banner_s'] = round(time.monotonic() - started, 1)
            if PROMPT not in self.serial():
                try: vm.send_input(tap('Escape'))
                except RpcError as e: self.notes['escape'] = f'send_input: {e}'
            self.until(lambda: PROMPT in self.serial(), PROMPT_SECONDS, 'the shell prompt on COM1')
            self.notes['prompt_s'] = round(time.monotonic() - started, 1)
            try:
                w, h, png = vm.snapshot(timeout=30)
                (self.out / 'shell.png').write_bytes(png)
                self.notes['snapshot'] = dict(zip(('width', 'height', 'colours'), png_colours(png)))
            except (RpcError, TimeoutError, AssertionError) as e:
                self.notes['snapshot'] = f'{type(e).__name__}: {e}'
            try:
                self.notes['ver_typed'] = self.typed(vm, 'ver', r'UEFI v\d')
                self.notes['time_typed'] = self.typed(vm, 'time', r'\d\d:\d\d:\d\d')
                self.notes['date_typed'] = self.typed(vm, 'date', r'\d\d/\d\d/\d{4}')
            except RpcError as e:
                self.notes['typed'] = f'send_input: {e}'
        finally:
            if self.process.poll() is None:                 # also after a failure: end the VM now
                vm.call('quit')
                self.notes['stopped'] = vm.wait_stopped()
            vm.close()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--natemu', type=pathlib.Path, required=True)
    ap.add_argument('--runtime', type=pathlib.Path, required=True)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--vcpus', type=int, default=1)
    ap.add_argument('--ram', default='3G')
    ap.add_argument('--set', action='append', default=[], help='more natemu settings (KEY=VALUE)')
    a = ap.parse_args()
    d = os.environ.get(INPUT)
    if not d: raise SystemExit(f'{INPUT} is not set: the framework builds OVMF (tests/boot/built_inputs.py)')
    out = a.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    folder = pathlib.Path(tempfile.mkdtemp(prefix='nm-', dir='/tmp'))      # a short path: a socket's is at most 104 bytes
    sock = folder / 'c.sock'
    command = [str(a.natemu.resolve()), '--runtime', str(a.runtime.resolve()), '--fexc', str(a.fexc.resolve()),
               '--firmware', str(pathlib.Path(d) / 'OVMF.fd'), '--vcpus', str(a.vcpus), '--ram', a.ram, '--compile-cache', 'off',
               '--serial', str(out / 'serial.log'), '--set', f'debug.debugcon={out / "debug.log"}',
               '--set', 'display.device=bochs', '--set', f'control.socket={sock}']
    for s in a.set: command += ['--set', s]
    (out / 'command.json').write_text(json.dumps(command, indent=1) + '\n')
    env = {k: v for k, v in os.environ.items() if k not in ('NATEMU_PERF_LOG', 'NATEMU_COMPILE_CACHE')}
    started = time.monotonic()
    try:
        with (out / 'stdout.log').open('wb') as so, (out / 'stderr.log').open('wb') as se:
            process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=so, stderr=se, env=env, start_new_session=True)
            driver = Driver(out, sock, process)

            def drive():
                try: driver.drive()
                except Exception as e: driver.error = f'{type(e).__name__}: {e}'
            thread = threading.Thread(target=drive, daemon=True)
            thread.start()
            ended = None
            try:
                while process.poll() is None:
                    if ended is None and not thread.is_alive(): ended = time.monotonic()
                    if time.monotonic() - started >= VM_SECONDS or (ended and time.monotonic() - ended >= 20):
                        driver.error = driver.error or 'the VM ran on: stopped by the runner'
                        stop_group(process)
                        break
                    time.sleep(0.1)
            except BaseException:
                stop_group(process)
                raise
            thread.join(30)
    finally:
        shutil.rmtree(folder, ignore_errors=True)
    debug, serial = driver.debug(), driver.serial()
    stderr = (out / 'stderr.log').read_text(errors='replace')
    last = (stderr.strip().splitlines() or [''])[-1]
    diffs = judge(debug, serial, process.returncode, last, driver.error)
    notes = dict(driver.notes, seconds=round(time.monotonic() - started, 1), debug_lines=len(debug.splitlines()),
                 pci=[l for l in debug.splitlines() if re.search(r'PciBus: Resource Map|Base = 0x|PciHostBridge|Pci(Mem|Io)', l)][:80],
                 errors=[l for l in debug.splitlines() if re.search(r'ASSERT|ERROR|[Ee]rror|Unsupported|Device Error|fail', l)][:80])
    (out / 'fw-shell.json').write_text(json.dumps(notes, indent=1) + '\n')
    for k, v in notes.items():
        if k not in ('pci', 'errors'): print(f'{k}: {v}', flush=True)
    print('debug log tail:\n  ' + '\n  '.join(debug.splitlines()[-25:]), flush=True)
    print('COM1 tail:\n  ' + '\n  '.join(serial.splitlines()[-15:]), flush=True)
    if diffs: print('natemu stderr tail:\n  ' + '\n  '.join(stderr.splitlines()[-25:]), flush=True)
    print('fw-shell: ' + ('pass' if not diffs else 'FAIL ' + '; '.join(diffs)), flush=True)
    (out / 'results.json').write_text(json.dumps({'results': [{'name': 'fw-shell', 'outcome': 'fail' if diffs else 'match', 'diffs': diffs}]}, indent=1) + '\n')
    return 1 if diffs else 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
