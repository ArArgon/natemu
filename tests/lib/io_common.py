"""Test logic shared by the run_io_*, run_fio_*, run_virtio_* and run_serial_stress runners (the processes they start and
the clones they make go through testkit: testkit.launch.stop_group, testkit.cache.clone, testkit.inputs.writable_clone)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys

from raw_root import STATE_ROOT
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
# The startup lines natemu prints (`natemu: <topic>: ...`); crates/host/src/probe.rs `TOPICS` is this list (a unit test checks it).
# Stops, errors and warnings (`natemu: disk lock: ...`, `natemu: pci: ...`) are not startup lines.
STARTUP_TOPICS = ('cpu', 'fp', 'acceleration', 'meltdown', 'code cache', 'translation')
STARTUP_LINE = re.compile(r'^natemu: (?:%s): ' % '|'.join(STARTUP_TOPICS))
MAPPED_LINE = re.compile(r'^natemu: mapped (\{.*\})$', re.M)     # its report of the memory it mapped
VM_LOCK = STATE_ROOT / '.vm.lock'   # default --lock: one VM-running agent at a time (flock on this file)


def digest(path):
    h = hashlib.sha256()
    with open(path, 'rb') as f:
        for block in iter(lambda: f.read(1 << 20), b''): h.update(block)
    return h.hexdigest()


def write_json(path, value):
    pathlib.Path(path).write_text(json.dumps(value, indent=2) + '\n')


# --- PCI transport (--transport pci) ---------------------------------------------------------------------------------
# Guest probe (shell; @P@ is the runner's line prefix) and its judge. Slots are fixed by the machine description.
PCI_FUNCTIONS = {'block': ('0000:00:01.0', '0x1af4', '0x1042', '0x010000'), 'net': ('0000:00:02.0', '0x1af4', '0x1041', '0x020000'),
                 'rng': ('0000:00:03.0', '0x1af4', '0x1044', '0x00ff00')}
# Real 6.12 kernel strings: reassignment is `pci 0000:00:01.0: BAR 0 [mem 0x...-0x...]: assigned` (Linux should keep the BARs we
# programmed, so it is a failure), a claim failure `...: can't claim; no compatible bridge window`. The MMCONFIG complaint
# ("fail to add MMCONFIG ... can't access extended configuration space": no ECAM by design) must not match.
PCI_BAD_DMESG = (r'No config space access function found', r'Cannot find an available gap', r'BAR \d+ \[[^\]]*\]: assigned',
                 r"can't claim", r"can't assign", r'failed to assign')
PCI_PROBE = r'''pci_probe() {
  echo "@P@-PCI-BEGIN"
  for d in /sys/bus/pci/devices/*; do echo "@P@-PCI-DEV ${d##*/} $(cat $d/vendor) $(cat $d/device) $(cat $d/class)"; done
  grep virtio /proc/interrupts | sed 's/^/@P@-PCI-IRQ /'
  dmesg | grep -iE 'pci|virtio|msi|gap|claim|assign|config space' | sed 's/^/@P@-PCI-DMESG /'
  echo "@P@-PCI-END"
}
'''


def patch(text, edits):
    """TEXT with each (old, new) applied once; the PCI variants of the guest scripts are made this way so the default text stays as it was."""
    for old, new in edits:
        if text.count(old) != 1: raise ValueError(f'patch: {text.count(old)} matches of {old!r}')   # not an assert: -O must not skip it
        text = text.replace(old, new)
    return text


def pci_errors(text, prefix, cpus, used):
    """Errors for a PCI-mode serial TEXT: the host bridge and every function of USED (keys of PCI_FUNCTIONS) present, each with
    a nonzero PCI-MSIX count on a virtio queue vector, and no enumeration/BAR trouble in the probed dmesg."""
    import re
    probes = re.findall(rf'^{prefix}-PCI-BEGIN$(.*?)^{prefix}-PCI-END$', text, re.M | re.S)
    if len(probes) != 1: return [f'{len(probes)} PCI probe blocks (want 1)']
    probe, errors = probes[0], []
    devs = re.findall(rf'^{prefix}-PCI-DEV (\S+) (\S+) (\S+) (\S+)$', probe, re.M)
    want = [('0000:00:00.0', '0x8086', '0x1237', '0x060000')] + [PCI_FUNCTIONS[u] for u in used]
    if sorted(devs) != sorted(want): errors.append(f'PCI functions {devs}, wanted {want}')
    irq = re.findall(rf'^{prefix}-PCI-IRQ\s+\d+:\s+((?:\d+\s+){{{cpus}}})\s*PCI-MSIX-(\S+)\s+\d+-edge\s+virtio\d+-(\S+)$', probe, re.M)
    for u in used:
        queues = [sum(map(int, c.split())) for c, slot, name in irq if slot == PCI_FUNCTIONS[u][0] and not name.startswith('config')]
        if not queues or max(queues) == 0: errors.append(f'no nonzero PCI-MSIX queue count for {u}: {queues}')
    for bad in PCI_BAD_DMESG:
        if re.search(rf'^{prefix}-PCI-DMESG .*{bad}', probe, re.M): errors.append('dmesg: ' + bad)
    return errors


def pci_self_test():
    """pci_errors against the kernel's real line formats: the benign lines pass, each complaint fails (no VM)."""
    probe = lambda *extra: ('X-PCI-BEGIN\nX-PCI-DEV 0000:00:00.0 0x8086 0x1237 0x060000\nX-PCI-DEV 0000:00:01.0 0x1af4 0x1042 0x010000\n'
        'X-PCI-IRQ  28:          0        161  PCI-MSIX-0000:00:01.0   1-edge      virtio0-req.0\n'
        'X-PCI-DMESG [    0.9] pci 0000:00:01.0: BAR 0 [mem 0xe0010000-0xe0017fff]\n'
        'X-PCI-DMESG [    0.9] PCI: MMCONFIG for domain 0000 [bus 00-ff] at [mem 0xb0000000-0xbfffffff] (base 0xb0000000)\n'
        "X-PCI-DMESG [    0.9] PCI: not using MMCONFIG\nX-PCI-DMESG [    0.9] PCI: fail to add MMCONFIG information, can't access extended configuration space under this bridge\n"
        + ''.join('X-PCI-DMESG [    1.0] ' + e + '\n' for e in extra) + 'X-PCI-END\n')
    assert pci_errors(probe(), 'X', 2, ('block',)) == [], pci_errors(probe(), 'X', 2, ('block',))
    for bad in ('pci 0000:00:01.0: BAR 0 [mem 0xe0010000-0xe0017fff]: assigned',
                "pci 0000:00:01.0: BAR 0 [mem 0xe0010000-0xe0017fff]: can't claim; no compatible bridge window",
                "pci 0000:00:01.0: BAR 0: can't assign [mem size 0x00008000]", 'pci 0000:00:01.0: BAR 0: failed to assign [mem size 0x00008000]',
                'PCI: Cannot find an available gap in the 32-bit address range', 'PCI: No config space access function found'):
        assert pci_errors(probe(bad), 'X', 2, ('block',)), bad
    assert pci_errors(probe().replace('161', '0'), 'X', 2, ('block',)) and pci_errors(probe().replace('0x1042', '0x1041'), 'X', 2, ('block',))
    assert pci_errors(probe().replace('X-PCI-END\n', ''), 'X', 2, ('block',))


