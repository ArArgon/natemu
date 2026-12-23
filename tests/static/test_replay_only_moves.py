"""Self-test of tools/fexc/replay.py's only_moves (32-bit code's one guest-RIP move form) on synthetic replies, with a
non-zero shift: OLD's two-word move against NEW's three-word twin, a cbz over the move. The real streams' self-check
(fexc-replay-order) compares a compiler with itself, where every shift is 0. Also tests without_pc_table
(lazy-exceptions A0: version 4 -> 5) and with_v6_version (Stage 2 Variant C: 64-bit non-region version 5 -> 6)."""
import types
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib, importlib.util, io, struct, tempfile, unittest
from unittest import mock

REPLAY = pathlib.Path(__file__).resolve().parents[2] / 'tools' / 'fexc' / 'replay.py'
sys.path.insert(0, str(REPLAY.parent))


def load(source):
    spec = importlib.util.spec_from_loader('replay_under_test', loader=None)
    m = importlib.util.module_from_spec(spec)
    exec(compile(source, str(REPLAY), 'exec'), m.__dict__)
    return m


r = load(REPLAY.read_text())
NONE32, VALUE = 0xffffffff, 0xf7c4_5346
MOVZ, MOVK = 0x52800000 | (VALUE & 0xffff) << 5 | 5, 0x72a00000 | (VALUE >> 16) << 5 | 5   # w5
ADD = 0x91000421                                                                            # add x1, x1, #1


