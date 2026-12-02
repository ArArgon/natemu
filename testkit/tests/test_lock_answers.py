import json
import sys

from testkit import cli, family, lock, paths

sys.path.insert(0, str(paths.repo_root() / 'tools' / 'reference'))
import answers  # noqa: E402

FAMILY = '''[family]
name = "f"
[[suite]]
name = "f"
kind = "judged"
harness = "runner"
[suite.cases.c1]
argv = ["tools/run_x.py"]
'''


def entry(key, sha, value=None, provisional=False):
    return json.dumps({'key': key, 'sha256': sha, 'value': value, 'aux': {'mask': 2261},
                       'repro': {'supplier': 'qemu-user', 'pin': 'p', 'args': ['-cpu', 'max']},
                       **({'provisional': True} if provisional else {})})


def test_seed_logs_round_trip_into_the_family_lock(tmp_path):
    d = tmp_path / 'tests' / 'f'; d.mkdir(parents=True); (d / 'family.toml').write_text(FAMILY)
    fam = family.load(d / 'family.toml')
    runs = []
    for n, prov in (('r1', 'aa'), ('r2', 'bb')):          # the provisional answer differs between the two seeds
        a = tmp_path / n / 'answers'; a.mkdir(parents=True)
        (a / 'c1.jsonl').write_text('\n'.join([entry('k/one', '11', '{"x":1}'), entry('k/prov', prov, provisional=True)]) + '\n')
        (a / 'other.jsonl').write_text(entry('k/elsewhere', '22') + '\n')       # a case of another family: ignored
        runs.append(str(tmp_path / n))
    assert cli.lock_answers(fam, runs) == 0
    got = answers.read_lock(str(lock.path_of(fam)))
    assert set(got) == {'k/one'}
    assert got['k/one'].sha256 == '11' and got['k/one'].value == '{"x":1}' and got['k/one'].aux == {'mask': 2261}
    assert got['k/one'].repro == {'supplier': 'qemu-user', 'pin': 'p', 'args': ['-cpu', 'max']}   # stored once, expanded
    raw = lock.read(fam)
    assert len(raw['repro']) == 1 and raw['answers']['k/one']['repro'] == next(iter(raw['repro']))
    (tmp_path / 'r3' / 'answers').mkdir(parents=True)
    (tmp_path / 'r3' / 'answers' / 'c1.jsonl').write_text(entry('k/one', '99') + '\n')
    assert cli.lock_answers(fam, [str(tmp_path / 'r3')]) == 1                    # a changed answer is refused
    assert answers.read_lock(str(lock.path_of(fam)))['k/one'].sha256 == '11'


def test_crosscheck_take_from_seeding_runs(tmp_path, monkeypatch):
    """crosscheck.py take --from-run: the keys the seeding runs recorded (not their # and / derivations) leave the lock
    for crosscheck/<row>.json, which keeps the older rows."""
    import crosscheck
    d = tmp_path / 'tests' / 'f'; d.mkdir(parents=True); (d / 'family.toml').write_text(FAMILY)
    fam = family.load(d / 'family.toml')
    a = tmp_path / 'r1' / 'answers'; a.mkdir(parents=True)
    (a / 'c1.jsonl').write_text('\n'.join([entry('k1', '11'), entry('k1#exit', '33'), entry('k2', '22')]) + '\n')
    (a / 'other.jsonl').write_text(entry('k9', '99') + '\n')
    assert crosscheck.keys_of_runs(str(d), [str(tmp_path / 'r1')]) == ['k1', 'k2']
    assert cli.lock_answers(fam, [str(tmp_path / 'r1')]) == 0
    monkeypatch.setattr(crosscheck, 'DIR', tmp_path / 'cc')
    (tmp_path / 'cc').mkdir()
    (tmp_path / 'cc' / 'row.json').write_text(json.dumps({'pin': 'p', 'answers': {'old': 'ff'}}))
    crosscheck.take(str(d), 'row', crosscheck.keys_of_runs(str(d), [str(tmp_path / 'r1')]))
    assert json.loads((tmp_path / 'cc' / 'row.json').read_text())['answers'] == {'k1': '11', 'k2': '22', 'old': 'ff'}
    assert not lock.read(fam).get('answers')                      # k1, k1#exit and k2 left the lock
