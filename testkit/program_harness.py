"""What the run-program scripts share (docs/dev/testing.md, "A case's launch"): the common options, the build, and one
`natemu-host --config LAUNCH RUNTIME run-program` invocation that reads its settings from the case's launch file.

    ap = program_harness.options(__doc__)          # --fexc --out --host --runtime --only --cpus --launch
    a = ap.parse_args()
    host, runtime = program_harness.build(a)
    run = program_harness.run_program(a, text, a.out / 'w', extra=[1], sets=launch.sets({'debug.pool.enabled': True}))

The framework passes `--launch {launch}` (the case's rendered launch table); a script's run-time settings are `--set` words
on top of it (`testkit.launch.sets`). Nothing reaches natemu-host through the environment.
"""
import argparse
import json
import os
import pathlib
import subprocess
from dataclasses import dataclass
from typing import Sequence

from testkit import paths
from testkit.launchfile import LaunchFile


@dataclass
class Run:
    """One run-program invocation: its exit status, the report it printed (None unless it exited 0 with JSON) and both streams."""
    returncode: int | str       # 'timeout' for a run killed at its time limit
    report: dict | None
    stdout: str
    stderr: str


def options(description: str) -> argparse.ArgumentParser:
    """The options every run-program script takes (a script adds its own)."""
    ap = argparse.ArgumentParser(description=description, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', required=True, type=pathlib.Path)
    ap.add_argument('--out', required=True, type=pathlib.Path)
    ap.add_argument('--host', type=pathlib.Path, help='natemu-host (default: built here)')
    ap.add_argument('--runtime', type=pathlib.Path, help='its resident (default: built here)')
    ap.add_argument('--only', help='comma-separated parts to run (the script says which)')
    ap.add_argument('--cpus', type=int, nargs='+', default=[1, 2, 4])
    ap.add_argument('--launch', type=pathlib.Path, help="the case's launch file (the framework's `{launch}`)")
    return ap


def build(args) -> tuple[pathlib.Path, pathlib.Path]:
    """`args.host` and `args.runtime` when both are given, else the release host and resident (release_build())."""
    if args.host and args.runtime: return args.host, args.runtime
    return release_build()


def release_build() -> tuple[pathlib.Path, pathlib.Path]:
    """The release host (signed) and runtime. NATEMU_PREBUILT=1 (tools/natemu-test, which builds them once first): use them
    as built. Every cargo build, even a no-op one, links target/release/natemu-host and the runtime afresh from deps/ (the
    host unsigned until the codesign below), so a runner building while another starts them breaks that one
    (`hv_vm_create: 0xfae94007`, HV_DENIED; the runtime missing)."""
    root = paths.repo_root()
    target = pathlib.Path(os.environ.get('CARGO_TARGET_DIR', root / 'target'))  # cargo's own output directory
    host, runtime = target / 'release/natemu-host', target / 'aarch64-unknown-none/release/natemu-runtime'
    if os.environ.get('NATEMU_PREBUILT') == '1': return host, runtime
    cargo = ['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release']
    subprocess.run(cargo + ['-p', 'natemu-host'], cwd=root, check=True)
    subprocess.run(cargo + ['-p', 'natemu-runtime', '--target', 'aarch64-unknown-none'], cwd=root, check=True)
    subprocess.run(['codesign', '--force', '--sign', '-', '--entitlements', root / 'crates/host/entitlements.plist', host], check=True)
    return host, runtime


def command(host, runtime, fexc, program, work, launch=None, sets: Sequence[str] = (), extra: Sequence = ()) -> list[str]:
    """`natemu-host [--config LAUNCH] [--set K=V ...] RUNTIME run-program FEXC PROGRAM WORK EXTRA`."""
    cfg = ['--config', str(launch)] if launch else []
    return [str(host), *cfg, *sets, str(runtime), 'run-program', str(fexc), str(program), str(work), *map(str, extra)]


def run_program(args, program_text: str, work: pathlib.Path, extra: Sequence = (), sets: Sequence[str] = (),
                timeout: float | None = None) -> Run:
    """Writes `program_text` to WORK/program.txt and runs it with the case's launch (`args.launch`), `sets` over it
    (`testkit.launch.sets({...})`) and run-program's own options `extra`. A run still going after `timeout` seconds is
    killed: returncode 'timeout'."""
    work.mkdir(parents=True, exist_ok=True)
    (work / 'program.txt').write_text(program_text)
    cmd = command(args.host, args.runtime, args.fexc, work / 'program.txt', work, getattr(args, 'launch', None), sets, extra)
    return execute(cmd, timeout)


def execute(cmd: Sequence[str], timeout: float | None = None) -> Run:
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired as e:
        err = e.stderr.decode(errors='replace') if isinstance(e.stderr, bytes) else e.stderr or ''
        return Run('timeout', None, '', f'killed after {timeout} s; stderr: {err[-1800:]}')
    return Run(r.returncode, json.loads(r.stdout) if r.returncode == 0 and r.stdout.strip() else None, r.stdout, r.stderr)


def watchdog_ms(ms: int) -> list[str]:
    """run-program's own watchdog option, for a budget under a second (`debug.run.watchdog` counts whole seconds; a
    whole-second budget is that key, as a `--set`)."""
    name = 'watchdog-ms'
    return [f'--{name}', str(ms)]


def launch_file(args) -> LaunchFile:
    """The case's launch (`args.launch`) for reading what the case sets; an empty one when the script runs without."""
    path = getattr(args, 'launch', None)
    return LaunchFile.load(path) if path else LaunchFile()


def setting(args, key: str, default=None):
    """One of the case's launch settings (dotted key, e.g. `debug.translation.stop_at`), `default` when it names none."""
    return launch_file(args).get(key, default)


def ram_bytes(args) -> int:
    """The guest RAM the case's launch gives (`machine.ram`: bytes, 0x hex or a K/M/G suffix), 2 GiB when it gives none."""
    v = setting(args, 'machine.ram')
    if v is None: return 2 << 30
    if isinstance(v, int): return v
    text = str(v).strip()
    shift = {'k': 10, 'm': 20, 'g': 30}.get(text[-1].lower(), 0)
    return int(text[:-1] if shift else text, 0) << shift


def gprs(report: dict) -> list[int]:
    """The final general registers of a one-vCPU report (`gpr`), as integers."""
    return [int(x, 0) if isinstance(x, str) else x for x in report['gpr']]


def parse_kv_json(text: str, prefix: str = '') -> dict | None:
    """The JSON after `prefix` on the last line of `text` that starts with it (run-program's `s3b: {...}` stderr lines);
    None when no line does."""
    for line in reversed(text.splitlines()):
        if line.startswith(prefix):
            try: return json.loads(line[len(prefix):])
            except ValueError: continue
    return None
