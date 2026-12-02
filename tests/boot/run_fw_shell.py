#!/usr/bin/env python3
"""OVMF (the framework's `ovmf` input: edk2-stable202608, OvmfPkgX64, DEBUG) in natemu's firmware boot mode from the
reset vector to the EFI shell: milestone P-A of the UEFI plan (docs/restructure/ovmf-plan.md).

    tests/boot/run_fw_shell.py --natemu NATEMU --runtime RUNTIME --fexc FEXC --out DIR [--vcpus N] [--ram SIZE] [--end quit|poweroff|reset]
                                [--image ovmf|ovmf-24mhz] [--countdown [--countdown-bounds LO,HI]]

One VM through the `natemu` CLI: `--firmware OVMF.fd`, 1 vCPU, 3 GiB, no disk, the Bochs display, the debug console
(`debug.debugcon`, port 402H) into DIR/debug.log, COM1 into DIR/serial.log, the control socket (docs/control-api.md).
With nothing to boot, the boot manager says so on every console and waits for a key, then shows BootManagerMenuApp's
box of boot options, among them the EFI shell (an application: OVMF never boots it by itself). The runner presses a
key, moves the highlight to "EFI Internal Shell" (read from what the box draws on COM1), presses Enter, and skips the
shell's five-second wait before its start-up script with Escape. Each key goes to the PS/2 keyboard through the control
API's `send_input`; only if COM1 shows no effect within 10 s is it sent to COM1 instead (`--serial-stdin`), and the
record says which.

Pass:
- the debug log reaches BDS (the boot manager's `[Bds]` lines) with no `ASSERT` line;
- the shell prompt `Shell> ` appears on COM1;
- the display shows it too: a `snapshot` through the control API (DIR/shell.png) has more than one colour;
- every key was taken from the PS/2 keyboard, and `ver`, `time` and `date` typed there are answered on COM1 (the
  version line, the RTC's time and date);
- no BAR in the firmware's 64-bit window (the debug log's resource map has no Mem64 line);
- the run ends as `--end` says: `quit`, the runner's quit (`stopped: cancelled`, `natemu: Cancelled`, exit status 2);
  `poweroff`, the shell's `reset -s` typed on the keyboard (the firmware writes SLP_TYP 0 and SLP_EN to PM1a control:
  `stopped: power_off`, `natemu: Power(1)`, status 0); `reset`, the shell's `reset` (the firmware writes 06H to the
  reset control register CF9H: `stopped: reset`, `natemu: Power(2)`, status 2; natemu ends the run at a reset).
`--image ovmf-24mhz` boots the `ovmf-24mhz` input (PcdFSBClock=24000000) instead of the stock one. `--countdown` (unknown U1 of
the plan: does the firmware's 1 GHz APIC-rate assumption stretch its timeouts?) lets the shell's start-up wait run out
instead of pressing Escape: the host times, from the first "Press ESC in 5 seconds" line on COM1 to the shell prompt, the
five-second countdown (`countdown_s`, with each step's time in `countdown_steps`). The shell counts with gBS->Stall(1000000)
(ShellPkg/Application/Shell/Shell.c:1342), which waits on the Metronome (a TimerLib delay) and so on the ACPI PM timer
(3.579545 MHz), not on the APIC timer. `--countdown-bounds LO,HI` fails the run when the time is outside them.
Also recorded in DIR/fw-shell.json and printed: the seconds to the boot manager and to the prompt (an observation, not
a benchmark), the firmware's PCI resource lines and error lines. A wait ends with a failure when neither log grows for
60 s; the run is capped at 300 s.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, os, re, shutil, subprocess, tempfile, threading, time

from control_client import Control, RpcError, tap, type_text
from io_common import stop_group

INPUT = 'NATEMU_INPUT_OVMF'
INPUTS = {'ovmf': 'NATEMU_INPUT_OVMF', 'ovmf-24mhz': 'NATEMU_INPUT_OVMF_24MHZ'}
STEP = re.compile(r'Press ESC in (\d+) seconds')
VM_SECONDS = 300                    # the whole run
IDLE_SECONDS = 60                   # neither COM1 nor the debug log grows while the runner waits: the run is stuck
ANSWER_SECONDS = 20                 # a typed command's answer
KEY_SECONDS = 10                    # a key's effect on COM1
# --end: the shell command typed (None: the runner's quit), the `stopped` reason, natemu's last line and exit status.
ENDS = {'quit': (None, 'cancelled', 'natemu: Cancelled', 2),
        'poweroff': ('reset -s', 'power_off', 'natemu: Power(1)', 0),
        'reset': ('reset', 'reset', 'natemu: Power(2)', 2)}
MENU = 'Please select boot device:' # BootManagerMenuApp's box
SHELL = 'EFI Internal Shell'        # its entry
# The entry the box last drew selected: white on black (SGR 40; the box and the other entries are on blue), the cursor
# address, then the entry's text (BootManagerMenu.c, BootMenuSelectItem).
HIGHLIGHT = re.compile(r'\x1b\[40m\x1b\[\d+;\d+H([^\x1b]+)')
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


def judge(debug: str, serial: str, returncode, last_line: str, error, notes: dict, end: str = 'quit') -> list:
    """Differences from the pass (empty: pass)."""
    d = []
    snap = notes.get('snapshot')
    if not isinstance(snap, dict) or snap['colours'] < 2: d.append(f'the display at the prompt: {snap!r}, expected a picture with text')
    if (com1 := [k for k, how in notes.get('keys', []) if how != 'ps2']): d.append(f'keys the firmware took only from COM1, not the PS/2 keyboard: {com1}')
    for cmd in ('ver', 'time', 'date'):
        if (notes.get(cmd) or {}).get('by') != 'ps2' and PROMPT in serial: d.append(f'`{cmd}` typed on the PS/2 keyboard: {notes.get(cmd)!r}')
    if (m64 := [l for l in debug.splitlines() if re.search(r'Type = +P?Mem64', l)]): d.append(f"the firmware used its 64-bit PCI window: {m64[0][:160]!r}")
    if BDS not in debug: d.append(f'the debug log never reached BDS (no {BDS} line); its last line: {debug.strip().splitlines()[-1:]}')
    if (bad := [l for l in debug.splitlines() if 'ASSERT' in l]): d.append(f'the firmware asserted: {bad[0][:200]!r}')
    if PROMPT not in serial: d.append(f'no shell prompt on COM1; its last line: {serial.strip().splitlines()[-1:]}')
    if error: d.append(f'driver: {error}')
    if 'countdown_bounds' in notes:
        lo, hi = notes['countdown_bounds']
        t = notes.get('countdown_s')
        if t is None or not lo <= t <= hi: d.append(f'the start-up countdown took {t} s, expected {lo} to {hi} s')
    _, reason, line, status = ENDS[end]
    if (notes.get('stopped'), returncode, last_line) != (reason, status, line):
        d.append(f'the run ended with `stopped: {notes.get("stopped")}`, status {returncode} and {last_line!r}; expected '
                 f'{reason}, {status} and {line!r} ({end})')
    return d


class Driver:
    def __init__(self, out: pathlib.Path, sock: pathlib.Path, process, end: str, countdown: bool = False, esc_com1: bool = False):
        self.out, self.sock, self.process, self.end, self.notes, self.error = out, sock, process, end, {}, None
        self.countdown, self.esc_com1 = countdown, esc_com1

    def serial(self) -> str:
        p = self.out / 'serial.log'
        return plain(p.read_bytes()) if p.exists() else ''

    def debug(self) -> str:
        p = self.out / 'debug.log'
        return p.read_text(errors='replace').replace('\r', '') if p.exists() else ''

    def size(self) -> int:
        return sum((self.out / f).stat().st_size for f in ('serial.log', 'debug.log') if (self.out / f).exists())

    def until(self, test, seconds: float, what: str, poll: float = 0.2):
        """Waits for test(); raises when natemu exits, the firmware asserts, `seconds` pass, or neither log grows for
        IDLE_SECONDS (a firmware that is waiting for the runner writes nothing, so every wait here follows a key)."""
        end, size, grew = time.monotonic() + seconds, self.size(), time.monotonic()
        while not test():
            if self.process.poll() is not None: raise RuntimeError(f'natemu exited while waiting for {what}')
            if 'ASSERT' in self.debug(): raise RuntimeError(f'the firmware asserted while the runner waited for {what}')
            now = time.monotonic()
            if (n := self.size()) != size: size, grew = n, now
            if now >= end: raise RuntimeError(f'no {what} within {seconds} s')
            if now - grew >= IDLE_SECONDS: raise RuntimeError(f'no {what}: COM1 and the debug log stood still for {IDLE_SECONDS} s')
            time.sleep(poll)

    def settle(self, quiet: float = 1.5, seconds: float = 60) -> str:
        """COM1's text once nothing new came for `quiet` seconds."""
        end, last, since = time.monotonic() + seconds, self.serial(), time.monotonic()
        while time.monotonic() < end and time.monotonic() - since < quiet:
            time.sleep(0.2)
            now = self.serial()
            if now != last: last, since = now, time.monotonic()
        return last

    def com1(self, data: bytes):
        """Bytes to COM1's receiver (the firmware's serial terminal is a console input too)."""
        self.process.stdin.write(data)
        self.process.stdin.flush()

    def key(self, vm, code: str, serial: bytes, what: str, done):
        """One key: on the PS/2 keyboard first (`send_input`); if done() is not true within KEY_SECONDS, the same key on
        COM1. Notes which one the firmware took."""
        how = 'ps2'
        try:
            vm.send_input(tap(code))
            self.until(done, KEY_SECONDS, what)
        except (RpcError, RuntimeError) as e:
            if 'exited' in str(e) or 'asserted' in str(e): raise
            how = 'com1'
            self.com1(serial)
            self.until(done, KEY_SECONDS, f'{what} (after the key on COM1 too)')
        self.notes.setdefault('keys', []).append([what, how])

    def typed(self, vm, text: str, answer: str):
        """Types `text` and Enter on the PS/2 keyboard (on COM1 if the shell shows no answer): the lines COM1 then
        shows when they have an `answer` line and a new prompt, else None."""
        for how in ('ps2', 'com1'):
            before = self.serial()
            if how == 'ps2': type_text(vm, text + '\n')
            else: self.com1(text.encode() + b'\r')
            got = lambda: self.serial()[len(before):]
            try:
                self.until(lambda: re.search(answer, got()) and got().rstrip().endswith(PROMPT.rstrip()), ANSWER_SECONDS, f'the answer to {text!r}')
                return {'by': how, 'lines': [l for l in got().splitlines() if l.strip()][:8]}
            except RuntimeError as e:
                if 'exited' in str(e) or 'asserted' in str(e): raise
                self.com1(b'\r')                # ends whatever part of the line arrived
                self.settle()
        return None

    def count(self):
        """Times the shell's start-up countdown on the host without a key: the first "Press ESC in N seconds" line to the
        prompt, and each step's first appearance."""
        steps, t0 = {}, None
        self.until(lambda: 'Press ESC in' in self.serial(), VM_SECONDS, 'the start-up countdown on COM1', poll=0.01)
        if self.esc_com1: self.com1(b'\x1b')       # a lone ESC: the terminal driver waits its 2 s timer event for a sequence's rest
        while PROMPT not in (text := self.serial()):
            now = time.monotonic()
            for n in STEP.findall(text): steps.setdefault(int(n), now)
            if steps and t0 is None: t0 = min(steps.values())
            if self.process.poll() is not None: raise RuntimeError('natemu exited during the countdown')
            if now - (t0 or now) > 120: raise RuntimeError('the countdown ran over 120 s')
            time.sleep(0.02)
        end = time.monotonic()
        for n in STEP.findall(text): steps.setdefault(int(n), t0)
        self.notes['countdown_s'] = round(end - t0, 2)
        self.notes['countdown_steps'] = {n: round(t - t0, 2) for n, t in sorted(steps.items(), reverse=True)}

    def raw(self) -> str:
        p = self.out / 'serial.log'
        return p.read_bytes().decode(errors='replace') if p.exists() else ''

    def drive(self):
        vm = Control.connect(self.sock, timeout=60, alive=lambda: self.process.poll() is None)
        started = time.monotonic()
        try:
            # With nothing to boot, the boot manager says so and waits for a key, then starts BootManagerMenuApp, a box
            # of the boot options left: the shell is one of them (OVMF registers it as LOAD_OPTION_CATEGORY_APP, which
            # automatic boot skips).
            self.until(lambda: 'Press any key to enter the Boot Manager Menu' in self.serial(), VM_SECONDS, 'the boot manager on COM1')
            self.notes['boot_manager_s'] = round(time.monotonic() - started, 1)
            entries = lambda: [e.strip() for e in HIGHLIGHT.findall(self.raw()) if e.strip().startswith('EFI ')]
            self.key(vm, 'Enter', b'\r', 'any key', lambda: MENU in self.serial() and entries())
            for _ in range(8):
                drawn = entries()
                if drawn[-1] == SHELL: break
                self.key(vm, 'ArrowDown', b'\x1b[B', 'down', lambda: len(entries()) > len(drawn))
            else:
                raise RuntimeError(f'{SHELL!r} never selected; the box selected {entries()[-4:]}')
            # The shell waits five seconds for a key before startup.nsh; Escape skips the wait.
            self.key(vm, 'Enter', b'\r', 'boot the shell', lambda: 'Press ESC in' in self.serial() or PROMPT in self.serial())
            if self.countdown: self.count()
            elif PROMPT not in self.serial(): self.key(vm, 'Escape', b'\x1b', 'skip startup.nsh', lambda: PROMPT in self.serial())
            self.until(lambda: PROMPT in self.serial(), VM_SECONDS, 'the shell prompt on COM1')
            self.notes['prompt_s'] = round(time.monotonic() - started, 1)
            try:
                w, h, png = vm.snapshot(timeout=30)
                (self.out / 'shell.png').write_bytes(png)
                self.notes['snapshot'] = dict(zip(('width', 'height', 'colours'), png_colours(png)))
            except (RpcError, TimeoutError, AssertionError) as e:
                self.notes['snapshot'] = f'{type(e).__name__}: {e}'
            self.notes['ver'] = self.typed(vm, 'ver', r'UEFI v\d')
            self.notes['time'] = self.typed(vm, 'time', r'\d\d:\d\d:\d\d')
            self.notes['date'] = self.typed(vm, 'date', r'\d\d/\d\d/\d{4}')
            # The end (plan P7): the shell's own power-off or reset, typed on the PS/2 keyboard, or the runner's quit.
            if (command := ENDS[self.end][0]):
                type_text(vm, command + '\n')
                self.notes['stopped'] = vm.wait_stopped(timeout=KEY_SECONDS)
        finally:
            if self.process.poll() is None:                 # also after a failure: end the VM now
                try:
                    vm.call('quit', timeout=KEY_SECONDS)
                    self.notes.setdefault('stopped', vm.wait_stopped())
                except (ConnectionError, OSError, TimeoutError): pass      # it ended meanwhile
            vm.close()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--natemu', type=pathlib.Path, required=True)
    ap.add_argument('--runtime', type=pathlib.Path, required=True)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--vcpus', type=int, default=1)
    ap.add_argument('--ram', default='3G')
    ap.add_argument('--end', choices=sorted(ENDS), default='quit', help='how the run ends (see the module doc)')
    ap.add_argument('--image', choices=sorted(INPUTS), default='ovmf', help='the firmware input (default: the stock OVMF)')
    ap.add_argument('--countdown', action='store_true', help="time the shell's start-up countdown instead of pressing Escape")
    ap.add_argument('--countdown-esc-com1', action='store_true', help='send a lone ESC on COM1 at the first countdown line: the countdown ends when the terminal driver, after its 2 s timer event (TerminalConIn.c:1293), delivers it, so the time is the APIC-timer-driven event\'s (to the next whole second: the shell polls once per Stall)')
    ap.add_argument('--countdown-bounds', help='LO,HI seconds the countdown must take (with --countdown)')
    ap.add_argument('--set', action='append', default=[], help='more natemu settings (KEY=VALUE)')
    a = ap.parse_args()
    var = INPUTS[a.image]
    d = os.environ.get(var)
    if not d: raise SystemExit(f'{var} is not set: the framework builds OVMF (tests/boot/built_inputs.py)')
    out = a.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    folder = pathlib.Path(tempfile.mkdtemp(prefix='nm-', dir='/tmp'))      # a short path: a socket's is at most 104 bytes
    sock = folder / 'c.sock'
    command = [str(a.natemu.resolve()), '--runtime', str(a.runtime.resolve()), '--fexc', str(a.fexc.resolve()),
               '--firmware', str(pathlib.Path(d) / 'OVMF.fd'), '--vcpus', str(a.vcpus), '--ram', a.ram, '--compile-cache', 'off',
               '--serial', str(out / 'serial.log'), '--serial-stdin', '--set', f'debug.debugcon={out / "debug.log"}',
               '--set', 'display.device=bochs', '--set', f'control.socket={sock}']
    for s in a.set: command += ['--set', s]
    (out / 'command.json').write_text(json.dumps(command, indent=1) + '\n')
    env = {k: v for k, v in os.environ.items() if k not in ('NATEMU_PERF_LOG', 'NATEMU_COMPILE_CACHE')}
    started = time.monotonic()
    try:
        with (out / 'stdout.log').open('wb') as so, (out / 'stderr.log').open('wb') as se:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=so, stderr=se, env=env, start_new_session=True)
            driver = Driver(out, sock, process, a.end, a.countdown, a.countdown_esc_com1)
            if a.countdown_bounds: driver.notes['countdown_bounds'] = [float(x) for x in a.countdown_bounds.split(',')]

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
    diffs = judge(debug, serial, process.returncode, last, driver.error, driver.notes, a.end)
    notes = dict(driver.notes, image=a.image, seconds=round(time.monotonic() - started, 1), debug_lines=len(debug.splitlines()),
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
