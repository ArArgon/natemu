#!/usr/bin/env python3
"""Deliberate mutations of relink-on-revalidation (docs/restructure/relink-plan.md section 5): each is applied to the resident's (or the
host check's) sources, built into its own target directory and run against the K1 programs that must turn red, then reverted (restored
in a `finally`, checked clean at the end).

    python3 tools/vmlock.py shared python3 tests/system/run_relink_mutations.py --fexc FEXC --out DIR [--only NAME[,NAME]] [--list]
        [--host HOST]      (a release host built from the unmutated sources, default target/release/natemu-host; the host-check
                            mutation builds its own)

The result of each is `red` (the programs failed, as required), `GREEN` (they passed: the mutation survived, a defect of the tests),
`build failed` or `pattern not found` (the sources changed: update the table). The baseline (the same programs unmutated, in the same
build modes) must be green first (`--only baseline,baseline-lc`). A mutation marked `lc` runs on a `link-check` resident. Exit status 1 when any
mutation is not red."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, os, pathlib, re, shutil, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
CACHE = 'crates/runtime/src/cache.rs'
CACHE_S1 = 'crates/runtime/src/cache_s1.rs'
HOST = 'crates/host/src/execution.rs'
SOURCES = (CACHE, CACHE_S1, HOST)
BASELINE_S3 = 'pf-global-remap,place-global,invlpg-large,pge-slot-ctx,pic-invlpg,pic-global-nonpoison,dual-smc,smp-l1,guard-cr3,low-cr3,link-two-forms,cr3-relink,relink-many,relink-global-many,relink-reclaim'

# name: ([(file, old, new)], programs that must go red, link-check resident?)
MUTATIONS = {
    # §4.3 #1: skip L1_GLOBAL_PAGES / l1_global_regions in invlpg() -> global INVLPG remap + distinct-frame F1->F2 #PF fail.
    's3-stale-global-invlpg-pf': (
        [(CACHE,
          '        let global_hit = c.l1_global_any != 0\n'
          '            && (unsafe { *l1_word(area::L1_GLOBAL_PAGES, page) } & l1_bit(page) != 0\n'
          '                || c.l1_global_regions[w] & bit != 0);',
          '        let global_hit = false;')],
        'place-global,pf-global-remap', False,
    ),
    # §4.3 #2: drop L1_GLOBAL entries on CR3 switch tlb(false) -> CR3 global retention / zero global refill fails.
    's3-cr3-drops-global-l1': (
        [(CACHE,
          '                if o & area::L1_GLOBAL != 0 {\n'
          '                    unsafe { l1_list(t, kept).write(i as u32) };\n'
          '                    kept += 1;\n'
          '                } else {',
          '                if false && o & area::L1_GLOBAL != 0 {\n'
          '                    unsafe { l1_list(t, kept).write(i as u32) };\n'
          '                    kept += 1;\n'
          '                } else {')],
        'place-global', False,
    ),
    # §4.3 #3: omit L1_LARGE 2 MiB check in invlpg() -> sibling-page INVLPG executes stale bytes.
    's3-invlpg-skips-l1-large': (
        [(CACHE,
          '            let matches_large = (o & area::L1_LARGE != 0) && ((tag >> 21) == r || (last >> 21) == r);',
          '            let matches_large = false;')],
        'invlpg-large', False,
    ),
    # §4.3 #4a: execution::leaves ignores CR4.PGE == 0 and passes raw PTE.G -> PGE=0 + CR3 fails.
    's3-pge-zero-passes-raw-g': (
        [(CACHE_S1,
          '    let global = cr4 & CR4_PGE != 0 && a & b & WALK_GLOBAL != 0;',
          '    let global = a & b & WALK_GLOBAL != 0;')],
        'pge-slot-ctx', False,
    ),
    # §4.3 #4b: tlb(true) skips clear_l1 / l1_filter_clear_all -> PGE 1->0 leaves stale L1_GLOBAL / dirty filter.
    's3-tlb-true-leaves-global-l1': (
        [(CACHE,
          '        let now = control().l1_table as usize;\n'
          '        for t in 0..area::L1_TABLES {\n'
          '            clear_l1(t);\n'
          '        }',
          '        let now = control().l1_table as usize;\n'
          '        if false { for t in 0..area::L1_TABLES { clear_l1(t); } }'),
         (CACHE,
          '            if slot != 0 {\n'
          '                write_slot(slot, None);\n'
          '            }\n'
          '        }\n'
          '        l1_filter_clear_all();',
          '            if slot != 0 {\n'
          '                write_slot(slot, None);\n'
          '            }\n'
          '        }\n'
          '        l1_filter_clear_local();')],
        'pge-slot-ctx', True,
    ),
    # §4.3 #5: tlb(true) clears slot_contexts -> surviving CHECKED edge fails after PGE flush + opposite-order reacquire.
    's3-tlb-true-clears-slot-contexts': (
        [(CACHE,
          '            if slot != 0 {\n'
          '                write_slot(slot, None);\n'
          '            }\n'
          '        }\n'
          '        l1_filter_clear_all();',
          '            if slot != 0 {\n'
          '                write_slot(slot, None);\n'
          '            }\n'
          '        }\n'
          '        control().slot_contexts = [area::NO_CONTEXT; area::DISPATCH_SLOTS];\n'
          '        l1_filter_clear_all();')],
        'pge-slot-ctx', False,
    ),
    # §4.3 #6a: invlpg() matches b.rip instead of dl1[0] -> PIC TRANSLATION alias INVLPG fails.
    's3-invlpg-matches-block-rip': (
        [(CACHE,
          '            let tag = dl1_entry[0];',
          '            let tag = b.rip;')],
        'pic-invlpg', False,
    ),
    # §4.3 #6b: reachable global-refusal branch in cache::link sets UNSHAREABLE -> two-phase fresh-PIC-exit fails Phase 2 LOCAL link.
    's3-global-refusal-poisons-unshareable': (
        [(CACHE,
          '            // S3: check `target_global` BEFORE `need_share` (before any `TRANSLATION` lookup or `share` call).\n'
          '            let need_share = !target_global',
          '            if target_global && local_ok {\n'
          '                unsafe { (*block_ptr_by_id(target_id)).flags |= UNSHAREABLE };\n'
          '            }\n'
          '            // S3: check `target_global` BEFORE `need_share` (before any `TRANSLATION` lookup or `share` call).\n'
          '            let need_share = !target_global')],
        'pic-global-nonpoison', False,
    ),
}
# The baselines: the programs unmutated, in a plain resident (`baseline`) and in a `link-check` one (`baseline-lc`: the L1/link checks
# after every INVLPG, #PF and TLB flush).
BASELINES = {'baseline': False, 'baseline-lc': True}
NOT_TESTABLE = {}


def sh(cmd, cwd=ROOT, **kw):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, **kw)


def prepare_workspace(src_root):
    if src_root == ROOT:
        return src_root
    if src_root.exists():
        shutil.rmtree(src_root)
    src_root.mkdir(parents=True)
    for name in ('Cargo.toml', 'Cargo.lock', '.cargo'):
        (src_root / name).symlink_to(ROOT / name)
    shutil.copytree(ROOT / 'crates', src_root / 'crates')
    return src_root


def build_resident(src_root, target, features):
    cmd = ['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime', '--target', 'aarch64-unknown-none']
    if features:
        cmd += ['--features', features]
    return sh(cmd, cwd=src_root, env=dict(os.environ, CARGO_TARGET_DIR=str(target)))


_SIGNAL_DEATH_RE = re.compile(r'\bsignal:\s*\d+')
_CHECK_LINKS_FAIL_RE = re.compile(r'\bcheck_links\b(?!\s+ok\b)')
_RUNTIME_AUDIT_RE = re.compile(
    r'\b(?:LINK_CHECK|link_check|LINK AUDIT|link_audit|link audit|BAD_LINK|bad_link|check_no_dead_links|ABORT|GUARD|unknown_abort|guard_stop)\b'
    r'|natemu: resident stop (?:3|9|65)\b'
)
_HOST_CHECK_LINKS_RE = re.compile(
    r'D3 link audit failed:'
    r'|\blive link records for \d+ linked points\b'
    r'|\bsuspended record \d+ (?:names invalid source id|into the block at )'
    r'|\boutbound slot \d+ is broken at record \d+'
    r'|\binbound list is broken at record \d+'
    r'|\brecords in outbound slots, \d+ live links\b'
    r'|\brecords on inbound lists, \d+ unchecked links\b'
    r'|\brecord \d+ names (?:a dead block|invalid target id)\b'
    r'|\b(?:checked|unchecked) record \d+ lies (?:before|at or after) links_local\b'
    r'|\blink segment ends \[.*\] are not in order\b'
    r'|\bthe guard stub of the block at '
    r'|\blink point 0x[0-9a-fA-F]+ of the block at '
    r'|\bD3 (?:link|local|PIC local|non-PIC local) record \d+'
    r'|\blocal record \d+ from non-PIC block at '
    r'|\brecord \d+ \((?:CR3 segment|TLB segment|local|non-local)\) into the block at '
)


def _is_driver_or_signal_error(text):
    return (
        'driver exit ' in text
        or bool(_SIGNAL_DEATH_RE.search(text))
        or 'SIGKILL' in text
        or text.endswith(': no output')
    )


def _has_audit_diagnostic(text):
    return bool(
        _RUNTIME_AUDIT_RE.search(text)
        or _CHECK_LINKS_FAIL_RE.search(text)
        or _HOST_CHECK_LINKS_RE.search(text)
    )


def _has_guest_stats(stats):
    if isinstance(stats, list):
        return bool(stats)
    if isinstance(stats, dict):
        return any(bool(v) for v in stats.values())
    return False


def _matching_program_entries(report, prog):
    pat = re.compile(rf'^(?:k1|adv)-{re.escape(prog)}@\d+$')
    return [e for e in report if isinstance(e, dict) and pat.match(str(e.get('name', '')))]


def _entry_has_audit_diagnostic(entry):
    problems = entry.get('problems') or []
    return any(_has_audit_diagnostic(str(p)) for p in problems)


def _entry_has_genuine_failure(entry):
    problems = entry.get('problems') or []
    return bool(
        problems
        and _has_guest_stats(entry.get('stats'))
        and any(not _is_driver_or_signal_error(str(p)) for p in problems)
    )


def _entry_has_expected_failure(entry):
    return _entry_has_genuine_failure(entry) or _entry_has_audit_diagnostic(entry)


def _missing_program_failures(k1_data, expected_programs):
    report = k1_data.get('report') if isinstance(k1_data, dict) else None
    if not isinstance(report, list) or not report:
        return list(expected_programs)
    missing = []
    for prog in expected_programs:
        entries = _matching_program_entries(report, prog)
        if not any(_entry_has_expected_failure(e) for e in entries):
            missing.append(prog)
    return missing


def _has_genuine_k1_failure(k1_data):
    if not isinstance(k1_data, dict):
        return False
    failures = k1_data.get('failures')
    if not failures:
        return False
    report = k1_data.get('report')
    if isinstance(report, list) and report:
        return any(_entry_has_expected_failure(entry) for entry in report if isinstance(entry, dict))
    return any(not _is_driver_or_signal_error(str(f)) for f in failures)


def classify_k1_result(returncode, stdout, stderr, k1_data, expected_programs=None):
    """Classify a `run_k1.py` outcome as GREEN, red, partial, or error (distinguishing real K1 / link-audit failures from driver/signal crashes)."""
    if returncode == 0:
        return 'GREEN'
    combined = (stdout or '') + '\n' + (stderr or '')
    harness_markers = (
        'Traceback (most recent call last):',
        'TimeoutExpired',
        'timed out',
        'driver exit timeout',
        'killed after ',
        'OSError',
        'No such file',
        'SIGKILL',
        'driver exit -',
    )
    if any(m in combined for m in harness_markers) or _SIGNAL_DEATH_RE.search(combined):
        return 'error: ' + combined[-600:]
    report = k1_data.get('report') if isinstance(k1_data, dict) else None
    has_report = isinstance(report, list) and bool(report)
    if not expected_programs or len(expected_programs) <= 1:
        if _has_audit_diagnostic(combined):
            return 'red'
    if expected_programs and len(expected_programs) >= 2:
        if not has_report:
            if _has_audit_diagnostic(combined):
                return 'partial: missing k1.json report for multi-program mutation (' + ','.join(expected_programs) + ')'
        else:
            if not any(_entry_has_expected_failure(e) for e in report if isinstance(e, dict)):
                return 'error: nonzero exit without genuine K1 failure: ' + combined[-600:]
            missing = _missing_program_failures(k1_data, expected_programs)
            if missing:
                return 'partial: missing genuine failure for ' + ','.join(missing)
            return 'red'
    if not _has_genuine_k1_failure(k1_data):
        return 'error: nonzero exit without genuine K1 failure: ' + combined[-600:]
    if expected_programs:
        missing = _missing_program_failures(k1_data, expected_programs)
        if missing:
            return 'partial: missing genuine failure for ' + ','.join(missing)
    return 'red'


def run_one(name, a, src_root, target_base, base_host):
    edits, programs, lc = MUTATIONS[name] if name not in BASELINES else ([], a.baseline, BASELINES[name])
    saved = {}
    try:
        for path, old, new in edits:
            text = (src_root / path).read_text()
            saved.setdefault(path, text)
            current = (src_root / path).read_text()
            if current.count(old) != 1:
                return 'pattern not found or not unique (the source changed: update this table): ' + path + ': ' + old[:60]
            (src_root / path).write_text(current.replace(old, new, 1))
        target = target_base / ('mut-lc' if lc else 'mut')
        r = build_resident(src_root, target, 'link-check' if lc else None)
        if r.returncode != 0:
            return 'build failed: ' + r.stderr[-600:]
        host = base_host
        if any(p == HOST for p, _, _ in edits):
            host_target = target_base / 'mut-host'
            r = sh(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-host'],
                   cwd=src_root, env=dict(os.environ, CARGO_TARGET_DIR=str(host_target)))
            if r.returncode != 0:
                return 'host build failed: ' + r.stderr[-600:]
            host = host_target / 'release' / 'natemu-host'
            cs = sh(['codesign', '--force', '--sign', '-', '--entitlements', str(src_root / 'crates/host/entitlements.plist'), str(host)], cwd=src_root)
            if cs.returncode != 0:
                return 'codesign failed: ' + cs.stderr[-600:]
        runtime_bin = target / 'aarch64-unknown-none/release/natemu-runtime'
        if not host.exists() or not runtime_bin.exists():
            return f'error: missing binary (host={host.exists()}, runtime={runtime_bin.exists()})'
        out = a.out / name
        env = dict(os.environ, NATEMU_STORE_OFF='1')
        r = sh([sys.executable, 'tests/system/run_k1.py', '--fexc', str(a.fexc), '--out', str(out), '--cpus', '1',
                '--store-off', '--programs', programs, '--host', str(host), '--runtime', str(runtime_bin)],
               cwd=ROOT, env=env)
        (a.out / f'{name}.log').write_text(r.stdout[-6000:] + r.stderr[-2000:])
        k1_path = out / 'k1.json'
        k1_data = json.loads(k1_path.read_text()) if k1_path.exists() else None
        if name in BASELINES:
            if r.returncode != 0 or not k1_data or k1_data.get('failures'):
                return 'RED (the baseline fails)'
            stores = [
                c['k1']['store'][0]
                for e in k1_data.get('report', [])
                if isinstance(e.get('stats'), list)
                for c in e['stats']
                if isinstance(c, dict) and 'k1' in c
            ]
            if not stores or any(s != 0 for s in stores):
                return f'RED (baseline store_regions != 0 under --store-off: {stores})'
            return 'green'
        expected_programs = [p.strip() for p in programs.split(',') if p.strip()]
        return classify_k1_result(r.returncode, r.stdout, r.stderr, k1_data, expected_programs=expected_programs)
    finally:
        for path, text in saved.items():
            (src_root / path).write_text(text)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path)
    ap.add_argument('--out', type=pathlib.Path)
    ap.add_argument('--host', type=pathlib.Path, default=None)
    ap.add_argument('--isolated', action='store_true', help='copy crates into --out/_src so the working tree stays untouched')
    ap.add_argument('--only', type=lambda s: s.split(','))
    ap.add_argument('--list', action='store_true')
    ap.add_argument('--baseline', default=BASELINE_S3)
    a = ap.parse_args()
    if a.list:
        for n, (edits, programs, lc) in MUTATIONS.items():
            print(f'{n}{" (link-check)" if lc else ""}: {programs}')
        for n, why in NOT_TESTABLE.items():
            print(f'{n}: not testable: {why}')
        return 0
    if not (a.fexc and a.out):
        ap.error('--fexc and --out are required')
    a.out.mkdir(parents=True, exist_ok=True)
    src_root = prepare_workspace(a.out / '_src') if a.isolated else ROOT
    target_base = (a.out / '_target') if a.isolated else (ROOT / 'target')
    base_host = a.host
    if base_host is None:
        if a.isolated:
            host_target = target_base / 'base-host'
            r = sh(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-host'],
                   cwd=src_root, env=dict(os.environ, CARGO_TARGET_DIR=str(host_target)))
            if r.returncode != 0:
                print('base host build failed:\n' + r.stderr[-1200:], file=sys.stderr)
                return 1
            base_host = host_target / 'release' / 'natemu-host'
            cs = sh(['codesign', '--force', '--sign', '-', '--entitlements', str(src_root / 'crates/host/entitlements.plist'), str(base_host)], cwd=src_root)
            if cs.returncode != 0:
                print('base host codesign failed:\n' + cs.stderr[-1200:], file=sys.stderr)
                return 1
        else:
            base_host = ROOT / 'target/release/natemu-host'
    results = {}
    todo = a.only if a.only else ([*BASELINES, *MUTATIONS] if a.isolated else list(MUTATIONS))
    for name in todo:
        results[name] = run_one(name, a, src_root, target_base, base_host)
        print(f'{name}: {results[name]}', flush=True)
        if name in BASELINES and results[name] != 'green':
            break
    (a.out / 'mutations.json').write_text(json.dumps(results, indent=1))
    if not a.isolated:
        dirty = sh(['git', 'status', '--porcelain', '--', *SOURCES]).stdout
        if dirty.strip():
            print('sources not restored (or uncommitted changes in them):\n' + dirty)
    return 0 if results and all(v in ('red', 'green') for v in results.values()) else 1


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
