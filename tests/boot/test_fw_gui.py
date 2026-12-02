"""The judge of tests/boot/run_fw_gui.py (cases fw-installer-gui-*): the pass, and each check failing on its own."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import io

import png

import run_fw_gui as gui

SERIAL = ('[    0.000000] Linux version 6.12\n[    0.000000] Command line: BOOT_IMAGE=/install.amd/vmlinuz vga=788 --- quiet '
          'console=ttyS0,115200n8 console=tty0 loglevel=7\n[    1.9] fb0: EFI VGA frame buffer device\n'
          '[    2.7] [drm] Initialized bochs-drm 1.0.0 for 0000:00:02.0 on minor 0\n'
          '[    2.7] Console: switching to colour frame buffer device 128x48\n'
          '[    2.7] bochs-drm 0000:00:02.0: [drm] fb0: bochs-drmdrmfb frame buffer device\n')
FEDORA = SERIAL.replace('fb0: EFI VGA frame buffer device', 'simple-framebuffer simple-framebuffer.0: [drm] fb0: simpledrmdrmfb frame buffer device')
SCREEN = {'w': 1024, 'h': 768, 'colours': 1954, 'stable_s': 30, 'diff_from_grub': 1.0}
NOTES = {'editor': 0.28, 'first_screen': SCREEN, 'key_diff': 0.056, 'timeline': []}


def judge(serial=SERIAL, expect_size=None, **changes):
    n = dict(NOTES, **changes)
    return gui.judge(n, serial, expect_size)


def screen(**c):
    return {'first_screen': dict(SCREEN, **c)}


def test_the_pass():
    assert judge() == []
    assert judge(FEDORA) == []
    assert judge(expect_size='1024x768') == []


def test_each_check_fails_on_its_own():
    assert any('no display' in d for d in judge(no_display=True))
    assert any('no kernel line' in d for d in judge(''))
    assert any('command line lacks' in d for d in judge(SERIAL.replace('console=ttyS0,115200n8 ', '')))
    assert any('editor did not show' in d for d in judge(editor=0.0))
    assert any('names no display driver' in d for d in judge(SERIAL.split('[    1.9]')[0] + '[    5.0] more\n'))
    assert any('bochs-drm' in d and 'did not bind' in d for d in judge(SERIAL.replace('bochs-drm', 'other')))
    assert any('not taken over' in d for d in judge(SERIAL.replace('EFI VGA', 'x')))
    assert any('no first screen' in d for d in judge(first_screen=None))
    assert any('colours' in d for d in judge(**screen(colours=3)))                  # a console or GRUB's menu
    assert any('640x480' in d for d in judge(**screen(w=320, h=200)))
    assert any("differs from the firmware's" in d for d in judge(**screen(diff_from_grub=0.1)))
    assert any('stood still' in d for d in judge(**screen(stable_s=10)))
    assert any('ArrowDown changed' in d for d in judge(key_diff=0.0))                 # a screen that ignores the keyboard
    assert any('ArrowDown changed' in d for d in judge(key_diff=0.9))                 # a different screen altogether
    assert any('ArrowDown changed' in d for d in judge(key_diff=None))
    assert any('mode is 1024x768, expected 1x1' in d for d in judge(expect_size='1x1'))
    assert any('driver: boom' in d for d in judge(error='boom'))


def make(rows_of_pixels) -> gui.Pic:
    out = io.BytesIO()
    png.Writer(width=len(rows_of_pixels[0]), height=len(rows_of_pixels), greyscale=False).write(out, [[v for px in r for v in px] for r in rows_of_pixels])
    return gui.Pic(out.getvalue())


def test_pictures():
    a = make([[(0, 0, 0)] * 4, [(1, 2, 3)] * 4])
    assert (a.w, a.h, a.colours) == (4, 2, 2)
    b = make([[(0, 0, 0)] * 4, [(1, 2, 3)] * 3 + [(9, 9, 9)]])
    assert a.diff(a) == 0 and a.diff(b) == 1 / 8 and a.digest != b.digest
    assert a.diff(make([[(0, 0, 0)] * 5, [(1, 2, 3)] * 5])) == 1.0                     # another size
