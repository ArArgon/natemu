"""Accurate-FP plan chunk 0: the deviation registry, docs/design/floating-point.md's list of it, the judging rule, and each runner's no-VM self-check."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, os, pathlib, re, sys, unittest
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools')); sys.path.insert(0, str(ROOT / 'tools/reference'))
import fp_deviations as dev, program_judge, ref


def corpus_key(programs):
    """The predictions' key of a corpus: the name of the folder `programs` is in, as given (a symlinked corpus folder keeps its
    name: resolving it would give the link target's)."""
    return pathlib.Path(os.path.abspath(programs)).parent.name


def self_check(programs, expected):
    """No VM: the corpus judging rule on synthetic reports of a corpus (`programs`, `expected` as the arguments of a run). A program
    tagged in the predictions is judged against the model's state: the documented state is `deviated`, the exact (QEMU) one fails, a
    different wrong one fails, and the M4 (afp true), accurate mode and a report that does not say judge it exactly; an untagged
    program passes exactly and fails with one byte changed (a deviated state is no excuse)."""
    sys.path.insert(0, str(ROOT / 'tools/models/afp_fp'))
    import predict
    tags = dev.corpus_deviations(corpus_key(programs))
    progs = {p['name']: p for p in json.loads(programs.read_text())['programs']}
    exp = {r['name']: r for r in json.loads(expected.read_text())['results']}
    if not tags: sys.exit(f'{programs.parent.name}: no tagged programs in the predictions (nothing to check)')
    stale = sorted(set(tags) - set(progs))
    if stale: sys.exit(f'program_judge self-check FAILED: the predictions tag programs this corpus does not have (stale: '
                       f'rerun tools/models/afp_fp/predict.py): {stale[:5]}')
    def report(p, gpr, rflags, rip, memory, **extra):
        pages = {}
        for addr, size in [(ref.num(p['rip']), len(p['code']) // 2)] + [(ref.num(m['addr']), len(m['data']) // 2) for m in memory]:
            for va in range(addr & ~4095, addr + size, 4096): pages[va] = {'va': hex(va), 'accessed': True, 'dirty': True}
        return {'stop': 'reached', 'reason': '', 'gpr': [hex(v) for v in gpr], 'rflags': hex(rflags), 'rip': hex(rip), 'memory': memory,
                'pages': list(pages.values()), 'afp': False, 'fp': 'fast', **extra}
    def exact(n):
        q = exp[n]['qemu']
        return report(progs[n], [ref.num(v) for v in q['gpr']], ref.num(q['rflags']), ref.num(q['rip']), q['memory'])
    def model(n):
        gpr, fl, mem = predict.state(progs[n], predict.FAST)
        return report(progs[n], gpr, fl, ref.num(exp[n]['qemu']['rip']), [{'addr': hex(a), 'data': d.hex()} for a, d in mem])
    def judge(n, vm, **extra): return program_judge.evaluate(progs[n], exp[n], {**vm, **extra}, tags.get(n))[0]
    def need(cond, what):
        if not cond: sys.exit(f'program_judge self-check FAILED: {what}')
    n = next(n for n in tags if n in progs)
    dm, ex = model(n), exact(n)
    need(judge(n, dm) == 'deviated', f'{n}: the predicted deviated state is not accepted')
    need(judge(n, ex) == 'fail', f'{n}: a tagged program that comes out exact passes')
    wrong = {**dm, 'gpr': [hex(int(dm['gpr'][0], 0) ^ 1)] + dm['gpr'][1:]}
    need(judge(n, wrong) == 'fail', f'{n}: a different wrong result passes')
    m0 = dm['memory'][0]; flipped = bytes.fromhex(m0['data']); flipped = bytes([flipped[0] ^ 1]) + flipped[1:]
    need(judge(n, {**dm, 'memory': [{**m0, 'data': flipped.hex()}] + dm['memory'][1:]}) == 'fail', f'{n}: a changed memory byte passes')
    for extra in ({'afp': True}, {'fp': 'accurate'}, {'afp': None}, {'afp': True, 'fp': 'accurate'}):
        need(judge(n, dm, **extra) == 'fail' and judge(n, ex, **extra) == 'match', f'{n}: strict judging broken for {extra}')
    u = next(n for n in progs if n not in tags)
    need(judge(u, exact(u)) == 'match', f'{u}: an untagged exact program fails')
    bad = {**exact(u), 'gpr': [hex(int(exact(u)['gpr'][0], 0) ^ 1)] + exact(u)['gpr'][1:]}
    need(judge(u, bad) == 'fail', f'{u}: an untagged failure passes')
    need(judge(u, model(n)) == 'fail', 'an untagged program accepts another program\'s deviated state')
    print(f'program_judge self-check: ok ({programs.parent.name}: {sum(n in progs for n in tags)} tagged programs; {n} used)')


def readme_list():   # (the list moved from the README to docs/design/floating-point.md)
    text = (ROOT / 'docs/design/floating-point.md').read_text()
    body = text.split('## Fast mode on a Mac without FEAT_AFP\n', 1)[1].split('\n#', 1)[0]
    return dict(re.findall(r'^- `([a-z0-9-]+)`: (.*)$', body, re.M))


class Registry(unittest.TestCase):
    def test_readme_lists_the_same_classes_with_the_same_descriptions(self):
        readme = readme_list()
        self.assertEqual(sorted(readme), sorted(dev.CLASSES))
        for name, (_, description, _) in dev.CLASSES.items():
            self.assertEqual(readme[name].rstrip('.'), description, name)

    def test_the_page_names_every_other_x87_deviation(self):
        text = (ROOT / 'docs/design/floating-point.md').read_text()
        for name in dev.X87_OTHER: self.assertIn(f'`{name}`', text, name)
        self.assertFalse(set(dev.X87_OTHER) & set(dev.CLASSES))

    def test_the_x87_rule(self):
        m2, m4, acc = {'afp': False, 'fp': 'fast'}, {'afp': True, 'fp': 'fast'}, {'afp': False, 'fp': 'accurate'}
        v = lambda r, exact, deviated: dev.x87_verdict('masked-x87-de', r, exact, deviated)[0]
        self.assertEqual(v(m2, ['fsw'], []), 'deviated')
        self.assertEqual(v(m2, [], ['fsw']), 'fail')         # tagged but exact
        self.assertEqual(v(m2, ['fsw'], ['fsw']), 'fail')    # another wrong result
        for r in (m4, acc, {}):
            self.assertEqual(v(r, [], ['fsw']), 'ok')
            self.assertEqual(v(r, ['fsw'], []), 'fail')      # the deviated result where the case is judged exactly
        self.assertEqual(dev.x87_verdict(None, m2, [], ['x']), ('ok', []))

    def test_every_tagged_corpus_program_names_a_registered_class(self):
        for corpus, progs in json.loads(dev.PREDICTIONS.read_text()).items():
            for name, entry in progs.items():
                self.assertTrue(entry['classes'] and set(entry['classes']) <= set(dev.CLASSES), (corpus, name))
        # i8 and i8b are listed apart: their names repeat
        self.assertEqual(sorted(json.loads(dev.PREDICTIONS.read_text())), ['i8-corpus-20261030-01', 'i8-corpus-20261030-02'])


class Rule(unittest.TestCase):
    M2, M4 = {'afp': False, 'fp': 'fast'}, {'afp': True, 'fp': 'fast'}

    def test_the_rule_applies_only_to_a_host_without_afp_in_fast_mode(self):
        self.assertTrue(dev.applies(self.M2))
        for r in (self.M4, {'afp': False, 'fp': 'accurate'}, {'afp': True, 'fp': 'accurate'}, {}, {'afp': False}, {'fp': 'fast'}):
            self.assertFalse(dev.applies(r), r)

    def test_tags_are_derived(self):
        t = lambda start, want, simd=True: dev.tag_mxcsr(simd, start, want)
        self.assertEqual(t(0x1f80, 0x1f82), 'masked-sse-de')
        self.assertIsNone(t(0x1f80, 0x1f80))                 # DE not expected
        self.assertIsNone(t(0x1e80, 0x1e82))                 # DE unmasked: exact in fast mode
        self.assertIsNone(t(0x1f82, 0x1f82))                 # DE preset: DE missing would hide a bug that clears the sticky flag
        self.assertIsNone(t(0x1f80, 0x1f82, simd=False))
        self.assertIsNone(t(0x1f80, (0x1f82, 0x1f83)))       # alternatives are never tagged

    def test_mutations(self):
        t, u = dev.make_mx(0x1f80, 0x1fa2), dev.make_mx(0x1f80, 0x1fa0)
        dev.self_check(t, u, 'unit')
        v = lambda mx, r, got: dev.mxcsr_verdict(mx, r, got)[0]
        self.assertEqual(v(t, self.M2, 0x1fa0), 'deviated')
        self.assertEqual(v(t, self.M2, 0x1fa2), 'fail')      # tagged but exact
        self.assertEqual(v(t, self.M2, 0x1fa3), 'fail')      # an extra flag
        self.assertEqual(v(t, self.M2, 0x1f82), 'fail')      # a different wrong result (a cleared PE)
        self.assertEqual(v(t, self.M2, 0x1f80 | 2), 'fail')  # DE and a cleared PE
        self.assertEqual(v(u, self.M2, 0x1fa0), 'ok')
        self.assertEqual(v(u, self.M2, 0x1fa2), 'fail')      # an untagged failure
        self.assertEqual(v(t, self.M4, 0x1fa2), 'ok')        # the M4 judges strictly
        self.assertEqual(v(t, self.M4, 0x1fa0), 'fail')

    def test_counts_line(self):
        c = dev.Counts()
        for k in ['ok'] * 396 + ['deviated'] * 21:
            c.add(k, 'masked-sse-de')
        self.assertEqual(c.line(), '417 cases, 396 as expected, 0 not, 21 deviated as documented (masked-sse-de)')


class Runners(unittest.TestCase):
    def test_i5a_de(self):
        import run_i5a_de
        run_i5a_de.self_check()

    def test_i5c(self):
        import run_i5c
        run_i5c.self_check()

    def test_i8_faults(self):
        import run_i8_faults
        run_i8_faults.self_check()

    def test_corpora(self):
        """The corpora as gen_i8.py makes them now (the fp family's inputs i8 and i8b, once per version of the generator), in folders
        named by the predictions' keys, with answers from the model's QEMU rules (they reproduce every QEMU answer: predict.py
        checks it): no raw-results folder is read."""
        import shutil, tempfile
        sys.path.insert(0, str(ROOT / 'tools/models/afp_fp'))
        import predict
        from testkit import family
        from testkit.harness.programs import build_input
        fam = family.load(ROOT / 'tests/fp/family.toml')
        if not shutil.which('clang'): self.skipTest('no clang: gen_i8.py assembles the i8 corpora with it')
        with tempfile.TemporaryDirectory() as tmp:
            for name, key in predict.CORPORA.items():
                self.assertEqual(list(fam.inputs[name].args), predict.GENERATE[key])
                (programs := pathlib.Path(tmp) / key / 'programs.json').parent.mkdir()
                shutil.copyfile(build_input(fam, name)[0] / 'programs.json', programs)
                expected = programs.parent / 'expected.json'
                expected.write_text(json.dumps({'results': [predict.model_result(p) for p in json.loads(programs.read_text())['programs']]}))
                self_check(programs, expected)


if __name__ == '__main__': unittest.main()

