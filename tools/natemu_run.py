#!/usr/bin/env python3
"""Standalone workspace VM launcher installed at <workspace>/bin/natemu-run.

Resolves binaries and VMs relative to itself with zero dependency on the source repo:
  natemu-run --list
  natemu-run <vm-name-or-toml> [--no-viewer] [extra natemu args...]
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import threading
import time
from typing import Any, Dict, List, Optional, Tuple


def _strip_comment(line: str) -> str:
    in_quote: Optional[str] = None
    escaped = False
    for i, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if in_quote == '"' and ch == '\\':
            escaped = True
            continue
        if ch in ('"', "'"):
            if in_quote is None:
                in_quote = ch
            elif in_quote == ch:
                in_quote = None
        elif ch == '#' and in_quote is None:
            return line[:i]
    return line


def _parse_value(raw: str) -> Any:
    val = raw.strip()
    if val in ('true', 'false'):
        return val == 'true'
    if (val.startswith('"') and val.endswith('"')) or (val.startswith("'") and val.endswith("'")):
        return val[1:-1]
    if re.fullmatch(r'-?\d+', val):
        return int(val)
    return val


def load_toml(text: str) -> Dict[str, Any]:
    """Parse TOML using stdlib tomllib (3.11+) or a minimal 3.9 fallback for vm.toml sections."""
    if sys.version_info >= (3, 11):
        import tomllib
        return tomllib.loads(text)
    root: Dict[str, Any] = {}
    cur: Dict[str, Any] = root
    for raw_line in text.splitlines():
        line = _strip_comment(raw_line).strip()
        if not line:
            continue
        if line.startswith('[[') and line.endswith(']]'):
            name = line[2:-2].strip()
            lst = root.setdefault(name, [])
            if isinstance(lst, list):
                cur = {}
                lst.append(cur)
            continue
        if line.startswith('[') and line.endswith(']'):
            cur = root
            for part in line[1:-1].strip().split('.'):
                part = part.strip()
                nxt = cur.get(part)
                if not isinstance(nxt, dict):
                    nxt = {}
                    cur[part] = nxt
                cur = nxt
            continue
        if '=' in line:
            k, v = line.split('=', 1)
            cur[k.strip()] = _parse_value(v)
    return root


def workspace_root(script_path: Optional[Path] = None) -> Path:
    return (script_path or Path(__file__)).resolve().parents[1]


def list_vms(ws: Path) -> List[str]:
    vms_dir = ws / 'vms'
    if not vms_dir.is_dir():
        return []
    return sorted(p.name for p in vms_dir.iterdir() if p.is_dir() and (p / 'vm.toml').is_file())


def resolve_vm_config(ws: Path, target: str) -> Path:
    cand = Path(target).expanduser()
    if cand.is_file():
        return cand.resolve()
    vm_cfg = ws / 'vms' / target / 'vm.toml'
    if vm_cfg.is_file():
        return vm_cfg
    avail = list_vms(ws)
    hint = f" Available VMs: {', '.join(avail)}" if avail else ' (no VMs found in vms/)'
    raise FileNotFoundError(f"VM config not found for {target!r} (checked {vm_cfg}).{hint}")


def viewer_socket_from_config(cfg_path: Path) -> Optional[Path]:
    data = load_toml(cfg_path.read_text(encoding='utf-8'))
    display = data.get('display')
    control = data.get('control')
    if not isinstance(display, dict) or not isinstance(control, dict):
        return None
    dev = display.get('device')
    sock = control.get('socket')
    if not dev or dev == 'none' or not sock:
        return None
    sock_path = Path(str(sock))
    return sock_path if sock_path.is_absolute() else (cfg_path.parent / sock_path)


_TRANSIENT_VIEWER_ERRORS = (
    'control socket',
    'closed the connection',
    'Connection refused',
    'Connection reset',
    'No such file',
    'Broken pipe',
)


def _socket_id(sock_path: Path) -> Optional[Tuple[int, int]]:
    try:
        st = sock_path.stat()
        return (st.st_dev, st.st_ino)
    except OSError:
        return None


def _should_respawn_viewer(returncode: int, stderr_text: str) -> Tuple[bool, bool]:
    """Return (should_respawn, is_guest_reset) from a finished natemu-viewer run."""
    if 'the VM stopped (reset)' in stderr_text:
        return True, True
    if returncode != 0 and any(tok in stderr_text for tok in _TRANSIENT_VIEWER_ERRORS):
        return True, False
    return False, False


def _wait_for_socket(
    sock_path: Path,
    vm_proc: subprocess.Popen,
    stop_event: threading.Event,
    *,
    previous_id: Optional[Tuple[int, int]] = None,
    timeout: Optional[float] = 15.0,
    poll_interval: float = 0.1,
) -> Optional[Tuple[int, int]]:
    deadline = None if timeout is None else (time.monotonic() + timeout)
    saw_gone = False
    while not stop_event.is_set():
        if vm_proc.poll() is not None:
            return None
        if deadline is not None and time.monotonic() >= deadline:
            return None
        cur = _socket_id(sock_path)
        if cur is None:
            saw_gone = True
        elif previous_id is None or cur != previous_id or saw_gone:
            return cur
        stop_event.wait(poll_interval)
    return None


def _manage_viewer(
    viewer_bin: Path,
    sock_path: Path,
    vm_proc: subprocess.Popen,
    stop_event: threading.Event,
    holder: List[subprocess.Popen],
    *,
    holder_lock: Optional[threading.Lock] = None,
    initial_socket_id: Optional[Tuple[int, int]] = None,
    initial_timeout: float = 15.0,
    max_transient_errors: int = 25,
    poll_interval: float = 0.1,
) -> None:
    """Launch natemu-viewer when the control socket is ready and relaunch it across guest resets."""
    prev_id = initial_socket_id
    first_launch = True
    transient_errors = 0

    while not stop_event.is_set() and vm_proc.poll() is None:
        cur_id = _wait_for_socket(
            sock_path,
            vm_proc,
            stop_event,
            previous_id=prev_id,
            timeout=initial_timeout if first_launch else None,
            poll_interval=poll_interval,
        )
        if cur_id is None:
            return

        try:
            proc = subprocess.Popen(
                [str(viewer_bin), str(sock_path)],
                stderr=subprocess.PIPE,
                text=True,
            )
        except OSError as exc:
            print(f'natemu-run: could not start viewer: {exc}', file=sys.stderr)
            return

        if holder_lock is not None:
            with holder_lock:
                holder[:] = [p for p in holder if p.poll() is None]
                holder.append(proc)
        else:
            holder.append(proc)

        stderr_lines: List[str] = []
        if proc.stderr is not None:
            for line in proc.stderr:
                stderr_lines.append(line)
                sys.stderr.write(line)
                sys.stderr.flush()
            proc.stderr.close()
        rc = proc.wait()

        if stop_event.is_set() or vm_proc.poll() is not None:
            return

        stderr_text = ''.join(stderr_lines)
        respawn, is_reset = _should_respawn_viewer(rc, stderr_text)
        if not respawn:
            return

        if is_reset:
            first_launch = False
            transient_errors = 0
            prev_id = cur_id
        else:
            transient_errors += 1
            if transient_errors > max_transient_errors:
                return
            prev_id = None
            stop_event.wait(min(0.25, poll_interval * 2.5))


def parse_args(argv: Optional[List[str]] = None) -> Tuple[argparse.Namespace, List[str]]:
    parser = argparse.ArgumentParser(
        prog='natemu-run',
        description='Launch a VM from this workspace (and open natemu-viewer if display is enabled).',
    )
    parser.add_argument('vm', nargs='?', help='VM name under vms/ or path to a .toml file')
    parser.add_argument('--list', action='store_true', help='list VMs in this workspace')
    parser.add_argument('--no-viewer', action='store_true', help='do not auto-launch natemu-viewer')
    args, extra = parser.parse_known_args(argv)
    if extra and extra[0] == '--':
        extra = extra[1:]
    return args, extra


def engine_args(ws: Path, cfg: Dict[str, Any], extra: List[str]) -> List[str]:
    """natemu's own files, which it does not look for itself: this workspace's, but for one the VM's file or the command line names."""
    engine = cfg.get('engine') or {}
    named = set(engine) if isinstance(engine, dict) else set(re.findall(r'(\w+)\s*=', str(engine)))     # (load_toml's fallback keeps { } as text)
    named |= {k[len('engine.'):] for k in cfg if k.startswith('engine.')}     # (and a dotted key as it is)
    for i, arg in enumerate(extra):
        flag, _, value = arg.partition('=')
        if flag in ('--fexc', '--runtime'):
            named.add(flag[2:])
        elif flag == '--set':
            key = (value or ''.join(extra[i + 1:i + 2])).partition('=')[0]
            named.add(key[len('engine.'):] if key.startswith('engine.') else '')
    files = (('fexc', 'fexc'), ('runtime', 'natemu-runtime'), ('renderer', 'renderer'))
    return [a for key, name in files if key not in named and (ws / 'lib' / name).exists()
            for a in ('--set', f"engine.{key}={ws / 'lib' / name}")]