# --- qcow2 images (--image-format qcow2) -----------------------------------------------------------------------------
# The runners' own checks (e2fsck, debugfs, digests) read raw files, so a qcow2 run converts the image back to a temporary
# raw file (qemu-img writes it sparse), checks that, and deletes it at once. The qcow2 input is prepared ONCE per inputs
# directory from the raw one with preallocation=metadata: a plain convert would leave free space unallocated, and the run
# would measure cluster allocation instead of the steady state. Nothing here touches raw runs.
# --image-format overlay: a new, empty qcow2 overlay per run over the raw input (`qemu-img create -b BASE -F raw`, in the
# run folder, deleted with the run's disk), launched with `--set disk.disk0.backing=BASE` (natemu refuses an overlay whose
# base the launch does not name); the base's hash must be unchanged afterwards.
IMAGE_FORMATS = ('raw', 'qcow2', 'overlay')


def qemu_img():
    """The qemu-img binary (NATEMU_QEMU_IMG: one to use instead, testkit's pinned build), or None when it is not installed."""
    import shutil
    if os.environ.get('NATEMU_QEMU_IMG'): return os.environ['NATEMU_QEMU_IMG']
    return shutil.which('qemu-img') or ('/opt/homebrew/bin/qemu-img' if os.access('/opt/homebrew/bin/qemu-img', os.X_OK) else None)


def need_qemu_img(what='--image-format qcow2'):
    q = qemu_img()
    if q is None: raise SystemExit(f'{what} needs qemu-img (brew install qemu); it is not installed')
    return q


def check_image_format(fmt):
    if fmt != 'raw': need_qemu_img(f'--image-format {fmt}')
    return fmt


def overlay_create(base, overlay, size=None):
    """A new, empty qcow2 overlay OVERLAY over the raw BASE (its absolute path recorded), as `qemu-img create -b -F raw` makes
    it; SIZE bytes (default the base's; reads past a shorter base are zeros)."""
    subprocess.run([need_qemu_img(), 'create', '-q', '-f', 'qcow2', '-b', str(pathlib.Path(base).resolve()), '-F', 'raw', str(overlay)]
                   + ([str(size)] if size else []), check=True, capture_output=True)


