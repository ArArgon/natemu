"""How natemu ended: its last line on standard error, its exit status and, for a VM driven over the control socket, the
`stopped` reason its driver got."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)


def stopped(run, line: str, status: int) -> list:
    """The host's last line on standard error is `line` and it exited with `status`."""
    lines = [l for l in run.stderr.splitlines() if l.strip()]
    last = lines[-1] if lines else ''
    errors = [] if last == line else [f'host ended with {last!r}, expected {line!r}']
    if run.returncode != status: errors.append(f'exit status {run.returncode}, expected {status}')
    return errors


def ended(run, reason: str, line: str, status: int) -> list:
    """The driver got `stopped` with `reason`; the host's last line is `line` and its exit status `status`."""
    errors = [] if run.control.get('stopped') == reason else [f'stopped reason {run.control.get("stopped")!r}, expected {reason!r}']
    return errors + stopped(run, line, status)


def cancelled(run) -> list:
    """Ended by the driver's quit: answered {}, `stopped: cancelled`, `natemu: Cancelled`, exit status 2."""
    errors = [] if run.control.get('quit') == {} else [f'quit answered {run.control.get("quit")!r}, expected {{}}']
    return errors + ended(run, 'cancelled', 'natemu: Cancelled', 2)
