#!/usr/bin/env python3
"""OVMF (the framework's `ovmf-24mhz` input: edk2-stable202608, OvmfPkgX64, DEBUG, the APIC rate natemu's) in natemu's UEFI
boot from the reset vector to the EFI shell: milestone P-A of the UEFI plan (docs/restructure/ovmf-plan.md) and its stage 3.

The driver FwShell; a case's `params` say how the run ends, the firmware and the rest (family.toml).

One VM through the `natemu` CLI from the case's launch file (family.toml: the engine, 1 vCPU, 3 GiB unless the case says
other, the Bochs display, the debug console (`debug.io.debugcon`, port 402H) into DIR/debug.log, COM1 on standard input
and into DIR/serial.log) plus what the script adds: the firmware (`boot.uefi.*`), the control socket (docs/guide/control-api.md).
No disk.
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
- the firmware's 64-bit PCI window is the one natemu forwards and declares (crates/host/src/pci/mod.rs `Window64`: 32
  GiB from where RAM ends, aligned to 32 GiB): `AddressWidthInitialization`'s `Pci64Base`/`Pci64Size` and every
  root-bridge dump's `MemAbove4G:` line name it, and every 64-bit BAR the resource map places (`Type = Mem64`/`PMem64`
  lines with a `Base`) lies inside it; with `--high-bar` some function's BAR is one of them (the mapped test function's, or
  the virtio-gpu display's memory window) and natemu's `natemu: mapped` report shows a region enabled at its base;
- the display's BAR0 (the function PciBus discovers as `VID = 0x1234, DID = 0x1111`, or `0x1AF4, 0x1050` for virtio-gpu), where the resource map places
  it, decodes: natemu's
  `natemu: mapped` report shows its region enabled at that base (a firmware boot keeps a 32-bit BAR0 at any size,
  crates/host/src/display/bochs.rs `requests`);
- with `low_memory`, the shell's `dmem` and `memmap` show the legacy video helper's work, or none of it, as the launch's
  `boot.uefi.legacy_video` says (int10.py), after a restart too; with the setting, COM1 has the helper's word before the
  first boot option runs (the shell is one);
- the run ends as `--end` says: `quit`, the runner's quit (`stopped: cancelled`, `natemu: Cancelled`, exit status 2);
  `poweroff`, the shell's `reset -s` typed on the keyboard (the firmware writes SLP_TYP 0 and SLP_EN to PM1a control:
  `stopped: power_off`, `natemu: Power(1)`, status 0); `reset-exit`, the shell's `reset` with `machine.on_reset = "exit"` (the case's launch)
  (the firmware writes 06H to the reset control register CF9H: `stopped: reset`, `natemu: Power(2)`, status 2);
  `reset`, the shell's `reset` with natemu's default for a UEFI boot (stage 3 of the plan): the control connection gets
  `stopped: reset`, natemu says it starts the machine again and stays the same process, the firmware comes up a second
  time to its boot manager (COM1 and the debug log go on in the same files), the runner connects to the control socket
  again, goes to the shell again with the PS/2 keyboard, and ends with `reset -s` as `poweroff` does.
`--image` is the firmware: `ovmf-24mhz` (the default: the `ovmf-24mhz` input, PcdFSBClock=24000000, the image natemu is
tested with); `ovmf`, the stock build (a user's own build: EFI timer events run about 42 times slow, U1); `ovmf-pair`,
the stock build as its two files (`boot.uefi.code`, `boot.uefi.vars`); `qemu-edk2`, a build natemu did not make: the
pair QEMU 11.1.2 installs beside its binary (share/qemu/edk2-x86_64-code.fd and edk2-i386-vars.fd, the pair its
firmware descriptor 60-edk2-x86_64.json names; QEMU's project built it from its own edk2 copy: it writes a debug log too,
and with nothing to boot it starts the shell by itself, so the runner goes through no menu: `shell_by_itself` in the
record). `--countdown` (unknown U1 of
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
import json, os, re, shutil, tempfile, threading, time

import int10
from testkit.control_client import Control, RpcError, snapshot, tap, type_text
from dataclasses import dataclass
from testkit import driver as testkit_driver

INPUTS = {'ovmf': 'NATEMU_INPUT_OVMF', 'ovmf-24mhz': 'NATEMU_INPUT_OVMF_24MHZ', 'ovmf-pair': 'NATEMU_INPUT_OVMF',
          'qemu-edk2': 'NATEMU_QEMU_SYSTEM'}
QEMU_PAIR = ('edk2-x86_64-code.fd', 'edk2-i386-vars.fd')       # share/qemu/firmware/60-edk2-x86_64.json's executable and nvram-template
RESTARTING = 'natemu: the guest reset the machine: starting it again (1)'
BOOT_MANAGER = 'Press any key to enter the Boot Manager Menu'
STEP = re.compile(r'Press ESC in (\d+) seconds')
VM_SECONDS = 300                    # the whole run
IDLE_SECONDS = 60                   # neither COM1 nor the debug log grows while the runner waits: the run is stuck
ANSWER_SECONDS = 20                 # a typed command's answer
KEY_SECONDS = 10                    # a key's effect on COM1
# --end: the shell command typed last (None: the runner's quit), the `stopped` reason, natemu's last line and exit status.
ENDS = {'quit': (None, 'cancelled', 'natemu: Cancelled', 2),
        'poweroff': ('reset -s', 'power_off', 'natemu: Power(1)', 0),
        'reset': ('reset -s', 'power_off', 'natemu: Power(1)', 0),         # after the shell's `reset` and the second start
        'reset-exit': ('reset', 'reset', 'natemu: Power(2)', 2)}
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


GIB = 1 << 30
WINDOW64_SIZE = 32 * GIB            # crates/host/src/pci/mod.rs Window64::SIZE
MEM_ABOVE_4G = re.compile(r'(?<!P)MemAbove4G: ([0-9A-Fa-f]+) - ([0-9A-Fa-f]+)')    # not PMemAbove4G (empty: CombineMemPMem)
PCI64 = re.compile(r'AddressWidthInitialization: Pci64Base=0x([0-9A-Fa-f]+) Pci64Size=0x([0-9A-Fa-f]+)')
# A resource map line with a base: the aperture's (`Type =  Mem64; Base = 0x...`) or a BAR's (`Base = 0x...; ...; Owner =
# PCI [bus|dev|fn:offset]; Type = PMem64`).
MEM64_BASE = re.compile(r'Type = +P?Mem64; Base = (0x[0-9A-Fa-f]+)|Base = (0x[0-9A-Fa-f]+);.*Type = +P?Mem64')
# The display by its identity (QEMU's bochs-display 1234:1111, crates/host/src/display/bochs.rs, or the virtio-gpu
# display 1AF4:1050, crates/host/src/display/mod.rs), wherever placement put it: PciBus's discovery line names its slot,
# whose BAR0 (offset 10H) is the framebuffer.
DISPLAY = re.compile(r'Discovered PCI @ \[([0-9A-Fa-f]{2}\|[0-9A-Fa-f]{2}\|[0-9A-Fa-f]{2})\] +\[VID = 0x(?:1234, DID = 0x1111|1[Aa][Ff]4, DID = 0x1050)\]')
BAR_BASE = re.compile(r'Base = (0x[0-9A-Fa-f]+);.*Owner = PCI \[')
MAPPED = re.compile(r'^natemu: mapped (\{.*\})$', re.M)


def ram_bytes(value) -> int:
    """`machine.ram` as bytes: an integer, or a number with K, M, G or T."""
    if isinstance(value, int): return value
    m = re.fullmatch(r'(\d+)\s*([KMGT]?)i?B?', str(value).strip(), re.I)
    if not m: raise ValueError(f'machine.ram {value!r}')
    return int(m.group(1)) << {'': 0, 'K': 10, 'M': 20, 'G': 30, 'T': 40}[m.group(2).upper()]


def window64(ram: int) -> tuple:
    """natemu's 64-bit PCI window for `ram` bytes, [start, end): OVMF's classic rule (MemDetect.c,
    PlatformGetFirstNonAddress) over where natemu's RAM ends (low RAM up to 3 GiB, the rest from 4 GiB)."""
    end = 4 * GIB + max(0, ram - 3 * GIB)
    start = -(-(-(-end // GIB) * GIB) // WINDOW64_SIZE) * WINDOW64_SIZE
    return start, start + WINDOW64_SIZE


def check_window64(debug: str, window: tuple, high_bar: bool, stderr: str) -> list:
    """The firmware's 64-bit window against natemu's `window`, and the display's BAR0 decoding (the module doc)."""
    d, (lo, hi) = [], window
    if not (pci64 := PCI64.findall(debug)): d.append('the debug log has no AddressWidthInitialization Pci64Base line')
    if (other := [p for p in pci64 if (int(p[0], 16), int(p[1], 16)) != (lo, hi - lo)]):
        d.append(f'the firmware computed its 64-bit window at {other[0][0]} size {other[0][1]}, natemu forwards {lo:X} size {hi - lo:X}')
    above = MEM_ABOVE_4G.findall(debug)
    if not above: d.append('the debug log has no root-bridge MemAbove4G line')
    if (other := [a for a in above if (int(a[0], 16), int(a[1], 16)) != (lo, hi - 1)]):
        d.append(f'the firmware\'s 64-bit window is {other[0][0]} - {other[0][1]}, natemu forwards {lo:X} - {hi - 1:X}')
    bases = [(int(m.group(1) or m.group(2), 16), l) for l in debug.splitlines() if (m := MEM64_BASE.search(l))]
    if (out := [l for b, l in bases if not lo <= b < hi]): d.append(f'a 64-bit BAR outside natemu\'s 64-bit window: {out[0][:160]!r}')
    reports = MAPPED.findall(stderr)
    regions = json.loads(reports[-1]).get('regions', []) if reports else []
    # (the live memory window, debug.display.memory_window_mib, decodes there or nowhere: base null)
    if reports and (w := json.loads(reports[-1]).get('window')):
        regions = regions + [dict(w, enabled=int(w['base'] is not None))]
        sized = [int(m.group(1), 16) for b, l in bases if 'Owner = PCI [' in l and b == w['base'] and (m := re.search(r'Length = (0x[0-9A-Fa-f]+);', l))]
        if w['base'] is not None and sized[-1:] != [w['len']]:
            d.append(f'the firmware sized the memory window {[hex(n) for n in sized]}, natemu\'s is {w["len"]:#x}')
    def enabled(base): return any(r.get('enabled') and r.get('base') == base for r in regions)
    # with --high-bar: some function's BAR in the 64-bit window, and natemu decodes it there (a mapped region enabled)
    high = [b for b, l in bases if 'Owner = PCI [' in l]
    if high_bar and not high: d.append('no function\'s BAR in the 64-bit window')
    if high_bar and high and not enabled(high[-1]):
        d.append(f'natemu\'s mapped report {regions!r}: no region enabled at the 64-bit BAR {high[-1]:#x}')
    slots = set(DISPLAY.findall(debug))
    owner = f'Owner = PCI [{next(iter(slots))}:10]' if len(slots) == 1 else None
    if not owner: d.append(f'the debug log does not name one display function (PCI 1234:1111 or 1AF4:1050): {sorted(slots)}')
    display = [int(m.group(1), 16) for l in debug.splitlines() if owner and owner in l and (m := BAR_BASE.search(l))]
    if owner and not display: d.append(f'the resource map does not place the display\'s BAR0 ({owner})')
    if display and not enabled(display[-1]):
        d.append(f'natemu\'s mapped report {regions!r}: no region enabled at the display\'s BAR0 {display[-1]:#x}')
    return d


HELPER = 'natemu: the old video BIOS call is ready'


def check_low_memory(debug: str, serial: str, notes: dict, legacy_video: bool, ports: bool) -> list:
    """What `dmem` and `memmap` showed after each start of the machine, with and without `boot.uefi.legacy_video` (`ports`: int10.differences)."""
    d, slots = [], DISPLAY.findall(debug)
    bar0 = [int(m.group(1), 16) for l in debug.splitlines() if slots and f'Owner = PCI [{slots[0]}:10]' in l and (m := BAR_BASE.search(l))]
    for i, text in enumerate(notes['low_memory'], 1): d += [f'start {i}: {x}' for x in int10.differences(text, legacy_video, bar0[-1] if bar0 else None, ports)]
    starts = len(notes['low_memory'])
    if (n := serial.count(HELPER)) != starts * legacy_video: d.append(f'COM1 shows {HELPER!r} {n} times in {starts} starts')
    if legacy_video and HELPER in serial and serial.index(HELPER) > serial.find(PROMPT): d.append('the helper ran after a boot option')
    return d


def judge(debug: str, serial: str, returncode, last_line: str, error, notes: dict, end: str = 'quit', stderr: str = '',
          window: tuple = window64(3 * GIB), high_bar: bool = False, legacy_video: bool = False,
          ports: bool = False) -> list:
    """Differences from the pass (empty: pass)."""
    d = []
    snap = notes.get('snapshot')
    if not isinstance(snap, dict) or snap['colours'] < 2: d.append(f'the display at the prompt: {snap!r}, expected a picture with text')
    if (com1 := [k for k, how in notes.get('keys', []) if how != 'ps2']): d.append(f'keys the firmware took only from COM1, not the PS/2 keyboard: {com1}')
    for cmd in ('ver', 'time', 'date'):
        if (notes.get(cmd) or {}).get('by') != 'ps2' and PROMPT in serial: d.append(f'`{cmd}` typed on the PS/2 keyboard: {notes.get(cmd)!r}')
    d += check_window64(debug, window, high_bar, stderr)
    if 'low_memory' in notes: d += check_low_memory(debug, serial, notes, legacy_video, ports)
    if BDS not in debug: d.append(f'the debug log never reached BDS (no {BDS} line); its last line: {debug.strip().splitlines()[-1:]}')
    if end == 'reset':
        # The machine started again in the same process: one natemu, two boot managers and two prompts on COM1, the debug
        # log holding both starts, and the second shell answering the keyboard through the new control connection.
        if notes.get('stopped_at_reset') != 'reset': d.append(f"the control connection at the shell's `reset`: stopped {notes.get('stopped_at_reset')!r}, expected 'reset'")
        if stderr.count(RESTARTING) != 1: d.append(f'natemu did not say once that it starts the machine again ({RESTARTING!r})')
        if (n := serial.count(BOOT_MANAGER)) != 2: d.append(f'COM1 shows the boot manager ({BOOT_MANAGER!r}) {n} times, expected 2: once per start')
        if 'prompt_again_s' not in notes: d.append('no shell prompt on COM1 after the restart')
        if (n := debug.count('SecCoreStartupWithStack')) != 2: d.append(f'the debug log holds {n} starts of the firmware (SecCoreStartupWithStack), expected 2 in one file')
        if (notes.get('ver_again') or {}).get('by') != 'ps2': d.append(f'`ver` typed on the PS/2 keyboard after the restart: {notes.get("ver_again")!r}')
    elif stderr.count('starting it again'): d.append('natemu started the machine again, which this end does not expect')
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
    def __init__(self, out: pathlib.Path, sock: pathlib.Path, process, end: str, countdown: bool = False, esc_com1: bool = False, low_memory: bool = False):
        self.out, self.sock, self.process, self.end, self.notes, self.error = out, sock, process, end, {}, None
        self.countdown, self.esc_com1, self.low_memory = countdown, esc_com1, low_memory
        if low_memory: self.notes['low_memory'] = []
        self.since = 0              # COM1's bytes before this belong to an earlier start of the machine

    def serial(self) -> str:
        p = self.out / 'serial.log'
        return plain(p.read_bytes()[self.since:]) if p.exists() else ''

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

    def typed(self, vm, text: str, answer: str, lines: int = 8):
        """Types `text` and Enter on the PS/2 keyboard (on COM1 if the shell shows no answer): the lines COM1 then
        shows when they have an `answer` line and a new prompt, else None."""
        for how in ('ps2', 'com1'):
            before = self.serial()
            if how == 'ps2': type_text(vm, text + '\n')
            else: self.com1(text.encode() + b'\r')
            got = lambda: self.serial()[len(before):]
            try:
                self.until(lambda: re.search(answer, got()) and got().rstrip().endswith(PROMPT.rstrip()), ANSWER_SECONDS, f'the answer to {text!r}')
                return {'by': how, 'lines': [l for l in got().splitlines() if l.strip()][:lines]}
            except RuntimeError as e:
                if 'exited' in str(e) or 'asserted' in str(e): raise
                self.com1(b'\r')                # ends whatever part of the line arrived
                self.settle()
        return None

    def look(self, vm):
        """Low memory as the shell shows it after this start of the machine (int10.py)."""
        if self.low_memory:
            shown = [self.typed(vm, command, answer, 1000) or {'lines': []} for command, answer in int10.COMMANDS.items()]
            self.notes['low_memory'].append('\n'.join(l for s in shown for l in s['lines']))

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
        return p.read_bytes()[self.since:].decode(errors='replace') if p.exists() else ''

    def to_shell(self, vm, started: float, first: bool = True):
        """From the firmware's start to the shell prompt, with the keyboard."""
        # With nothing to boot, the boot manager says so and waits for a key, then starts BootManagerMenuApp, a box
        # of the boot options left: the shell is one of them (OVMF registers it as LOAD_OPTION_CATEGORY_APP, which
        # automatic boot skips).
        # (A build that has the shell among its boot options, as QEMU's has, starts it by itself: no menu then.)
        shell = lambda: 'Press ESC in' in self.serial() or PROMPT in self.serial()
        self.until(lambda: BOOT_MANAGER in self.serial() or shell(), VM_SECONDS, 'the boot manager or the shell on COM1')
        self.notes['boot_manager_s' if first else 'boot_manager_again_s'] = round(time.monotonic() - started, 1)
        if shell(): self.notes['shell_by_itself'] = True
        else:
            entries = lambda: [e.strip() for e in HIGHLIGHT.findall(self.raw()) if e.strip().startswith(('EFI ', 'UEFI '))]
            self.key(vm, 'Enter', b'\r', 'any key', lambda: MENU in self.serial() and entries())
            for _ in range(8):
                drawn = entries()
                if drawn[-1] == SHELL: break
                self.key(vm, 'ArrowDown', b'\x1b[B', 'down', lambda: len(entries()) > len(drawn))
            else:
                raise RuntimeError(f'{SHELL!r} never selected; the box selected {entries()[-4:]}')
            self.key(vm, 'Enter', b'\r', 'boot the shell', shell)
        # The shell waits five seconds for a key before startup.nsh; Escape skips the wait.
        if self.countdown and first: self.count()
        elif PROMPT not in self.serial(): self.key(vm, 'Escape', b'\x1b', 'skip startup.nsh', lambda: PROMPT in self.serial())
        self.until(lambda: PROMPT in self.serial(), VM_SECONDS, 'the shell prompt on COM1')
        self.notes['prompt_s' if first else 'prompt_again_s'] = round(time.monotonic() - started, 1)

    def restart(self, vm):
        """The shell's `reset` where natemu starts the machine again (`--end reset`): the old connection's `stopped`, natemu's
        word on standard error (written after the first run's control socket is gone), then a connection to the second
        run's socket at the same path."""
        type_text(vm, 'reset\n')
        self.notes['stopped_at_reset'] = vm.wait_stopped(timeout=KEY_SECONDS)
        vm.close()
        said = lambda: RESTARTING in (self.out / 'stderr.log').read_text(errors='replace')
        self.until(said, 30, 'natemu saying it starts the machine again')
        self.since = (self.out / 'serial.log').stat().st_size      # the first start is over; the second has yet to write
        return Control.connect(self.sock, timeout=60, alive=lambda: self.process.poll() is None)

    def drive(self):
        vm = Control.connect(self.sock, timeout=60, alive=lambda: self.process.poll() is None)
        started = time.monotonic()
        try:
            self.to_shell(vm, started)
            try:
                img = snapshot(vm, self.out / 'shell.png', timeout=30)
                self.notes['snapshot'] = {'width': img.width, 'height': img.height, 'colours': img.colours()}
            except (RpcError, TimeoutError, AssertionError) as e:
                self.notes['snapshot'] = f'{type(e).__name__}: {e}'
            self.notes['ver'] = self.typed(vm, 'ver', r'UEFI v\d')
            self.notes['time'] = self.typed(vm, 'time', r'\d\d:\d\d:\d\d')
            self.notes['date'] = self.typed(vm, 'date', r'\d\d/\d\d/\d{4}')
            self.look(vm)
            if self.end == 'reset':
                vm = self.restart(vm)
                self.to_shell(vm, started, first=False)
                self.notes['ver_again'] = self.typed(vm, 'ver', r'UEFI v\d')
                self.look(vm)
            # The end (plan P7): the shell's own power-off or reset, typed on the PS/2 keyboard, or the runner's quit.
            if (command := ENDS[self.end][0]):
                type_text(vm, command + '\n')
                self.notes['stopped'] = vm.wait_stopped(timeout=KEY_SECONDS)
        finally:
            self.since = 0
            if self.process.poll() is None:                 # also after a failure: end the VM now
                try:
                    vm.call('quit', timeout=KEY_SECONDS)
                    self.notes.setdefault('stopped', vm.wait_stopped())
                except (ConnectionError, OSError, TimeoutError): pass      # it ended meanwhile
            vm.close()


def firmware(image: str) -> dict:
    """The launch keys for the firmware `image`: the one file, or code and variables."""
    var = INPUTS[image]
    d = os.environ.get(var)
    if not d: raise SystemExit(f'{var} is not set: the framework builds OVMF (tests/boot/built_inputs.py) and gives the pinned QEMU')
    if image == 'qemu-edk2':
        share = pathlib.Path(d).parent.parent / 'share' / 'qemu'          # <prefix>/bin/qemu-system-x86_64
        code, nvram = (share / f for f in QEMU_PAIR)
        return {'boot.uefi.code': str(code), 'boot.uefi.vars': str(nvram)}
    if image == 'ovmf-pair': return {'boot.uefi.code': str(pathlib.Path(d) / 'OVMF_CODE.fd'), 'boot.uefi.vars': str(pathlib.Path(d) / 'OVMF_VARS.fd')}
    return {'boot.uefi.image': str(pathlib.Path(d) / 'OVMF.fd')}


class FwShell(testkit_driver.Driver):
    @dataclass
    class Params:
        end: str = 'quit'                       # how the run ends (see the module doc)
        image: str = 'ovmf-24mhz'               # the firmware (see the module doc)
        countdown: bool = False                 # time the shell's start-up countdown instead of pressing Escape
        countdown_esc_com1: bool = False        # send a lone ESC on COM1 at the first countdown line: the countdown ends when the terminal driver, after its 2 s timer event (TerminalConIn.c:1293), delivers it
        countdown_bounds: str | None = None     # LO,HI seconds the countdown must take (with countdown)
        high_bar: bool = False                  # some function's BAR is in the 64-bit window (debug.io.mapped_testdev, or the display's memory window)
        low_memory: bool = False                # look at what the legacy video helper leaves, or does not (see the module doc)

    def groups(self, ctx, case):
        yield testkit_driver.Group('fw-shell')

    def run(self, ctx, case, group):
        a = case.params
        if a.image != 'qemu-edk2':      # the pinned QEMU's own pair: the framework names the QEMU for a case that uses it
            os.environ[INPUTS[a.image]] = str(ctx.need('ovmf' if a.image == 'ovmf-pair' else a.image))
        machine = ctx.natemu(case.launch)
        out, lf = machine.workdir.resolve(), machine.launch
        lf.set('engine.fexc', str(ctx.need('fexc'))).set('engine.runtime', str(testkit_driver.build('natemu')[1]))
        lf.set('debug.io.debugcon', str(out / 'debug.log'))
        for k, v in firmware(a.image).items(): lf.set(k, v)
        window = window64(ram_bytes(lf.get('machine.ram', '3G')))
        folder = pathlib.Path(tempfile.mkdtemp(prefix='nm-', dir='/tmp'))      # a short path: a socket's is at most 104 bytes
        sock = folder / 'c.sock'
        lf.set('control.socket', str(sock))
        started = time.monotonic()
        try:
            with machine as vm:
                process = vm.proc
                driver = Driver(out, sock, process, a.end, a.countdown, a.countdown_esc_com1, a.low_memory)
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
                            vm.stop()
                            break
                        time.sleep(0.1)
                except BaseException:
                    vm.stop()
                    raise
                thread.join(30)
        finally:
            shutil.rmtree(folder, ignore_errors=True)
        debug, serial = driver.debug(), driver.serial()
        stderr = (out / 'stderr.log').read_text(errors='replace')
        last = (stderr.strip().splitlines() or [''])[-1]
        diffs = judge(debug, serial, process.returncode, last, driver.error, driver.notes, a.end, stderr, window, a.high_bar,
                      lf.get('boot.uefi.legacy_video', False), lf.get('display.device') == 'virtio-gpu')
        if (a.image == 'qemu-edk2') != bool(driver.notes.get('shell_by_itself')) and PROMPT in serial:
            diffs.append(f"the shell started by itself: {driver.notes.get('shell_by_itself')!r}; expected only of QEMU's build")
        notes = dict(driver.notes, image=a.image, seconds=round(time.monotonic() - started, 1), debug_lines=len(debug.splitlines()),
                     pci=[l for l in debug.splitlines() if re.search(r'PciBus: Resource Map|Base = 0x|PciHostBridge|Pci(Mem|Io)', l)][:80],
                     errors=[l for l in debug.splitlines() if re.search(r'ASSERT|ERROR|[Ee]rror|Unsupported|Device Error|fail', l)][:80])
        (out / 'fw-shell.json').write_text(json.dumps(notes, indent=1) + '\n')
        for k, v in notes.items():
            if k not in ('pci', 'errors', 'low_memory'): print(f'{k}: {v}', flush=True)
        print('debug log tail:\n  ' + '\n  '.join(debug.splitlines()[-25:]), flush=True)
        print('COM1 tail:\n  ' + '\n  '.join(serial.splitlines()[-15:]), flush=True)
        if diffs: print('natemu stderr tail:\n  ' + '\n  '.join(stderr.splitlines()[-25:]), flush=True)
        ctx.check(testkit_driver.Check(group.name, 'fail' if diffs else 'match', diffs))
