import copy
import json
import pathlib
import types

from testkit import paths
from testkit.harness import programs

FIX = paths.repo_root() / 'fixtures' / 'slice1'


def programs_json() -> pathlib.Path:
    """fixtures/slice1/programs.json is generated and git-ignored: a fresh checkout has none, so take the framework's
    build of the same corpus (gen_slice1.py at its default seed, the manifest's 20261026)."""
    f = FIX / 'programs.json'
    if f.exists(): return f
    from testkit import inputs
    return inputs.corpus('gen_slice1.py')


def load():
    ps = json.loads(programs_json().read_text())['programs']
    ex = {r['name']: r for r in json.loads((FIX / 'expected.json').read_text())['results']}
    return [(p, ex[p['name']]) for p in ps if p['name'] in ex]


def as_vm(result):
    q = result['qemu']
    ref, _ = programs._ref()
    return {'gpr': [ref.num(x) for x in q['gpr']], 'rflags': ref.num(q['rflags']), 'rip': ref.num(q['rip']), 'memory': q['memory']}


def test_normalize_matches_compare():
    import pytest
    if not (FIX / 'expected.json').exists():
        pytest.skip('needs fixtures/slice1/expected.json: QEMU results kept only where they were generated (git-ignored)')
    ref, _ = programs._ref()
    pairs = load()
    assert len(pairs) > 40
    for p, res in pairs:
        assert programs.mask_of(p) == ref.num(res['rflags_compare_mask']), p['name']
        vm = as_vm(res)
        assert ref.compare(res, vm['gpr'], vm['rflags'], vm['rip'], vm['memory']) == []
        assert programs.answer(p, res['qemu']) == programs.answer(p, vm)
        undefined = ~programs.mask_of(p) & 0x8d5           # CF PF AF ZF SF OF: flip one the program leaves undefined
        if undefined:
            bit = undefined & -undefined
            v2 = dict(vm, rflags=vm['rflags'] ^ bit)
            assert ref.compare(res, v2['gpr'], v2['rflags'], v2['rip'], v2['memory']) == []
            assert programs.answer(p, v2) == programs.answer(p, vm)
        v3 = copy.deepcopy(vm); v3['gpr'][3] ^= 1
        assert ref.compare(res, v3['gpr'], v3['rflags'], v3['rip'], v3['memory']) != []
        assert programs.answer(p, v3) != programs.answer(p, vm)


def test_corpus_hash_ignores_header():
    ps = json.loads(programs_json().read_text())['programs']
    assert programs.corpus_hash(ps) == programs.corpus_hash(copy.deepcopy(ps))
    ps2 = copy.deepcopy(ps); ps2[0]['code'] = ps2[0]['code'][:-2] + '90'
    assert programs.corpus_hash(ps2) != programs.corpus_hash(ps)


def test_rules_exclude_tagged_fast_no_afp():
    import sys
    from testkit import family
    paths.use_test_scripts()
    import fp_deviations
    fam = family.load(paths.repo_root() / 'tests' / 'fp' / 'family.toml')
    vs = {v.id: v for v in family.expand(fam.suite('i8'))}
    tags = fp_deviations.corpus_deviations('i8-corpus-20261030-01')
    tagged = sorted(tags)[0]
    fast_off = next(i for i, v in vs.items() if 'afp=False' in i and 'fp=fast' in i)
    acc_off = next(i for i, v in vs.items() if 'afp=False' in i and 'fp=accurate' in i)
    fast_on = next(i for i, v in vs.items() if 'afp=True' in i and 'fp=fast' in i)
    assert fam.rules('i8', tagged, vs[fast_off], {'afp': 'hidden'}) == '+'.join(tags[tagged]['classes'])
    assert fam.rules('i8', tagged, vs[acc_off], {'afp': 'real'}) is None
    assert fam.rules('i8', tagged, vs[fast_on], {'afp': 'real'}) is None
    untagged = next(n for n in ('i8-addr-00', 'i8-addr-01', 'i8-addr-02') if n not in tags)
    assert fam.rules('i8', untagged, vs[fast_off], {'afp': 'real'}) is None


