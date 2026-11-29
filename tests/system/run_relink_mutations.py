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
HOST = 'crates/host/src/execution.rs'
SOURCES = (CACHE, HOST)
PFCHAIN = 'pf-relist,pf-relist-cross,pf-relist-straddle,pf-relist-global,pf-relist-large'
NEW = 'relink-rot0,relink-rot1,relink-rot2,relink-rot3,cr3-relink,relink-smc,relink-dead-source,relink-stale,relink-held,relink-global,relink-many,relink-reclaim,relink-invlpg,relink-global-many'

# name: ([(file, old, new)], programs that must go red, link-check resident?)
MUTATIONS = {
    # ---- the plan's table
    'no-unlinked-guard': ([(CACHE, '        let stale = source.flags & DEAD != 0 || !unlinked(source, point);', '        let stale = source.flags & DEAD != 0;')], 'relink-stale', False),
    'dead-source-relinked': ([(CACHE, '        let stale = source.flags & DEAD != 0 || !unlinked(source, point);', '        let stale = !unlinked(source, point);')], 'relink-dead-source', False),
    'kill-keeps-suspended': ([(CACHE, '        if all || i < control().links_tlb {\n            // (A suspended record', '        if (all || i < control().links_tlb) && i >= control().links_susp {\n            // (A suspended record')],
                             'relink-smc', True),
    'unlink-all-unlinks-suspended': ([(CACHE, '        if i as u64 >= links_susp {\n            unlink(r)?;', '        if true {\n            unlink(r)?;')], 'cr3-relink', False),
    'inbound-unlinks-suspended': ([(CACHE, '            if i >= control().links_susp {\n                unlink(r)?;\n                undone += 1;', '            if true {\n                unlink(r)?;\n                undone += 1;')], 'relink-smc', False),
    # (A suspended record is named by no outbound slot: `suspend` clears the slot, so a reclaim, a relink's drop or a dead source never meets one.)
    'suspend-keeps-out-slot': ([(CACHE, '        // (A suspended record is named by no outbound slot: its source\'s point may be linked to another block meanwhile.)\n        out_del(i as usize);',
                                 '        // (A suspended record is named by no outbound slot: its source\'s point may be linked to another block meanwhile.)')],
                               'relink-reclaim,relink-dead-source,cr3-relink', True),
    'relinked-always-cr3': ([(CACHE, 'resume(i, r, global, &mut at);', 'resume(i, r, false, &mut at);')], 'relink-global', False),
    'relink-before-flags': ([(CACHE, '        let b_ptr = block_ptr_by_id(id);\n        unsafe {\n            (*b_ptr).checked = epoch;\n            (*b_ptr).flags = (*b_ptr).flags & !(GLOBAL | LARGE) | walked & (GLOBAL | LARGE);\n        }\n        relist(id);\n        if walked & LARGE != 0 {\n            mark_large(block_by_id(id));\n        }\n        #[cfg(not(feature = "pic-count"))]\n        if block_by_id(id).inbound != 0 && control().links_susp != 0 {\n            relink(id, was_global);\n        }',
                              '        #[cfg(not(feature = "pic-count"))]\n        if block_by_id(id).inbound != 0 && control().links_susp != 0 {\n            relink(id, was_global);\n        }\n        let b_ptr = block_ptr_by_id(id);\n        unsafe {\n            (*b_ptr).checked = epoch;\n            (*b_ptr).flags = (*b_ptr).flags & !(GLOBAL | LARGE) | walked & (GLOBAL | LARGE);\n        }\n        relist(id);\n        if walked & LARGE != 0 {\n            mark_large(block_by_id(id));\n        }')],
                            'relink-global', False),
    'suspend-leaves-links-patched': ([(CACHE, '        }\n        clean_pou(ctr, area::CODE_WRITE_VA + unlink_word(r)?);',
                                       '        }\n        clean_pou(ctr, area::CODE_WRITE_VA + u64::from(block_by_id(r.source).code));')],
                                     'cr3-link,cr3-relink', False),
    'relink-disabled': ([(CACHE, '        if block_by_id(id).inbound != 0 && control().links_susp != 0 {\n            relink(id, was_global);', '        if false && block_by_id(id).inbound != 0 && control().links_susp != 0 {\n            relink(id, was_global);')], 'cr3-relink', False),
    'relink-skips-cursor-fix': ([(CACHE, '        if *follow == last as u32 + 1 {\n            *follow = i as u32 + 1;\n        }', ''),
                                 (CACHE, '            if *follow == end as u32 + 1 {\n                *follow = last as u32 + 1;\n            }', '')], 'relink-many,relink-global-many', False),
    'relink-moves-with-insert': ([(CACHE, 'resume(i, r, global, &mut at);', 'remove(i, SUSP, &mut at);\n        insert(LinkRecord { prev_in: 0, next_in: 0, ..r }, if global { TLB } else { CR3 });')], 'relink-many,relink-rot0,relink-rot1,relink-rot2,relink-rot3', False),
    'host-rule-unlinked-only': ([(HOST, '} else if !admitted && !held {', '} else if !admitted {')], 'relink-held', False),
    # ---- the batch (step 1's synchronization, now `suspend`'s): a word left unrestored goes unnoticed until a link is taken
    'suspend-skips-last-word': ([(CACHE, '    for i in from..to {\n        let r = unsafe { record(i as usize).read() };\n        // (A suspended record is named', '    for i in from..to.saturating_sub(1) {\n        let r = unsafe { record(i as usize).read() };\n        // (A suspended record is named')], 'cr3-relink,relink-many', False),
    # ---- the host check's other rules
    # ---- linear chains hold only current blocks (a walk drops the rest, a revalidation relists): run on a `link-check` resident,
    # whose `check_chains` halts on a chain that lost a current block or holds a cycle, and whose walks halt rather than loop
    'pfchain-no-relist': ([(CACHE, '        relist(id);\n', '')], PFCHAIN, True),
    # (The same on a plain resident: the programs' values alone show the stale code run.)
    'pfchain-no-relist-plain': ([(CACHE, '        relist(id);\n', '')], PFCHAIN, False),
    'pfchain-no-off-guard': ([(CACHE, '        if b.flags & off != 0 {', '        if true {')], PFCHAIN, True),
    # (A global block stays current across a CR3 load with `checked` behind the epoch: the walk must cut it by `current`.)
    'pfchain-cut-by-epoch': ([(CACHE, '        let is_cur = current(&b);', '        let is_cur = b.checked == control().epoch;'),
                              (CACHE, '        if state_acquire(now) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY\n            && now.flags & DEAD == 0\n            && current(now)',
                               '        if state_acquire(now) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY\n            && now.flags & DEAD == 0\n            && now.checked == control().epoch')],
                             'pf-relist-global', False),
}
# The baselines: the programs unmutated, in a plain resident (`baseline`) and in a `link-check` one (`baseline-lc`: the chain checks
# after every INVLPG, #PF and TLB flush).
BASELINES = {'baseline': False, 'baseline-lc': True}
# (Drain fix: a block's death undoes its links out by its outbound slots, `unlink_outbound`. A suspended record is named by no slot (its
# point may hold another link), so a dead source's suspended records are dropped by the target's next relink, a reclaim or the target's
# death.)
# Mutations that cannot be caught by K1, with the argument (reported as `not testable`, never run).
NOT_TESTABLE = {
    'invlpg-cut-keeps-suspended': 'an INVLPG or #PF cut reaches current blocks only (linear chains hold only current blocks), and a block becomes current by a placement (no records into it) or a revalidation, whose relink resumes or drops every suspended record into it: no cut meets one (red at 4adf6c83, through relink-invlpg, before stale blocks stopped being cut)',
    'suspend-skips-barrier': 'the batch\'s `dsb`/`isb` and the cache maintenance order the new words before the next fetch; on this core (CTR_EL0 IDC and DIC set, or the clean nearly free) a missing barrier shows in no run',
    'prune-tlb-calls-unlink-on-suspended': 'prune_tlb is compiled only for `pic-count` builds, where nothing is suspended; the same mutation on `prune` and `unlink_all` is `outbound-unlinks-suspended` and `unlink-all-unlinks-suspended`',
}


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


