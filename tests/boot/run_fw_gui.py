#!/usr/bin/env python3
"""What a user sees of a distribution's graphical installer on natemu's display (OVMF plan stage 5; cases `fw-installer-gui-*`).

    tests/boot/run_fw_gui.py --installer debian|fedora --natemu NATEMU --runtime RUNTIME --fexc FEXC --out DIR
                             [--ram SIZE] [--timeout S] [--no-display] [--expect-size WxH]

One VM through natemu's UEFI boot (`[boot.uefi]`, the framework's `ovmf-24mhz` input): the installer's ISO as a read-only virtio
disk (the Debian 13.7.0 netinst, the Fedora 45 Server DVD), natemu's Bochs display, the PS/2 keyboard, COM1 into DIR/serial.log,
the control socket (docs/guide/control-api.md). Every key goes in through the control API's `send_input` (the PS/2 keyboard), none on COM1.

The runner waits for GRUB's menu (read on COM1: OVMF's console is both the display and the serial line), takes a snapshot of it
(DIR/grub.png, the firmware's picture) and the display's mode, and boots the installer's DEFAULT graphical entry ("Graphical install" is
the menu's first entry, "Install Fedora 45" its first, above the default "Test this media": Up). The one change to the entry is the one
the text cases make: GRUB's editor (`e`), the `linux` line, ` console=ttyS0,115200n8 console=tty0 loglevel=7` appended, so the kernel's log
is on COM1 too. Nothing else is typed. Then a snapshot every POLL_S seconds, with each picture's size, count of distinct colours and a
digest (DIR/timeline.json), until the picture is the installer's first screen (below) and has not changed for STABLE_S seconds; then one
key (ArrowDown, which moves the language list's selection) and a last snapshot (DIR/installer.png, DIR/after-key.png).

Pass (what can be judged without reading the picture's text):
- the kernel started with the edited command line (its first line and `Command line:` are on COM1) and its log shows a display driver
  taking over the firmware's framebuffer: the firmware's own (`efifb` on Debian, `simpledrm` on Fedora) and then `bochs-drm`, the driver
  of natemu's display device, with a frame buffer device (the lines found are recorded);
- the first screen: more than MIN_COLOURS distinct colours (a console or GRUB's menu has a handful; text drawn with anti-aliasing and
  the installer's artwork have hundreds), at least 640 x 480, not the firmware's picture (the size differs or at least 50 % of the
  pixels differ from grub.png), and unchanged (under 1 % of pixels) for STABLE_S seconds, i.e. the installer waits there for its
  first answer: Debian's language list, Anaconda's welcome screen;
- the installer reads the keyboard: after ArrowDown the picture changes (1 % to 50 % of the pixels differ from the stable one);
- the display's mode (query_status and the `display_changed` notifications) is recorded; `--expect-size WxH` additionally requires it.
`--no-display` starts without `[display]`: the run must fail at once (the VM has no display); `--expect-size` and a short `--timeout` are the
other demonstrations that the verdict can fail (tests/boot/test_fw_gui.py has every check of the judgement failing on its own).
Writes DIR/results.json, gui.json (every number above), timeline.json, serial.log, debug.log, grub.png, installer.png, after-key.png."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, hashlib, json, os, re, shutil, subprocess, tempfile, time

from control_client import Control, RpcError, tap, key
from io_common import stop_group

# per installer: the ISO's input variable and file, the Up presses from GRUB's default entry to the graphical installer's (Debian's first
# entry is the default; Fedora's default is the second, "Test this media") and the Downs from the editor's first line to `linux`
ISOS = {'debian': ('NATEMU_INPUT_DEBIAN_NETINST', 'netinst.iso', 0, 3),
        'fedora': ('NATEMU_INPUT_FEDORA_SERVER', 'server-dvd.iso', 1, 2)}
ANSI = re.compile(r'\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][A-B0-2]|\x1b[=>78cM]')
KERNEL_RE = r'Linux version \d'
APPEND = ' console=ttyS0,115200n8 console=tty0 loglevel=7'      # the LAST console is /dev/console: debian-installer starts its graphical frontend only on the framebuffer console
# Fedora's Anaconda chooses its text interface when the kernel has a serial console (its log: "setting display mode to TUI"): the entry gets
# `inst.graphical` too, the one other change to the stock entry
EXTRA = {'debian': '', 'fedora': ' inst.graphical'}
POLL_S = 10                 # seconds between snapshots
STABLE_S = 30               # the first screen must stand this long unchanged
MIN_COLOURS = 100           # distinct colours of an installer's screen; GRUB's menu and a text console have under 20
MIN_SIZE = (640, 480)
SAME = 0.01                 # fraction of differing pixels still "unchanged" (a clock, a caret)
FIRMWARE_DIFF = 0.5         # the installer's picture differs from GRUB's in at least this fraction of pixels
KEY_DIFF = (0.0005, 0.5)    # what ArrowDown changes on the first screen: a highlighted row moves, not the whole picture
# What Linux says about the display: a driver bound to the firmware's framebuffer, or its own, and the console's mode.
DRIVER_RE = re.compile(r'^.*(?:bochs-drm|bochs_drm|\bbochs\b|simpledrm|simple-framebuffer|efifb|\[drm\] Initialized|fb0:|Console: switching to colour frame buffer).*$', re.M | re.I)


class Pic:
    """A snapshot's PNG, decoded."""
    def __init__(self, data: bytes):
        import png                  # pypng (testkit/requirements.lock)
        self.w, self.h, rows, _ = png.Reader(bytes=data).asRGB8()
        self.rows = [bytes(r) for r in rows]
        self.colours = len({r[i:i + 3] for r in self.rows for i in range(0, len(r), 3)})
        self.digest = hashlib.sha1(b''.join(self.rows)).hexdigest()[:12]

    def diff(self, other: 'Pic') -> float:
        """The fraction of pixels that differ (1.0 for another size)."""
        if (self.w, self.h) != (other.w, other.h): return 1.0
        n = 0
        for a, b in zip(self.rows, other.rows):
            if a != b: n += sum(1 for i in range(0, len(a), 3) if a[i:i + 3] != b[i:i + 3])
        return n / (self.w * self.h)