def _host(tmp_path):
    """A stand-in natemu-host: records its argv, reports nothing it ran."""
    import sys
    h = tmp_path / 'natemu-host'
    h.write_text(f'#!{sys.executable}\nimport json, pathlib, sys\n'
                 'pathlib.Path(sys.argv[0] + ".argv").write_text(json.dumps(sys.argv[1:]))\nsys.exit(3)\n')
    h.chmod(0o755)
    return types.SimpleNamespace(host=h, runtime=tmp_path / 'rt', key='k', entry=tmp_path)


def test_programs_passes_the_fp_mode(tmp_path, monkeypatch):
    """run-program gets the FP mode as a natemu-host --set word, before its runtime, and nothing it does not read."""
    import program_judge
    from testkit import family, launch, settings
    n = _host(tmp_path)
    monkeypatch.setattr(program_judge, 'description', lambda p: 'program')
    vm = programs.Programs._run_natemu(n, tmp_path / 'fexc', {'name': 'p'}, launch.sets(settings.flat(programs.Programs.settings(
        family.Variant((('engine.fp', 'accurate'),)))[0])),
                                       tmp_path / 'w', None)
    assert vm.startswith('natemu-host exit 3')
    argv = json.loads((tmp_path / 'natemu-host.argv').read_text())
    assert argv[:4] == ['--set', 'engine.fp=accurate', str(tmp_path / 'rt'), 'run-program']


def test_hidden_feature_and_set_reach_run_program(tmp_path, monkeypatch):
    """A host.afp = false variant on a Mac with AFP: every run-program of the batch hides AFP (the placement's setting),
    or the variant would pass while running with AFP. A run's `--set` reaches it too, and takes no stored result."""
    from testkit import family, lock, settings
    p = {'name': 'p1'}
    monkeypatch.setattr(programs, 'build_input', lambda fam, name: (tmp_path, [p]))
    monkeypatch.setattr(programs, 'corpus_hash', lambda ps: 'h')
    monkeypatch.setattr(lock, 'read', lambda fam: {'suite': {'s': {'input': 'h', 'cases': {'p1': 'want'}}}})
    n = _host(tmp_path)
    monkeypatch.setattr(programs.artifacts, 'natemu', lambda: n)
    monkeypatch.setattr(programs.artifacts, 'fexc', lambda: tmp_path / 'fexc')
    seen = []
    monkeypatch.setattr(programs.Programs, '_run_natemu', staticmethod(lambda n, fexc, p, sets, work, mb: (seen.append(sets), 'x')[1]))
    suite = types.SimpleNamespace(name='s', input='i', judge=None)
    place = family.Placement(True, (('debug.translation.hide_features', ('afp',)),), (('afp', 'hidden'),))
    it = types.SimpleNamespace(fam=None, suite=suite, case='p1', nodeid='p1', place=place,
                               variant=family.Variant((('engine.fp', 'fast'), ('host.afp', False))))
    res = programs.HARNESS.run([it], types.SimpleNamespace(getoption=lambda o: o == 'fresh'))
    assert res['p1'].outcome == 'failed'
    assert seen == [['--set', 'engine.fp=fast', '--set', 'debug.translation.hide_features=afp']]
    monkeypatch.setattr(programs.Programs, '_reused', staticmethod(lambda key: b'stored'))
    config = types.SimpleNamespace(getoption=lambda o: False)
    programs.HARNESS.run([it], config); assert len(seen) == 1                     # as shipped: the stored result
    monkeypatch.setattr(settings, 'RUN', (settings.parse_set('debug.pcid.slots=2'),))
    programs.HARNESS.run([it], config); assert seen[1:] == [[*seen[0], '--set', 'debug.pcid.slots=2']]