def _qemu_img(*args):
    """Run qemu-img; on failure raise RuntimeError carrying its command and stderr (capture_output otherwise hides the cause)."""
    p = subprocess.run([need_qemu_img(), *map(str, args)], capture_output=True, text=True)
    if p.returncode: raise RuntimeError(f'qemu-img {" ".join(map(str, args))} failed (exit {p.returncode}): {p.stderr.strip() or p.stdout.strip()}')
    return p.stdout


def convert_need(src):
    """Upper bound in bytes of what a sparse raw copy of SRC allocates: the allocated size of every file in its backing chain."""
    chain = json.loads(_qemu_img('info', '--output=json', '--backing-chain', src))
    return sum(i.get('actual-size', 0) for i in chain)


def raw_shortfall(src, dst):
    """None when the volume of DST can hold a sparse raw copy of SRC (+1 GiB margin), else the 'not enough free disk space' message."""
    need, free = convert_need(src), shutil.disk_usage(pathlib.Path(dst).resolve().parent).free
    if need + (1 << 30) > free:
        return f'not enough free disk space for the raw copy of {src}: need ~{need / 2**30:.1f} GiB (+1 GiB margin), have {free / 2**30:.1f} GiB'


def qcow2_convert(src, dst, fmt, *options, size=None, compress=False):
    """qemu-img convert SRC (raw or qcow2) into DST of format FMT ('raw': sparse; 'qcow2': with OPTIONS, e.g. preallocation=metadata,
    its clusters compressed with COMPRESS).
    A raw target first checks the volume can hold the data (RuntimeError 'not enough free disk space'); qemu-img's stderr is always reported."""
    if fmt == 'raw' and (short := raw_shortfall(src, dst)): raise RuntimeError(short)
    _qemu_img('convert', *(['-c'] if compress else []), '-O', fmt, *(['-o', ','.join(options)] if options else []), src, dst)
    if size is not None: _qemu_img('resize', '-f', fmt, *(['--preallocation=metadata'] if fmt == 'qcow2' else []), dst, size)


def qcow2_input(raw, qcow, size=None):
    """Prepare QCOW once from RAW (reused when present): preallocated metadata, grown to SIZE bytes. Returns the seconds spent (0 if reused)."""
    import time
    if qcow.exists(): return 0.0
    began, part = time.monotonic(), qcow.with_name(qcow.name + '.part')
    qcow2_convert(raw, part, 'qcow2', 'preallocation=metadata', size=size)
    part.rename(qcow)
    return time.monotonic() - began


def qcow2_problems(image):
    """`qemu-img check` findings on a stopped image (empty list = clean); also returns the parsed report."""
    p = subprocess.run([need_qemu_img(), 'check', '--output=json', str(image)], capture_output=True, text=True)
    try: report = json.loads(p.stdout)
    except ValueError: return [f'qemu-img check: exit {p.returncode}, no report: {p.stderr.strip()[:200]}'], {}
    bad = [f'{k}={report[k]}' for k in ('corruptions', 'leaks', 'check-errors', 'corruptions-fixed', 'leaks-fixed') if report.get(k)]
    return ([f'qemu-img check exit {p.returncode}'] if p.returncode else []) + (['qemu-img check: ' + ' '.join(bad)] if bad else []), report


@contextlib.contextmanager
def raw_of(image, qcow, scratch):
    """The raw bytes of IMAGE for the runners' checks: IMAGE itself when raw, else a temporary raw copy at SCRATCH (deleted on exit)."""
    if not qcow: yield image; return
    qcow2_convert(image, scratch, 'raw')
    try: yield scratch
    finally: scratch.unlink(missing_ok=True)


def checked(command, log, env=None):
    started = time.monotonic()
    command = [str(x) for x in command]
    code, timed_out = None, False
    with log.open('xb') as output:
        try:
            code = subprocess.run(command, stdout=output, stderr=subprocess.STDOUT, env=env, timeout=120).returncode
        except subprocess.TimeoutExpired:
            # subprocess.run has killed and reaped its child. Preserve the native-tool failure
            # and convert it to the same checked failure the post-VM fsck path records below.
            timed_out = True
            output.write(b'\nNative tool exceeded its 120-second deadline.\n')
    write_json(log.with_suffix('.json'), {'command': command, 'exit': code, 'timeout': timed_out,
                                         'limit_seconds': 120, 'seconds': time.monotonic() - started})
    if timed_out or code: raise RuntimeError(f'{command[0]} {"timed out" if timed_out else "failed"}: {log}')
