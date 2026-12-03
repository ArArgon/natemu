"""The judge of tests/boot/run_fw_shell.py (cases fw-shell-natemu*, fw-countdown-*): the ends, and the restart."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import run_fw_shell as fw

DEBUG = 'SecCoreStartupWithStack(0xFFFCC000, 0x820000)\n[Bds]Booting EFI Internal Shell\n'
SERIAL = fw.BOOT_MANAGER + '\nUEFI Interactive Shell v2.2\nShell> ver\nUEFI v2.70\nShell> '
PS2 = {'by': 'ps2', 'lines': []}
NOTES = {'snapshot': {'width': 1024, 'height': 768, 'colours': 3}, 'keys': [['any key', 'ps2']], 'ver': PS2, 'time': PS2, 'date': PS2}


def judge(end, stopped, status, line, debug=DEBUG, serial=SERIAL, stderr='', **notes):
    return fw.judge(debug, serial, status, line, None, dict(NOTES, stopped=stopped, **notes), end, stderr)


def test_the_ends():
    assert judge('poweroff', 'power_off', 0, 'natemu: Power(1)') == []
    assert judge('reset-exit', 'reset', 2, 'natemu: Power(2)') == []
    assert judge('quit', 'cancelled', 2, 'natemu: Cancelled') == []
    assert any('the run ended' in d for d in judge('poweroff', 'reset', 2, 'natemu: Power(2)'))
    assert any('the run ended' in d for d in judge('reset-exit', 'power_off', 0, 'natemu: Power(1)'))
    # A machine started again where the end does not expect it.
    assert any('started the machine again' in d for d in judge('poweroff', 'power_off', 0, 'natemu: Power(1)', stderr=fw.RESTARTING))
    assert any('ASSERT' in d or 'asserted' in d for d in judge('poweroff', 'power_off', 0, 'natemu: Power(1)', debug=DEBUG + 'ASSERT x.c(1)\n'))
    assert any('BDS' in d for d in judge('poweroff', 'power_off', 0, 'natemu: Power(1)', debug='SecCoreStartupWithStack\n'))


def test_the_restart_passes_and_each_missing_piece_fails():
    good = dict(debug=DEBUG * 2, serial=SERIAL * 2, stderr='natemu: cpu\n' + fw.RESTARTING + '\nnatemu: Power(1)\n',
                stopped_at_reset='reset', prompt_again_s=9.0, ver_again=PS2)
    end = ('reset', 'power_off', 0, 'natemu: Power(1)')
    assert judge(*end, **good) == []
    assert any("expected 'reset'" in d for d in judge(*end, **dict(good, stopped_at_reset=None)))
    assert any('starts the machine again' in d for d in judge(*end, **dict(good, stderr='natemu: Power(1)\n')))
    assert any('boot manager' in d and '1 times' in d for d in judge(*end, **dict(good, serial=SERIAL)))
    assert any('after the restart' in d for d in judge(*end, **{k: v for k, v in good.items() if k != 'prompt_again_s'}))
    assert any('holds 1 starts' in d for d in judge(*end, **dict(good, debug=DEBUG)))        # a debug log emptied at the restart
    assert any('`ver` typed' in d and 'after the restart' in d for d in judge(*end, **dict(good, ver_again={'by': 'com1'})))
    # natemu ended at the reset instead (what it did before stage 3).
    assert judge('reset', 'reset', 2, 'natemu: Power(2)', stopped_at_reset='reset') != []


def test_the_firmware_files(monkeypatch, tmp_path):
    monkeypatch.setenv('NATEMU_INPUT_OVMF', str(tmp_path / 'stock'))
    monkeypatch.setenv('NATEMU_INPUT_OVMF_24MHZ', str(tmp_path / '24'))
    monkeypatch.setenv('NATEMU_QEMU_SYSTEM', str(tmp_path / 'q' / 'bin' / 'qemu-system-x86_64'))
    assert fw.firmware('ovmf-24mhz') == {'boot.uefi.image': str(tmp_path / '24' / 'OVMF.fd')}
    assert fw.firmware('ovmf') == {'boot.uefi.image': str(tmp_path / 'stock' / 'OVMF.fd')}
    assert fw.firmware('ovmf-pair') == {'boot.uefi.code': str(tmp_path / 'stock' / 'OVMF_CODE.fd'),
                                        'boot.uefi.vars': str(tmp_path / 'stock' / 'OVMF_VARS.fd')}
    share = tmp_path / 'q' / 'share' / 'qemu'
    assert fw.firmware('qemu-edk2') == {'boot.uefi.code': str(share / 'edk2-x86_64-code.fd'),
                                        'boot.uefi.vars': str(share / 'edk2-i386-vars.fd')}
