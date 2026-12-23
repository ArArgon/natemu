"""tests/lib/delivery_check.py on deliveries as the driver would report them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from delivery_check import LOG_BASE, model_frame, problems


def test_frames_the_driver_would_report_are_judged_as_the_model_builds_them():
    # Self-check: a #PF at CPL 3 and a #UD at CPL 0 as the driver would report them.
    top = LOG_BASE + 0x4000
    out = {'stop': 'guest_fault', 'reason': 'delivered', 'rip': '0x400000', 'rflags': '0x202', 'gpr': [0] * 4 + ['0x601000'],
           'delivered': {'vector': 14, 'frame': ['0x400000', '0x23', '0x10202', '0x601000', '0x1b', '0x4'], 'error_code': True,
                         'handler_rsp': hex(top - 48), 'cpl': 0}}
    assert problems(out, 14, 4, 0x1234_5000, 3) == [], problems(out, 14, 4, 0x1234_5000, 3)
    out['delivered']['frame'][2] = '0x202'
    assert problems(out, 14, 4, 0x1234_5000, 3), 'RF image not checked'
    out = {'stop': 'guest_fault', 'reason': 'delivered', 'rip': '0x400000', 'rflags': '0x2', 'gpr': [0] * 4 + ['0x7008'],
           'delivered': {'vector': 6, 'frame': ['0x400000', '0x8', '0x10002', '0x7008', '0x10', '0x0'], 'error_code': False,
                         'handler_rsp': hex(top - 40), 'cpl': 0}}
    assert problems(out, 6, 0, 0, 0) == [], problems(out, 6, 0, 0, 0)
    assert model_frame(14, 2, 0x5000, 0x110010, 0x3e1808, 0x46) == ([0x110010, 8, 0x10046, 0x3e1808, 0x10, 2], 0x3e1800 - 40)
    assert model_frame(3, 0, 0, 0x110010, 0x3e1800, 0x10046, length=1) == ([0x110011, 8, 0x46, 0x3e1800, 0x10, 0], 0x3e1800 - 40)