def plain(raw: bytes) -> str:
    return ANSI.sub('', raw.decode(errors='replace').replace('\r', ''))


def judge(n: dict, serial: str, expect_size: str = None) -> list:
    """Differences from the pass (empty: pass) from the run's notes `n` (gui.json) and COM1's text."""
    d = []
    if n.get('no_display'): return ['the VM has no display (query_status has no devices.display): nothing to look at']
    if not re.search(KERNEL_RE, serial): d.append(f'no kernel line on COM1 ({KERNEL_RE!r})')
    elif not re.search(r'Command line:[^\n]*console=ttyS0[^\n]*console=tty0[^\n]*loglevel=7', serial): d.append("the kernel's command line lacks the appended console (the GRUB editor's edit)")
    if n.get('editor') is not None and n['editor'] < 0.01: d.append(f"GRUB's editor did not show after `e` (the picture changed in {n['editor']:.1%})")
    found = [m.group(0).strip()[:200] for m in DRIVER_RE.finditer(serial)]
    if not found: d.append("the kernel log names no display driver (bochs-drm, simpledrm, efifb) taking over the firmware's framebuffer")
    else:
        if not any(re.search(r'bochs-drm.*fb\d+:.*frame buffer device', l) for l in found): d.append(f"bochs-drm, the driver of natemu's display, did not bind and register a frame buffer device; the driver lines: {found[:4]}")
        if not any(re.search(r'efifb|simpledrm|simple-framebuffer|EFI VGA', l) for l in found): d.append(f"the firmware's framebuffer (efifb, simpledrm) was not taken over from the firmware: {found[:4]}")
    t = n.get('first_screen')
    if not t: d.append(f"no first screen: no stable picture of more than {MIN_COLOURS} colours; the last pictures: {n.get('timeline', [])[-3:]}")
    else:
        if t['colours'] <= MIN_COLOURS: d.append(f"the stable picture has {t['colours']} colours, expected more than {MIN_COLOURS}")
        if (t['w'], t['h']) < MIN_SIZE: d.append(f"the picture is {t['w']}x{t['h']}, expected at least {MIN_SIZE[0]}x{MIN_SIZE[1]}")
        if t['diff_from_grub'] < FIRMWARE_DIFF: d.append(f"the picture differs from the firmware's (GRUB's) in {t['diff_from_grub']:.1%} of its pixels, expected {FIRMWARE_DIFF:.0%}")
        if t['stable_s'] < STABLE_S: d.append(f"the picture stood still for {t['stable_s']} s, expected {STABLE_S}")
        k = n.get('key_diff')
        if k is None or not KEY_DIFF[0] <= k <= KEY_DIFF[1]: d.append(f'ArrowDown changed {k!r} of the picture, expected {KEY_DIFF[0]:.2%} to {KEY_DIFF[1]:.0%} (the installer reads the PS/2 keyboard)')
        if expect_size and f"{t['w']}x{t['h']}" != expect_size: d.append(f"the display's mode is {t['w']}x{t['h']}, expected {expect_size}")
    if n.get('error'): d.append(f"driver: {n['error']}")
    return d


