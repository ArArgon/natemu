#!/usr/bin/env python3
"""PIC study stage 2: the page-base slot (natemu_abi frame::PAGE_BASE) has exactly the design's two writers: the resident's
entry into a position-independent block (`enter`, one store) and the block's own full entry (`pic::STORE_BASE`, which only
`pic::rewrite` puts in code and `pic::proved` requires as the one store it adds)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib, re, unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]


class SlotWriters(unittest.TestCase):
    def test_resident_writes_the_slot_once_in_enter(self):
        writes = []
        for f in sorted((ROOT / 'crates/runtime/src').rglob('*.rs')):
            text = f.read_text()
            for m in re.finditer(r'PAGE_BASE as usize\)\s*\.(\w+)\(', text):
                if m.group(1).startswith('write'):
                    fn = re.findall(r'\nunsafe fn (\w+)|\nfn (\w+)', text[:m.start()])[-1]
                    writes.append((f.name, ''.join(fn)))
        self.assertEqual(writes, [('execution.rs', 'try_enter')])

    def test_store_base_only_from_the_rewrite(self):
        code = lambda f: '\n'.join(l for l in f.read_text().splitlines() if not l.strip().startswith('//'))
        users = {f.relative_to(ROOT).as_posix() for f in (ROOT / 'crates').rglob('*.rs') if 'STORE_BASE' in code(f)}
        self.assertEqual(
            users,
            {
                'crates/abi/src/execution.rs',  # Block::logical_word (read-only reconstruction of deduplicated split PIC word 0)
                'crates/abi/src/pic.rs',
                'crates/abi/src/tier0/emit.rs',
                'crates/abi/src/tier0/tests.rs',
                'crates/runtime/src/cache.rs',
            },
        )
        exec_rs = code(ROOT / 'crates/abi/src/execution.rs')
        exec_uses = [m.start() for m in re.finditer(r'STORE_BASE', exec_rs)]
        exec_fns = {re.findall(r'\n\s*(?:pub )?fn (\w+)', exec_rs[:u])[-1] for u in exec_uses}
        self.assertEqual(exec_fns, {'logical_word'})
        pic = code(ROOT / 'crates/abi/src/pic.rs')
        body = pic[:pic.index('#[cfg(test)]\nmod tests')]
        uses = [m.start() for m in re.finditer(r'STORE_BASE', body)]
        fns = {re.findall(r'\npub (?:const )?fn (\w+)|\npub const (\w+)', body[:u + 10])[-1] for u in uses}
        self.assertEqual({''.join(f) for f in fns}, {'STORE_BASE', 'rewrite_words', 'proved'})
        emit_rs = code(ROOT / 'crates/abi/src/tier0/emit.rs')
        emit_uses = [m.start() for m in re.finditer(r'STORE_BASE', emit_rs)]
        emit_fns = {re.findall(r'\n    fn (\w+)', emit_rs[:u])[-1] for u in emit_uses}
        self.assertEqual(emit_fns, {'emit_all'})
        cache_rs = code(ROOT / 'crates/runtime/src/cache.rs')
        cache_uses = [m.start() for m in re.finditer(r'STORE_BASE', cache_rs)]
        cache_fns = {re.findall(r'\n(?:pub )?fn (\w+)', cache_rs[:u])[-1] for u in cache_uses}
        self.assertEqual(cache_fns, {'split_in_place'})


if __name__ == '__main__':
    unittest.main()