def cbz(at, to):
    return 0x34000001 | ((to - at) // 4 & 0x7ffff) << 5                                     # cbz w1, to


def reply(words, move_at, tail_at):
    """A --serve reply whose code is `words` (word 0 the offset of FEX's tail, set here), the tail at `tail_at` with one
    RIP entry (host +4, guest +1), one guest-RIP move of w5 at `move_at`, one PC entry at 4."""
    code = [tail_at] + words[1:]
    code += [0] * (tail_at // 4 - len(code))
    body = bytearray(b''.join(struct.pack('<I', w) for w in code))
    tail = struct.pack('<QQQIIIB', 0, VALUE - 6, 6, 1, 40, 0, 0).ljust(40, b'\0') + b'\x00'
    body += tail.ljust(48, b'\0')
    struct.pack_into('<Q', body, tail_at, len(body))
    pcs = struct.pack('<IIB3x', 4, 0, 0)
    relocs = struct.pack('<IBBBBQ', move_at, 3, 5, 0, 0, VALUE)
    h = bytearray(128)
    h[:8] = r.MAGIC
    end = max(i for i, w in enumerate(code) if w) * 4 + 4
    for o, v in ((40, 128), (44, len(body)), (48, 4), (52, NONE32), (56, end), (64, 128 + len(body)), (68, 0),
                 (72, 128 + len(body)), (76, 1), (80, 128 + len(body) + 12), (84, 1)):
        struct.pack_into('<I', h, o, v)
    struct.pack_into('<I', h, 16, 128 + len(body) + len(pcs) + len(relocs))
    obj = bytes(h) + bytes(body) + pcs + relocs
    json = b'{"status":"ok"}'
    return struct.pack('<iIIII', 0, len(json), len(obj), 6, 0) + json + obj


# OLD: cbz over the two-word move to the add at 16; NEW: the move three words, the add at 20.
OLD = reply([0, cbz(4, 16), MOVZ, MOVK, ADD], 8, 24)
NEW = reply([0, cbz(4, 20), MOVZ, MOVK, r.NOP, ADD], 8, 24)
STALE = reply([0, cbz(4, 16), MOVZ, MOVK, r.NOP, ADD], 8, 24)   # NEW with OLD's cbz word: its target is the nop


class OnlyMoves(unittest.TestCase):
    def test_the_twin_differs_only_by_its_move(self):
        self.assertIsNone(r.only_moves(OLD, NEW))
        self.assertIsNone(r.only_moves(NEW, NEW))

    def test_a_branch_over_a_move_must_move_its_target(self):
        self.assertIn('the code differs at +0x4', r.only_moves(OLD, STALE))
        # The rule it replaced (a PC-relative word checked only when its words differ) passes it.
        old_rule = REPLAY.read_text().replace('        if wa != wb or pa_ is not None:\n', '        if wa != wb:\n')
        self.assertNotEqual(old_rule, REPLAY.read_text())
        self.assertIsNone(load(old_rule).only_moves(OLD, STALE))

    def test_other_changes_are_reported(self):
        unpadded = reply([0, cbz(4, 20), MOVZ, MOVK, 0xaa0003e0, ADD], 8, 24)    # mov x0, x0 for the nop
        other = reply([0, cbz(4, 20), MOVZ, MOVK ^ 1 << 5, r.NOP, ADD], 8, 24)  # another value
        word = reply([0, cbz(4, 20), MOVZ, MOVK, r.NOP, ADD ^ 1 << 10], 8, 24)  # add #2
        for bad in (unpadded, other, word):
            self.assertIsNotNone(r.only_moves(OLD, bad))
        for k, m in enumerate(r.mutations(NEW)):
            self.assertIsNotNone(r.only_moves(OLD, m), k)


def versioned(reply_bytes, version, pc=None):
    """`reply_bytes` (one of reply()'s) with object version `version`, and its one PC-table entry set to `pc`, or (version 5)
    without the table: header words +72/+76 zero, the relocations at the table's place."""
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    at = 20 + u32(reply_bytes, 4)
    o = bytearray(reply_bytes[at:])
    struct.pack_into('<I', o, 8, version)
    po = u32(o, 72)
    if pc is not None:
        struct.pack_into('<II', o, po, *pc)
    else:
        o = o[:po] + o[po + 12:]
        struct.pack_into('<III', o, 72, 0, 0, po); struct.pack_into('<I', o, 16, len(o))
    head = bytearray(reply_bytes[:at]); struct.pack_into('<I', head, 8, len(o))
    return bytes(head) + bytes(o)


class WithoutPcTable(unittest.TestCase):
    # reply()'s tail holds one RIP entry, the byte 0x00: native +4, guest +1.
    def test_the_table_of_the_stream_is_dropped(self):
        self.assertEqual(r.without_pc_table(versioned(OLD, 4, (4, 1))), versioned(OLD, 5))

    def test_other_replies_are_left_as_they_are(self):
        for other in (versioned(OLD, 4, (4, 0)), versioned(OLD, 4, (8, 1)), versioned(OLD, 5), versioned(OLD, 3, (4, 1))):
            self.assertEqual(r.without_pc_table(other), other)
        self.assertNotEqual(r.without_pc_table(versioned(OLD, 4, (4, 0))), versioned(OLD, 5))


def v6_reply(version, bitness=64, *, stops_offset=0, stops_count=0, span_lo=0, settings=0, patch_obj=None, patch_head=None):
    """A 64-bit (by default) version-5/6 reply without a PC table, for testing `with_v6_version`."""
    base = bytearray(versioned(OLD, version))
    at = 20 + struct.unpack_from('<I', base, 4)[0]
    struct.pack_into('<I', base, at + 20, bitness)
    struct.pack_into('<II', base, at + 72, stops_offset, stops_count)
    base[at + 111] = settings
    struct.pack_into('<H', base, at + 122, span_lo)
    if patch_obj is not None:
        off, val = patch_obj
        struct.pack_into('<I', base, at + off, val)
    if patch_head is not None:
        off, val = patch_head
        struct.pack_into('<I', base, off, val)
    return bytes(base)


class WithV6Version(unittest.TestCase):
    def test_v5_to_v6_64bit_non_region_is_normalized(self):
        v5, v6 = v6_reply(5), v6_reply(6)
        self.assertNotEqual(v5, v6)
        self.assertEqual(r.with_v6_version(v5, v6), v6)

    def test_non_version_or_region_diffs_are_rejected(self):
        v5, v6 = v6_reply(5), v6_reply(6)
        cases = [
            ('non-version header word (+32 guest_bytes)', v5, v6_reply(6, patch_obj=(32, 99))),
            ('non-version header word (+112 feature_bits)', v5, v6_reply(6, patch_obj=(112, 1))),
            ('code word differs', v5, v6_reply(6, patch_obj=(128 + 4, 0xdeadbeef))),
            ('head args_read differs', v5, v6_reply(6, patch_head=(16, 1))),
            ('NEW stops_offset nonzero', v5, v6_reply(6, stops_offset=128)),
            ('NEW stops_count nonzero', v5, v6_reply(6, stops_count=1)),
            ('NEW span_lo nonzero', v5, v6_reply(6, span_lo=16)),
            ('NEW SETTING_REGION set', v5, v6_reply(6, settings=r.SETTING_REGION)),
            ('OLD stops_offset nonzero', v6_reply(5, stops_offset=128), v6_reply(6, stops_offset=128)),
            ('OLD stops_count nonzero', v6_reply(5, stops_count=1), v6_reply(6, stops_count=1)),
            ('OLD span_lo nonzero', v6_reply(5, span_lo=16), v6_reply(6, span_lo=16)),
            ('OLD SETTING_REGION set', v6_reply(5, settings=r.SETTING_REGION), v6_reply(6, settings=r.SETTING_REGION)),
            ('32-bit bitness', v6_reply(5, bitness=32), v6_reply(6, bitness=32)),
            ('OLD version 4', v6_reply(4), v6),
            ('NEW version 7', v5, v6_reply(7)),
        ]
        for label, old, new in cases:
            with self.subTest(label):
                res = r.with_v6_version(old, new)
                self.assertEqual(res, old)
                self.assertNotEqual(res, new)
        # Same-version replies are returned unchanged.
        self.assertEqual(r.with_v6_version(v5, v5), v5)
        self.assertEqual(r.with_v6_version(v6, v6), v6)


class NoIntendedDifference(unittest.TestCase):
    """The 64-bit replies must be identical (but for the two version normalizations above): no filter excuses a form of
    difference, so a reply that differs in one word, or only in the args a compiler read, fails the replay."""

    def replay(self, old, new):
        record = struct.pack('<II', 4, 0)
        with tempfile.TemporaryDirectory() as d:
            stream = pathlib.Path(d) / 'stream'
            stream.write_bytes(record)
            replies = {'old': old, 'new': new}
            with mock.patch.object(r, 'serve', lambda fexc: mock.Mock(which=fexc)), \
                    mock.patch.object(r, 'answer', lambda p, rec: replies[p.which]), \
                    contextlib.redirect_stdout(io.StringIO()):
                return r.compare(types.SimpleNamespace(fexc='new', old='old', old32=None, program32=None), stream)

    def test_identical_replies_pass_and_any_difference_fails(self):
        v5 = versioned(OLD, 5)
        self.assertEqual(self.replay(v5, v5), 0)
        flipped = bytearray(v5); flipped[-20] ^= 1
        args_read = bytearray(v5); args_read[17] ^= 4   # FEXC_ARG_BULK, bit 10
        for new in (bytes(flipped), bytes(args_read)):
            self.assertEqual(self.replay(v5, new), 1)


if __name__ == '__main__':
    unittest.main()