class Run:
    def __init__(self, a, out: pathlib.Path):
        self.a, self.out, self.n, self.t0 = a, out, {'timeline': []}, time.monotonic()
        self.process = self.vm = None

    def serial(self) -> str:
        p = self.out / 'serial.log'
        return plain(p.read_bytes()) if p.exists() else ''

    def until(self, pattern: str, seconds: float, what: str, since: int = 0):
        end = time.monotonic() + seconds
        while not re.search(pattern, self.serial()[since:]):
            if self.process.poll() is not None: raise RuntimeError(f'natemu exited while waiting for {what}')
            if time.monotonic() > end: raise RuntimeError(f'no {what} within {seconds:.0f} s')
            time.sleep(0.3)

    def keys(self, codes, pause: float = 0.4):
        for c in codes:
            self.vm.send_input(c if isinstance(c, list) else tap(c))
            time.sleep(pause)

    def type(self, text: str):
        from control_client import type_text
        type_text(self.vm, text, pause=0.15)

    def snap(self, name: str = None) -> 'Pic':
        _, _, data = self.vm.snapshot(timeout=60)
        if name: (self.out / name).write_bytes(data)
        pic = Pic(data); pic.data = data
        return pic

    def mode(self):
        return (self.vm.call('query_status', timeout=30).get('devices') or {}).get('display', 'absent')

    def drive(self):
        a, out, n = self.a, self.out, self.n
        self.vm = Control.connect(self.sock, timeout=60, alive=lambda: self.process.poll() is None)
        if self.mode() == 'absent' and a.no_display: n['no_display'] = True; return
        # the firmware's picture: GRUB's menu. With a display GRUB draws it (Debian's menu is graphical: nothing of it reaches COM1), so
        # it is found as OVMF's boot manager starting the disk (COM1) and then a picture that stands still.
        self.until(r'BdsDxe: starting Boot', a.grub_timeout, 'the boot manager starting the disk on COM1')
        grub, same = None, 0
        while same < 3:
            time.sleep(3)
            if self.process.poll() is not None: raise RuntimeError("natemu exited while GRUB's menu was awaited")
            try: pic = self.snap()
            except RpcError: grub, same = None, 0; continue
            same = same + 1 if grub and pic.diff(grub) < SAME else 0
            grub = pic
            if time.monotonic() - self.t0 > a.grub_timeout: raise RuntimeError("no picture that stands still (GRUB's menu) within the time")
        (self.out / 'grub.png').write_bytes(grub.data)
        n['grub_s'] = round(time.monotonic() - self.t0, 1)
        n['grub'] = {'w': grub.w, 'h': grub.h, 'colours': grub.colours, 'mode': self.mode()}
        # the default graphical entry, its linux line edited for COM1 (a user at GRUB's editor)
        ups, downs = ISOS[a.installer][2:]
        self.keys(['ArrowUp'] * ups)
        self.keys(['KeyE'], 2)
        n['editor'] = self.snap('grub-editor.png').diff(grub)
        self.keys(['ArrowDown'] * downs)
        self.keys(['End'], 0.5)
        self.type(APPEND + EXTRA[a.installer])
        time.sleep(1)
        self.snap('grub-edited.png')
        n['entry_edited'] = True
        mark = len(self.serial())
        self.keys([[key('ControlLeft', True), *tap('KeyX'), key('ControlLeft', False)]], 0.5)
        self.until(KERNEL_RE, 300, "the kernel's first line on COM1 (the edit did not boot the entry?)", since=mark)
        n['kernel_s'] = round(time.monotonic() - self.t0, 1)
        # the installer's first screen: a stable picture with many colours, not the firmware's
        end, still, last, first, saved = time.monotonic() + a.timeout, None, None, None, 0
        while time.monotonic() < end:
            time.sleep(POLL_S)
            if self.process.poll() is not None: raise RuntimeError('natemu exited while the installer started')
            try: pic = self.snap()
            except RpcError as e:
                n['timeline'].append({'s': round(time.monotonic() - self.t0), 'error': str(e)}); continue
            if saved < 12 and (last is None or pic.digest != last.digest):       # each new picture, to a dozen
                (self.out / f'poll-{saved:02d}.png').write_bytes(pic.data); saved += 1
            d = pic.diff(last) if last else 1.0
            n['timeline'].append({'s': round(time.monotonic() - self.t0), 'w': pic.w, 'h': pic.h, 'colours': pic.colours, 'digest': pic.digest, 'diff': round(d, 4)})
            if d > SAME or pic.colours <= MIN_COLOURS: still = None
            elif still is None: still = time.monotonic() - POLL_S
            last = pic
            if still is not None and time.monotonic() - still >= STABLE_S:
                n['first_screen'] = {'w': pic.w, 'h': pic.h, 'colours': pic.colours, 'digest': pic.digest, 'stable_s': round(time.monotonic() - still),
                                     'diff_from_grub': round(pic.diff(grub), 4), 's': round(time.monotonic() - self.t0)}
                break
        if 'first_screen' in n:
            (self.out / 'installer.png').write_bytes(last.data)
            self.keys(['ArrowDown'], 0)
            time.sleep(4)
            after = self.snap('after-key.png')
            n['key_diff'] = round(after.diff(last), 4)
        n['mode_end'] = self.mode()
        n['display_changed'] = self.vm.display_changes()[-12:]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--installer', choices=sorted(ISOS), required=True)
    ap.add_argument('--natemu', type=pathlib.Path); ap.add_argument('--runtime', type=pathlib.Path); ap.add_argument('--fexc', type=pathlib.Path)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--ram', default=None, help='default 3G (Debian), 4G (Fedora)')
    ap.add_argument('--vcpus', type=int, default=2)
    ap.add_argument('--timeout', type=int, default=1500, help="seconds from the kernel's first line to the installer's first screen")
    ap.add_argument('--grub-timeout', type=int, default=420, help="seconds to GRUB's menu")
    ap.add_argument('--no-display', action='store_true', help='no [display]: the run must fail at once')
    ap.add_argument('--expect-size', help='WxH the display must have at the first screen')
    a = ap.parse_args()
    out = a.out; out.mkdir(parents=True, exist_ok=True)
    if not (a.natemu and a.runtime and a.fexc): raise SystemExit('--natemu, --runtime and --fexc are needed')
    ovmf_dir = os.environ.get('NATEMU_INPUT_OVMF_24MHZ'); var, fname = ISOS[a.installer][:2]
    if not ovmf_dir or not os.environ.get(var): raise SystemExit(f'NATEMU_INPUT_OVMF_24MHZ and {var} are set by the framework')
    iso = pathlib.Path(os.environ[var]) / fname
    ram = a.ram or ('4G' if a.installer == 'fedora' else '3G')
    folder = pathlib.Path(tempfile.mkdtemp(prefix='nm-', dir='/tmp'))      # a short path: a socket's is at most 103 bytes
    cfg = [f'[machine]\nram = "{ram}"\nvcpus = {a.vcpus}\ntransport = {{ disk = "pci" }}\n',
           f'[serial]\noutput = "{out / "serial.log"}"\nstdin = false\n',
           f'[engine]\nfexc = "{a.fexc.resolve()}"\nruntime = "{a.runtime.resolve()}"\n',
           f'[boot.uefi]\nimage = "{pathlib.Path(ovmf_dir) / "OVMF.fd"}"\n',
           f'[control]\nsocket = "{folder / "c.sock"}"\n',
           f'[debug]\ndebugcon = "{out / "debug.log"}"\n',
           f'[[disk]]\nid = "iso"\npath = "{iso}"\nreadonly = true\n']
    if not a.no_display: cfg.append('[display]\ndevice = "bochs"\n')
    (out / 'natemu.toml').write_text('\n'.join(cfg))
    command = [str(a.natemu.resolve()), '--config', str(out / 'natemu.toml')]
    (out / 'command.json').write_text(json.dumps(command) + '\n')
    env = {k: v for k, v in os.environ.items() if k != 'NATEMU_COMPILE_CACHE'}
    r = Run(a, out); r.sock = folder / 'c.sock'
    try:
        with (out / 'stdout.log').open('wb') as so, (out / 'stderr.log').open('wb') as se:
            r.process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=so, stderr=se, env=env, start_new_session=True)
            try: r.drive()
            except Exception as e: r.n['error'] = f'{type(e).__name__}: {e}'
            finally:
                if r.process.poll() is None:
                    try: r.vm.call('quit', timeout=10); r.vm.wait_stopped(timeout=30)
                    except Exception: pass
                    if r.process.poll() is None: stop_group(r.process)
    finally:
        shutil.rmtree(folder, ignore_errors=True)
    serial = r.serial()
    (out / 'gui.json').write_text(json.dumps(r.n, indent=1) + '\n')
    (out / 'timeline.json').write_text(json.dumps(r.n['timeline'], indent=1) + '\n')
    diffs = judge(r.n, serial, a.expect_size)
    found = [m.group(0).strip()[:160] for m in DRIVER_RE.finditer(serial)]
    print(f"seconds: grub {r.n.get('grub_s')}, kernel {r.n.get('kernel_s')}; grub {r.n.get('grub')}; first screen {r.n.get('first_screen')}; key_diff {r.n.get('key_diff')}", flush=True)
    print('display driver lines:\n  ' + '\n  '.join(found[:20]), flush=True)
    print('display_changed: ' + json.dumps(r.n.get('display_changed')), flush=True)
    print('COM1 tail:\n  ' + '\n  '.join(serial.strip().splitlines()[-12:]), flush=True)
    name = f'fw-installer-gui-{a.installer}-natemu'
    print(f"{name}: " + ('pass' if not diffs else 'FAIL ' + '; '.join(diffs)), flush=True)
    (out / 'results.json').write_text(json.dumps({'results': [{'name': name, 'outcome': 'fail' if diffs else 'match', 'diffs': diffs}]}, indent=1) + '\n')
    return 1 if diffs else 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
