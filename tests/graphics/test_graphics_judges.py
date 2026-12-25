"""The judges of graphics/desktop and graphics/cts: a good picture or list of verdicts passes, each fault they are for does not."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import unittest

import cts_guest
import desktop_guest as d
from testkit.control_client import Image


def picture(squares: dict, background=d.BACKGROUND, at=(39, 326), width: int = 1024, height: int = 768) -> Image:
    rows = [bytearray(bytes(background) * width) for _ in range(height)]
    for name, (dx, dy) in {'top left': (0, 0), 'top right': (1, 0), 'bottom left': (0, 1), 'bottom right': (1, 1)}.items():
        if name not in squares: continue
        x, y = at[0] + dx * d.SIDE, at[1] + dy * d.SIDE
        for r in rows[y:y + d.SIDE]: r[3 * x:3 * (x + d.SIDE)] = bytes(squares[name]) * d.SIDE
    return Image(width, height, b''.join(map(bytes, rows)))


class Weston(unittest.TestCase):
    def test_good(self): self.assertEqual(d.judge_weston(picture(d.QUADS)), [])

    def test_faults(self):
        q = d.QUADS
        for name, img in [('red and blue swapped', picture({n: c[::-1] for n, c in q.items()}, d.BACKGROUND[::-1])), ('only the window swapped', picture({n: c[::-1] for n, c in q.items()})),
                          ('a black window', picture(dict.fromkeys(q, (0, 0, 0)))), ('no window', picture({})), ('a black screen', picture({}, (0, 0, 0))),
                          ('a square missing', picture({n: c for n, c in q.items() if n != 'top left'})),
                          ('upside down', picture(dict(zip(q, [q['bottom left'], q['bottom right'], q['top left'], q['top right']])))),
                          ('no background', picture(q, (0, 0, 0))), ('cut off at the edge', picture(q, at=(39, 768 - 300)))]:
            with self.subTest(name): self.assertTrue(d.judge_weston(img))


class Kde(unittest.TestCase):
    SIZE = {'width': 1000, 'height': 800}

    @staticmethod
    def panel(img: Image) -> Image:
        at = 3 * img.width * (img.height - 44)
        return Image(img.width, img.height, img.rgb[:at] + b''.join(bytes((210, 232, x % 100)) for _ in range(44) for x in range(img.width)))

    def test_colours(self): self.assertEqual([d.by_kwin(c) for c in ((230, 40, 20), (0, 0, 0), (255, 255, 255))], [(229, 44, 27), (0, 0, 0), (255, 255, 255)])

    def test_picture(self):
        q = {n: d.by_kwin(c) for n, c in d.QUADS.items()}
        self.assertEqual(d.judge_kde(self.panel(picture(q, **self.SIZE))), [])
        for name, img in [('the splash screen', picture({}, (24, 27, 32), **self.SIZE)), ('no panel', picture(q, **self.SIZE)), ('no window', self.panel(picture({}, **self.SIZE))),
                          ('a black window', self.panel(picture(dict.fromkeys(q, (0, 0, 0)), **self.SIZE))), ('swapped', self.panel(picture({n: c[::-1] for n, c in q.items()}, **self.SIZE))),
                          ("the splash screen's window over a black desktop", self.panel(picture(q, (0, 0, 0), **self.SIZE)))]:
            with self.subTest(name): self.assertTrue(d.judge_kde(img))


class Cts(unittest.TestCase):
    WANT = {'dEQP-VK.a': 'Pass', 'dEQP-VK.b': 'NotSupported', 'dEQP-VK.c': 'Fail'}

    def test_same_or_better(self):
        for got in (self.WANT, dict.fromkeys(self.WANT, 'Pass'), {**self.WANT, 'dEQP-VK.a': 'QualityWarning'}, {**self.WANT, 'dEQP-VK.c': 'NotSupported'}):
            self.assertEqual(cts_guest.judge(self.WANT, got, {}), [])

    def test_faults(self):
        for name, change in [('worse', {'dEQP-VK.a': 'Fail'}), ('support lost', {'dEQP-VK.a': 'NotSupported'}), ('crash', {'dEQP-VK.b': 'Crash'}),
                             ('missing', {'dEQP-VK.b': 'Missing'}), ('an unknown case', {'dEQP-VK.d': 'Pass'})]:
            with self.subTest(name): self.assertEqual(len(cts_guest.judge(self.WANT, {**self.WANT, **change}, {})), 1)
        self.assertEqual(len(cts_guest.judge(self.WANT, {}, {})), 3)

    def test_console(self):
        self.assertEqual(cts_guest.results('CTS dEQP-VK.a,Pass\r\nCTS-WHY dEQP-VK.c: x\r\nCTS dEQP-VK.c,Fail\r\n'), {'dEQP-VK.a': 'Pass', 'dEQP-VK.c': 'Fail'})
        with self.assertRaises(ValueError): cts_guest.results('CTS dEQP-VK.a,Fail\nCTS dEQP-VK.a,Pass\n')


if __name__ == '__main__': unittest.main()