def _has_genuine_k1_failure(k1_data):
    if not isinstance(k1_data, dict):
        return False
    failures = k1_data.get('failures')
    if not failures:
        return False
    report = k1_data.get('report')
    if isinstance(report, list) and report:
        for entry in report:
            if not isinstance(entry, dict):
                continue
            problems = entry.get('problems') or []
            if not problems:
                continue
            if _has_guest_stats(entry.get('stats')) and any(not _is_driver_or_signal_error(str(p)) for p in problems):
                return True
        return False
    return any(not _is_driver_or_signal_error(str(f)) for f in failures)


def classify_k1_result(returncode, stdout, stderr, k1_data):
    """Classify a `run_k1.py` outcome as GREEN, red, or error (distinguishing real K1 / link-audit failures from driver/signal crashes)."""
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
    if _has_audit_diagnostic(combined) or _has_genuine_k1_failure(k1_data):
        return 'red'
    return 'error: nonzero exit without genuine K1 failure: ' + combined[-600:]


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
        return classify_k1_result(r.returncode, r.stdout, r.stderr, k1_data)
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
    ap.add_argument('--baseline', default=NEW + ',' + PFCHAIN + ',pf-remap,pf-large,pf-fetch,cross,straddle,cr3-link,remap-link,cross-link,local-gpa,global,place-global,local-write,link-full')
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
