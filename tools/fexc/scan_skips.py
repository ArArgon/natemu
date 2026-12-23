"""Scan for conditional control flow inside ONE guest instruction's native range that can skip a recorded access site.

A site is skippable if, in the same guest instruction (PC-table entry range), a forward branch before the site targets
an offset after the site. The check is on the emitted code, so it holds for whatever FEX generated.

Run by the framework (tests/static/fexc_skips.py): scans a matrix of memory-operand forms and the 64 fixture programs under
slice1.
"""
import json, os, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import access_sites  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parents[1])); from raw_root import RAW_ROOT  # noqa: E402
from access_sites import skips
from memory_forms import matrix
FEXC = os.environ.get('FEXC', str(RAW_ROOT / 'fexc-native-20261026-01/series20/obj/fexc'))


def run(hexs, rip=0x102000, *extra):
    r = subprocess.run([FEXC, '--profile', 'slice1', '--hex', hexs, '--rip', hex(rip), *extra], capture_output=True, text=True, timeout=60)
    return json.loads(r.stdout)


def scan():
    """(cut {name: end reason}, problems {name: first finding}, fixtures scanned)."""
    bad, cut = {}, {}
    with tempfile.TemporaryDirectory() as t:
        tmp = Path(t)
        for name, h in matrix().items():
            d = run(h)
            if d['status'] != 'ok' or d['guest']['instructions_translated'] != 1:
                cut[name] = d['guest']['end']['reason']
                continue
            s = skips(d, tmp)
            if s:
                bad[name] = s[0]
            elif '[' in name and 'lea' not in name and not name.startswith('prefetch') and not d['sites']:   # prefetch: a hint, no access
                bad[name] = ('no site at all', 'the memory access is not emitted')
        programs = access_sites.fixture_programs()
        fixtures = 0
        for p in programs:
            d = run(p['code'], int(p['rip'], 16))
            if d['status'] != 'ok':
                continue
            s = skips(d, tmp)
            fixtures += 1
            if s:
                bad['fixture ' + p['name']] = s[0]
    return cut, bad, fixtures
