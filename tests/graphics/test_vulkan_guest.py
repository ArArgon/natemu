"""vulkan_guest.py's judge: a whole run passes; a missing or skipped step, another device and an unfinished run do not."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import unittest

import vulkan_guest as v

ONE = '\r\n'.join(['VENUS-BEGIN kernel=x cpus=2', 'VENUS-DEVICE 0 name="Virtio-GPU Venus (Apple M2 Max)" type=1 driver="venus" info="Mesa 26.3.3"',
                    *(f'VENUS-OK {s} t=1.0s' for s in v.STEPS), 'VENUS-PASS', '[    5.0] reboot: Power down'])


GOOD = f'{ONE}\r\nVENUS-AGAIN\r\n{ONE}'


class Judge(unittest.TestCase):
    def test_whole_run(self): self.assertEqual(v.judge(GOOD, 'Power(1)'), [])

    def test_both_runs_count(self):
        bad = ONE.replace('VENUS-PASS', 'VENUS-FAIL x')
        for serial in (ONE, f'{bad}\r\nVENUS-AGAIN\r\n{ONE}', f'{ONE}\r\nVENUS-AGAIN\r\n{bad}', f'{ONE}\r\nVENUS-AGAIN'):
            with self.subTest(serial[-40:]): self.assertTrue(v.judge(serial, 'Power(1)'))

    def test_what_natemu_says(self):
        said = ['natemu: venus: SUBMIT_3D of context 2 refused (0x1200): its fence never came (ring 1)', 'natemu: venus: the renderer has not answered for 60s',
                'natemu: venus: the renderer starts anew: every 3D context there was is lost']
        self.assertEqual(v.complaints('\n'.join(['stop: Power(1)', *said, 'natemu: venus: SUBMIT_3D of context 2 refused (0x1204): no such Venus context'])), said)

    def test_faults(self):
        for name, serial, stop in [('a step missing', GOOD.replace('VENUS-OK triangle-image t=1.0s\r\n', ''), 'Power(1)'),
                                   ('a step skipped', GOOD.replace('VENUS-OK sync-fd', 'VENUS-SKIP sync-fd'), 'Power(1)'),
                                   ('a failed step', GOOD.replace('VENUS-PASS', 'VENUS-FAIL compute: word 0'), 'Power(1)'),
                                   ('a software driver', GOOD.replace('Virtio-GPU Venus (Apple M2 Max)', 'llvmpipe'), 'Power(1)'),
                                   ('no end', GOOD.replace('VENUS-PASS', ''), 'Power(1)'), ('nothing', '', None), ('no power-off', GOOD, None)]:
            with self.subTest(name): self.assertTrue(v.judge(serial, stop))


class Dx(unittest.TestCase):
    GOOD = '\r\n'.join(['DX-ADAPTER "Virtio-GPU Venus (Apple M2 Max)" vendor=106b', *(f'DX-PASS {s}' for s in v.DX_STEPS), 'DX-DONE 0 failed', 'DX-EXIT 0'])

    def test_whole_run(self): self.assertEqual(v.judge_dx(self.GOOD, 'Power(1)'), [])

    def test_faults(self):
        for name, serial in [('a step failed', self.GOOD.replace('DX-PASS compute', 'DX-FAIL compute 3 of 64').replace('0 failed', '1 failed')), ('a step missing', self.GOOD.replace('DX-PASS triangle\r\n', '')),
                             ('a software adapter', self.GOOD.replace('Virtio-GPU Venus (Apple M2 Max)', 'llvmpipe')), ('a crash at the end', self.GOOD.replace('EXIT 0', 'EXIT 139')), ('nothing', '')]:
            with self.subTest(name): self.assertTrue(v.judge_dx(serial, 'Power(1)'))


if __name__ == '__main__': unittest.main()
