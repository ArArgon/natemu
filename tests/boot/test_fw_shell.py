"""The judge of tests/boot/run_fw_shell.py (cases fw-shell-natemu*, fw-countdown-*): the ends, and the restart."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import run_fw_shell as fw

# The 64-bit window as the 24 MHz image computes it and its root bridge dumps it with 3 GiB (32-64 GiB; the
# prefetchable aperture empty, combined), and the display's 32 MiB BAR0 where its resource map places it.
PCI64 = 'AddressWidthInitialization: Pci64Base=0x800000000 Pci64Size=0x800000000\n'
ABOVE = '    MemAbove4G: 800000000 - FFFFFFFFF Translation=0\n   PMemAbove4G: FFFFFFFFFFFFFFFF - 0 Translation=0\n'
BAR0 = '   Base = 0xC0000000;\tLength = 0x2000000;\tAlignment = 0x1FFFFFF;\tOwner = PCI [00|02|00:10]; Type = PMem32\n'
DEBUG = 'SecCoreStartupWithStack(0xFFFCC000, 0x820000)\n' + PCI64 + ABOVE + BAR0 + '[Bds]Booting EFI Internal Shell\n'
# natemu's report of the display's region, enabled at that base.
SHOWN = 'natemu: mapped {"regions": [{"base": 3221225472, "len": 33554432, "enabled": 1}], "publishes": 5}\n'
SERIAL = fw.BOOT_MANAGER + '\nUEFI Interactive Shell v2.2\nShell> ver\nUEFI v2.70\nShell> '
PS2 = {'by': 'ps2', 'lines': []}
NOTES = {'snapshot': {'width': 1024, 'height': 768, 'colours': 3}, 'keys': [['any key', 'ps2']], 'ver': PS2, 'time': PS2, 'date': PS2}


def judge(end, stopped, status, line, debug=DEBUG, serial=SERIAL, stderr=SHOWN, **notes):
    return fw.judge(debug, serial, status, line, None, dict(NOTES, stopped=stopped, **notes), end, stderr)


def test_the_ends():
    assert judge('poweroff', 'power_off', 0, 'natemu: Power(1)') == []
    assert judge('reset-exit', 'reset', 2, 'natemu: Power(2)') == []
    assert judge('quit', 'cancelled', 2, 'natemu: Cancelled') == []
    assert any('the run ended' in d for d in judge('poweroff', 'reset', 2, 'natemu: Power(2)'))
    assert any('the run ended' in d for d in judge('reset-exit', 'power_off', 0, 'natemu: Power(1)'))
    # A machine started again where the end does not expect it.
    assert any('started the machine again' in d for d in judge('poweroff', 'power_off', 0, 'natemu: Power(1)', stderr=SHOWN + fw.RESTARTING))
    assert any('ASSERT' in d or 'asserted' in d for d in judge('poweroff', 'power_off', 0, 'natemu: Power(1)', debug=DEBUG + 'ASSERT x.c(1)\n'))
    assert any('BDS' in d for d in judge('poweroff', 'power_off', 0, 'natemu: Power(1)', debug='SecCoreStartupWithStack\n'))


def test_the_restart_passes_and_each_missing_piece_fails():
    good = dict(debug=DEBUG * 2, serial=SERIAL * 2, stderr='natemu: cpu\n' + fw.RESTARTING + '\n' + SHOWN + 'natemu: Power(1)\n',
                stopped_at_reset='reset', prompt_again_s=9.0, ver_again=PS2)
    end = ('reset', 'power_off', 0, 'natemu: Power(1)')
    assert judge(*end, **good) == []
    assert any("expected 'reset'" in d for d in judge(*end, **dict(good, stopped_at_reset=None)))
    assert any('starts the machine again' in d for d in judge(*end, **dict(good, stderr=SHOWN + 'natemu: Power(1)\n')))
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


# A resource map with a 64-bit BAR at 32 GiB (the mapped test function's 2 MiB at 00:03.0) and its aperture.
MAP = ('Type =  Mem64; Base = 0x800000000;\tLength = 0x200000;\tAlignment = 0x1FFFFF\n'
       '   Base = 0x800000000;\tLength = 0x200000;\tAlignment = 0x1FFFFF;\tOwner = PCI [00|03|00:10]; Type = PMem64\n')


def test_the_64_bit_window():
    assert fw.window64(3 << 30) == (32 << 30, 64 << 30)
    assert fw.window64(2 << 30) == (32 << 30, 64 << 30)
    assert fw.window64(8 << 30) == (32 << 30, 64 << 30)
    assert fw.window64(31 << 30) == (32 << 30, 64 << 30)
    assert fw.window64(32 << 30) == (64 << 30, 96 << 30)
    assert fw.ram_bytes('3G') == 3 << 30 and fw.ram_bytes('512M') == 512 << 20 and fw.ram_bytes(4096) == 4096
    end = ('poweroff', 'power_off', 0, 'natemu: Power(1)')
    def high(debug, stderr=SHOWN): return fw.judge(debug, SERIAL, 0, end[3], None, dict(NOTES, stopped='power_off'), 'poweroff', stderr, high_bar=True)
    assert judge(*end, debug=DEBUG + MAP) == [] and high(DEBUG + MAP) == []
    # each failure: no Pci64Base line or another window there; no aperture dump or another one (the empty prefetchable
    # one is not it); a BAR outside it; no BAR there when one is expected; the display's BAR0 unplaced or not decoding
    assert any('no AddressWidthInitialization' in d for d in judge(*end, debug=DEBUG.replace(PCI64, '')))
    assert any('computed its 64-bit window at 1000000000' in d for d in judge(*end, debug=DEBUG.replace(PCI64, PCI64.replace('=0x800000000 ', '=0x1000000000 '))))
    assert any('no root-bridge MemAbove4G' in d for d in judge(*end, debug=DEBUG.replace(ABOVE, '   PMemAbove4G: FFFFFFFFFFFFFFFF - 0 Translation=0\n')))
    other = ABOVE.replace('800000000 - FFFFFFFFF', '1000000000 - 17FFFFFFFF')
    assert any('natemu forwards 800000000 - FFFFFFFFF' in d for d in judge(*end, debug=DEBUG.replace(ABOVE, other)))
    assert any('outside' in d for d in judge(*end, debug=DEBUG + MAP.replace('0x800000000', '0x1000000000')))
    assert any("no function's BAR in the 64-bit window" in d for d in high(DEBUG))
    assert any("does not place the display's BAR0" in d for d in judge(*end, debug=DEBUG.replace(BAR0, '')))
    assert any('mapped report' in d for d in judge(*end, stderr='natemu: Power(1)\n'))
    assert any('mapped report' in d for d in judge(*end, stderr=SHOWN.replace('"enabled": 1', '"enabled": 0')))
    assert any('mapped report' in d for d in judge(*end, stderr=SHOWN.replace('3221225472', '34359738368')))
