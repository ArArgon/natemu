"""The switch report must fail closed on the wrong workload or a partial profile."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402
import pytest
import switch_report as sr


def test_work():
    text = 'NATEMU-BENCH-SWITCH pti=0\n'
    for suffix in ('', '2'):
        text += f'NATEMU-BENCH-START{suffix} bench=switch jobs=1 cpus=1\n'
        for k in sr.ROWS:
            n = 524288 if k == 'getpid0' else 65536
            text += f'NATEMU-BENCH-OUTPUT switch {k} {n} {n * 1000} {n}\n'
        text += f'NATEMU-BENCH-END{suffix} bench=switch jobs=1 rc=0 guest_s=1\nNATEMU-BENCH-VERIFY{suffix} ok\n'
    assert sr.rows(text, False, 1)[1]['process64']['ns_per_op'] == 1000
    for old, new in [('pti=0', 'pti=1'), ('cpus=1', 'cpus=4'), ('process2 ', 'thread2 '),
                     (' 65536 ', ' 65535 '), (' 65536\n', ' 0\n'), ('VERIFY2 ok', 'VERIFY2 FAIL')]:
        with pytest.raises(ValueError):
            sr.rows(text.replace(old, new), False, 1)


def test_profile(tmp_path):
    (tmp_path / 'switch.markers.tsv').write_text('0\tNATEMU-BENCH-SWITCH begin x\n'
                                                 '1240000000\tNATEMU-BENCH-SWITCH end x\n')
    row = dict(ns=1000000000, ops=10)
    names = sr.bucket_names()
    z = [0] * len(names)
    def line(tag, t, values):
        return f'{tag} {t} ' + ' '.join(map(str, values)) + '\n'
    text = line('snap', 25000000, z) + line('snapc', 25000000, [0]*4 + z)
    text += line('snap', 1160000000, [0, 1000000000, 0, 135000000] + z[4:])
    hits = [dict(guest=30, link=20, miss=10, system=20, shadow=5).get(k, 0) for k in names]
    text += line('snapc', 1160000000, [10, 0, 0, 0] + hits)
    f = tmp_path / 'switch.perf'
    f.write_text(text)
    sr.profile(tmp_path, [dict(x=row)], 1)
    assert row['exits_per_op'] == 3 and row['busy_s'] == 1 and row['counts']['cr3_loads'] == 10
    f.write_text(text.replace('snapc 1160000000', 'snapc 800000000'))
    with pytest.raises(ValueError, match='stale'):
        sr.profile(tmp_path, [dict(x=row)], 1)