def main(argv: Optional[List[str]] = None) -> int:
    args, extra = parse_args(argv)
    ws = workspace_root()
    if args.list:
        vms = list_vms(ws)
        if not vms:
            print(f'No VMs in {ws / "vms"}')
        else:
            for name in vms:
                print(name)
        return 0
    if not args.vm:
        print('Usage: natemu-run <vm> [--no-viewer] [natemu args...]  |  natemu-run --list', file=sys.stderr)
        return 2

    try:
        cfg_path = resolve_vm_config(ws, args.vm)
    except FileNotFoundError as exc:
        print(f'natemu-run: {exc}', file=sys.stderr)
        return 1

    natemu_bin = ws / 'bin' / 'natemu'
    if not natemu_bin.is_file():
        print(f'natemu-run: missing {natemu_bin}', file=sys.stderr)
        return 1

    try:
        cfg = load_toml(cfg_path.read_text(encoding='utf-8'))
        sock_path = None if args.no_viewer else viewer_socket_from_config(cfg_path)
    except ValueError:
        cfg, sock_path = {}, None     # natemu says what is wrong with the file
    pre_existing_sock_id = _socket_id(sock_path) if sock_path is not None else None
    viewer_bin = ws / 'bin' / 'natemu-viewer'
    cmd = [str(natemu_bin), '--config', str(cfg_path), *engine_args(ws, cfg, extra), *extra]

    proc = subprocess.Popen(cmd)
    stop_event = threading.Event()
    viewers: List[subprocess.Popen] = []
    viewers_lock = threading.Lock()
    watcher: Optional[threading.Thread] = None
    if sock_path is not None and viewer_bin.is_file():
        watcher = threading.Thread(
            target=_manage_viewer,
            args=(viewer_bin, sock_path, proc, stop_event, viewers),
            kwargs={'holder_lock': viewers_lock, 'initial_socket_id': pre_existing_sock_id},
            daemon=True,
        )
        watcher.start()

    old_sigint = signal.getsignal(signal.SIGINT)
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    try:
        rc = proc.wait()
    finally:
        signal.signal(signal.SIGINT, old_sigint)
        stop_event.set()
        with viewers_lock:
            active_viewers = list(viewers)
        for v in active_viewers:
            if v.poll() is None:
                v.terminate()
                try:
                    v.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    v.kill()
        if watcher is not None:
            watcher.join(timeout=1.0)
    return rc


if __name__ == '__main__':
    raise SystemExit(main())
