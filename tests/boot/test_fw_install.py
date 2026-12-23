"""The fresh-boot answer of tests/boot/run_fw_install.py (cases fw-install-*)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import run_fw_install as inst


def test_no_login_needs_the_firmwares_own_words():
    assert inst.answer_ok('no bootable option', 'no-login')
    assert inst.answer_ok('shell', 'no-login')
    for reached in ('login', 'exited', 'cap'):
        assert not inst.answer_ok(reached, 'no-login'), reached


def test_login_needs_a_login_prompt():
    assert inst.answer_ok('login', 'login')
    for reached in ('no bootable option', 'shell', 'exited', 'cap'):
        assert not inst.answer_ok(reached, 'login'), reached
