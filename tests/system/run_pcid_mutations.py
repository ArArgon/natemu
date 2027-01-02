#!/usr/bin/env python3
"""Deliberate mutations of PCID stage 1 (docs/restructure/pcid-design.md sections 3.1, 3.2 and 5): each breaks one
architectural rule or invalidation in a copy of the resident's or the abi's sources, is built by the framework
(testkit.artifacts.patched_runtime; the checkout is not touched) and run against the case and variant of
tests/system/run_pcid.py's driver that must turn red.

    python3 tools/vmlock.py shared python3 tests/system/run_pcid_mutations.py --out DIR [--only NAME[,NAME]] [--list]
        [--host HOST] [--fexc FEXC]      (built from the unmutated sources, default the framework's; mutations change
                            the resident only)

The result of each is `red` (the case's oracle failed, as required; for the mutations in STOPS, natemu's stop named there),
`GREEN` (it passed: the mutation survived, a defect of the tests), `not the oracle` (only something else failed), `broken`
(a run failed or timed out: nothing was shown), `build failed` or `pattern not found` (the
sources changed: update the table). The baseline (every case and
variant named below, unmutated) must be green first (`--only baseline`). Each case runs at 1 vCPU and the default block
size, `pcid-smp` at 2. Exit status 1 when any mutation is not red.

Not here: a no-flush load that keeps entries but switches to its PCID's own (stage 2's slots) has nothing to mutate in
stage 1, which keeps none; the mutations of stage 1 that would keep them (`noflush-keeps`, `flush-ignored`) are the
nearest, and pcid-flush must catch both."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json
from testkit import artifacts, launch, program_harness
from testkit.driver import Result
from testkit.launchfile import LaunchFile
from testkit.prepare import BuildFailure

import pcid_program, run_pcid as P

EXEC = 'crates/runtime/src/execution.rs'
ABI = 'crates/abi/src/execution.rs'
RULES = 'crates/abi/src/interp/system.rs'
SHADOW = 'crates/abi/src/shadow.rs'
CACHE = 'crates/runtime/src/cache.rs'
WRITERS = 'crates/abi/src/writers.rs'

# name: ([(file, old, new)], (case, variant) that must go red)
MUTATIONS = {
    # MOV to CR3 (pcid-flush, pcid-arch)
    'noflush-keeps': ([(EXEC, '    tlb_load(s, key, keep, &repaired_buf[..repaired_len]); // a load of the same value too\n    let c = cache::control();\n    if c.pcid_seen',
                        '    if !keep {\n        tlb_load(s, key, false, &[]);\n    }\n    let c = cache::control();\n    if c.pcid_seen')],
                      ('pcid-flush', 'base')),
    'noflush-keeps-user': ([(EXEC, '    tlb_load(s, key, keep, &repaired_buf[..repaired_len]); // a load of the same value too\n    let c = cache::control();\n    if c.pcid_seen',
                             '    if !keep {\n        tlb_load(s, key, false, &[]);\n    }\n    let c = cache::control();\n    if c.pcid_seen')],
                           ('pcid-flush', 'user')),
    'flush-ignored': ([(EXEC, '    tlb_load(s, key, keep, &repaired_buf[..repaired_len]); // a load of the same value too\n    let c = cache::control();\n    if c.pcid_seen',
                        '    if s.cpu.cr4 & CR4_PCIDE == 0 {\n        tlb_load(s, key, false, &[]);\n    }\n    let c = cache::control();\n    if c.pcid_seen')],
                      ('pcid-flush', 'base')),
    'bit63-stored': ([(ABI, '    Some((v, noflush))\n}', '    Some((v | if noflush { CR3_NOFLUSH } else { 0 }, noflush))\n}')], ('pcid-arch', 'base')),
    'bit63-without-pcide': ([(ABI, 'let noflush = cr4 & CR4_PCIDE != 0 && v & CR3_NOFLUSH != 0;', 'let noflush = v & CR3_NOFLUSH != 0;')],
                            ('pcid-arch', 'base')),
    'bit62-allowed': ([(ABI, '    if v & !(paging::PA_MASK | CR3_IGNORED) != 0 {\n        return None;\n    }\n    Some((v, noflush))',
                        '    if v & !(paging::PA_MASK | CR3_IGNORED | 1 << 62) != 0 {\n        return None;\n    }\n    Some((v, noflush))')],
                      ('pcid-arch', 'base')),
    # MOV to CR4 and CR0 (pcid-arch, its interpreter variants)
    'pcide-cr3-ignored': ([(ABI, '(!lma || cr3 & CR3_PCID != 0)', '!lma')], ('pcid-arch', 'base')),
    'pcide-cr3-ignored-interp': ([(ABI, '(!lma || cr3 & CR3_PCID != 0)', '!lma')], ('pcid-arch', 'interp-cr3')),
    'pcide-lma-ignored': ([(ABI, '(!lma || cr3 & CR3_PCID != 0)', 'cr3 & CR3_PCID != 0')], ('pcid-arch', 'interp-nolma')),
    'interp-pg-clear': ([(RULES, '        if cpu.cr4 & CR4_PCIDE != 0 {\n            return Err(GP0);\n        }\n', '')], ('pcid-arch', 'interp-pg')),
    # INVPCID's checks (pcid-arch)
    'invpcid-at-cpl3': ([(EXEC, '        system::CPUID => true,\n', '        system::CPUID | system::INVPCID => true,\n')], ('pcid-arch', 'user')),
    'invpcid-type-low-half': ([(EXEC, '            if kind > 3\n', '            if kind & 0xffff_ffff > 3\n'),
                               (EXEC, "cache::control().pcid[area::pcid::INVPCID + kind as usize] += 1;",
                                "cache::control().pcid[area::pcid::INVPCID + (kind & 3) as usize] += 1;")], ('pcid-arch', 'base')),
    'invpcid-reserved-ignored': ([(EXEC, '                || pcid >> 12 != 0\n', '')], ('pcid-arch', 'base')),
    'invpcid-pcide0-ignored': ([(EXEC, '                || (kind <= 1 && pcid != 0 && c.cr4 & CR4_PCIDE == 0)\n', '')], ('pcid-arch', 'base')),
    'invpcid-canonical-ignored': ([(EXEC, '                || (kind == 0 && !paging::canonical(address))\n', '')], ('pcid-arch', 'base')),
    'invpcid-descriptor-8-bytes': ([(EXEC, '                &mut d,\n                false,\n                false,\n                segments::operand_range(&i),',
                                     '                &mut d[..8],\n                false,\n                false,\n                segments::operand_range(&i),')],
                                   ('pcid-arch', 'base')),
    # INVPCID's invalidations (pcid-invpcid)
    'invpcid-type0-ignored': ([(EXEC, '                0 if pcid == now => {\n                    invlpg(s, address);\n                    false\n                }',
                                '                0 if pcid == now => false,')], ('pcid-invpcid', 'base')),
    'invpcid-type1-ignored': ([(EXEC, '                1 | 3 => {', '                1 => false,\n                3 => {')], ('pcid-invpcid', 'base')),
    'invpcid-type3-ignored': ([(EXEC, '                1 | 3 => {', '                3 => false,\n                1 => {')], ('pcid-invpcid', 'base')),
    # Stage 2: the slots (crates/abi/src/shadow.rs, the writable map). `switch` has two ways: each slot with its own roots
    # (up to 10 vCPUs: what these cases run) and the saved and restored roots; a rule both keep is broken in both.
    'flush-keeps-slot': ([(SHADOW, '            if keep && k > 1 {', '            if k > 1 {'),
                          (SHADOW, 'Some(s) if keep && self.record(s, SLOT_NSAVED) != u64::MAX => {\n                    self.set(STATE_OFFSET, CURRENT, s as u64);',
                           'Some(s) if self.record(s, SLOT_NSAVED) != u64::MAX => {\n                    self.set(STATE_OFFSET, CURRENT, s as u64);'),
                          (SHADOW, 'Some(s) if keep && self.record(s, SLOT_NSAVED) != u64::MAX => {\n                    self.restore(s);',
                           'Some(s) if self.record(s, SLOT_NSAVED) != u64::MAX => {\n                    self.restore(s);')], ('pcid-flush', 'base')),
    'switch-not-emptied': ([(SHADOW, '        self.set_record(slot, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));\n        self.clear_current_roots();\n        true',
                            '        self.set_record(slot, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));\n        true')], ('pcid-flush', 'base')),
    'recycled-not-emptied': ([(SHADOW, '                    let evicted = free.is_none();\n                    self.drop_record(s);',
                              '                    let evicted = free.is_none();'),
                             (SHADOW, '                    let evicted = free.is_none();\n                    self.empty_slot_roots(s);\n                    self.drop_record(s);',
                              '                    let evicted = free.is_none();')], ('pcid-recycle', 'base')),
    'kept-list-kept': ([(SHADOW, '        let listed = self.get(STATE_OFFSET, LISTED) as usize;\n', '        let listed = 0;\n')], ('pcid-nonglobal-kept', 'base')),
    'globals-ignored': ([(SHADOW, 'self.record(slot, SLOT_GLOBALS) & bit != 0 {', 'false {')], ('pcid-global', 'low')),
    'globals-not-saved': ([(SHADOW, '        self.set_record(slot, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));\n', ''),
                           (SHADOW, '            self.set_record(current, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));\n', '')], ('pcid-global', 'low')),
    'compat-not-unlinked': ([(SHADOW, '            self.unlink_compat();\n        }\n        self.set(STATE_OFFSET, BOTTOM, 0);', '        }\n        self.set(STATE_OFFSET, BOTTOM, 0);'),
                             (SHADOW, '        let compat_l1 = bank_root(slot, COMPAT_L1);\n        for index in 0..COMPAT_GIBS {\n            self.set(compat_l1, index, 0);\n        }\n', '')],
                            ('pcid-compat', 'base')),
    'writer-elsewhere-ignored-smp': ([(CACHE, '        |slot| elsewhere |= 1 << slot,', '        |_| {},')], ('pcid-smp', 'shared', 2)),
    'invpcid-other-ignored': ([(SHADOW, '            Some(slot) => {\n                if self.tlb.dedicated_roots() {\n                    self.empty_slot_roots(slot);\n                }\n'
                                '                self.drop_record(slot);\n                1 << slot\n            }',
                                '            Some(slot) => 1 << slot,')], ('pcid-invpcid', 'base')),
    'invpcid3-others-ignored': ([(SHADOW, '    pub fn drop_others(&mut self) -> u64 {\n        let current = self.current_slot();',
                                  '    pub fn drop_others(&mut self) -> u64 {\n        return 0;\n        let current = self.current_slot();')], ('pcid-invpcid', 'base')),
    'kept-covers-slot': ([(WRITERS, '        if w[0] == first[0] && page_of(w) == page & 0xffff_ffff {',
                            '        if w[0] & !KEPT & !(7 << 2) == first[0] & !KEPT & !(7 << 2) && page_of(w) == page & 0xffff_ffff && (w[0] & KEPT != 0 || first[0] & KEPT == 0) {')],
                         ('pcid-smc', 'user-upper')),
    # Stage 3: the code TLB per slot (crates/runtime/src/cache.rs)
    'ctlb-restore-ignores-tags': ([(CACHE, '    if (0..3).any(|i| unsafe { save.add(SAVE_TAGS + i).read() } != tags[i]) {', '    if false {')],
                                  ('pcid-kill', 'arena')),
    'ctlb-global-unmarked': ([(CACHE, '        let mask = 1u64 << ((rip >> 21) & 63);\n        control().ctlb_globals |= mask;\n        crate::tables::mark_globals(mask);\n', '')],
                             ('pcid-kill', 'global')),
    'ctlb-globals-not-saved': ([(CACHE, '        crate::tables::mark_globals(globals);\n', '')], ('pcid-kill', 'global-capacity')),
    'ctlb-restore-ignores-generation': ([(CACHE, '        if !live(entry) {', '        if false {')], ('pcid-kill', 'base')),
    'writer-elsewhere-ignored': ([(CACHE, '        |slot| elsewhere |= 1 << slot,', '        |_| {},')], ('pcid-smc', 'base')),
    'pf-globals-ignored': ([(EXEC, '    slots_dropped(tables::drop_globals_elsewhere(cr2), area::pcid_switch::DROP_GLOBAL);\n', '')],
                           ('pcid-global', 'pf')),
    'capacity-cross-no-progress': ([(EXEC, '    s.last_retry = if (s.shadow_generation, cache::control().pcid_switch[area::pcid_switch::CAPACITY]) != before {', '    s.last_retry = if s.shadow_generation != before.0 {')],
                                   ('pcid-capacity', 'cross')),
    'reset-load-keeps-label': ([(SHADOW, '        self.reset_labelled(pcid + 1);\n    }', '        let _ = pcid;\n        self.reset_labelled(self.current_label());\n    }')],
                               ('pcid-nonglobal-kept', 'reset')),
    'reset-current-only': ([(SHADOW, '        if self.tlb.dedicated_roots() {\n            for slot in 0..SLOTS_MAX {\n                self.empty_slot_roots(slot);\n            }',
                             '        if self.tlb.dedicated_roots() {\n            self.empty_slot_roots(self.current_slot());'),
                            (SHADOW, '        for word in [BOTTOM, TOP, NOT_ALL_GLOBAL, LISTED, GLOBALS, OWN_SUP_MASK, FREE_LIST] {\n            self.set(STATE_OFFSET, word, 0);\n        }\n        self.cache_layout();\n        self.set(STATE_OFFSET, SHARED_BUMP, self.shared_start() as u64);\n        // Every slot\'s tables return with the pool in O(1): zero heads before `drop_record` so it does no walk.\n        let current = self.current_slot();\n        for slot in 0..SLOTS_MAX {\n            self.set(STATE_OFFSET, SLOT_HEAD_BASE + slot, 0);\n            self.drop_record(slot);\n        }\n',
                             '        for word in [BOTTOM, TOP, NOT_ALL_GLOBAL, LISTED, GLOBALS, OWN_SUP_MASK] {\n            self.set(STATE_OFFSET, word, 0);\n        }\n        self.cache_layout();\n        let current = self.current_slot();\n        self.drop_record(current);\n')], ('pcid-pcide', 'base')),
    'reset-current-only-controls': ([(SHADOW, '        if self.tlb.dedicated_roots() {\n            for slot in 0..SLOTS_MAX {\n                self.empty_slot_roots(slot);\n            }',
                                      '        if self.tlb.dedicated_roots() {\n            self.empty_slot_roots(self.current_slot());'),
                                     (SHADOW, '        for word in [BOTTOM, TOP, NOT_ALL_GLOBAL, LISTED, GLOBALS, OWN_SUP_MASK, FREE_LIST] {\n            self.set(STATE_OFFSET, word, 0);\n        }\n        self.cache_layout();\n        self.set(STATE_OFFSET, SHARED_BUMP, self.shared_start() as u64);\n        // Every slot\'s tables return with the pool in O(1): zero heads before `drop_record` so it does no walk.\n        let current = self.current_slot();\n        for slot in 0..SLOTS_MAX {\n            self.set(STATE_OFFSET, SLOT_HEAD_BASE + slot, 0);\n            self.drop_record(slot);\n        }\n',
                                      '        for word in [BOTTOM, TOP, NOT_ALL_GLOBAL, LISTED, GLOBALS, OWN_SUP_MASK] {\n            self.set(STATE_OFFSET, word, 0);\n        }\n        self.cache_layout();\n        let current = self.current_slot();\n        self.drop_record(current);\n')], ('pcid-controls', 'base')),
    'invpcid-type2-not-global': ([(EXEC, '                _ => true, // [`tlb`]`(s, true)`', '                _ => {\n                    tlb(s, false);\n                    false\n                } // [`tlb`]`(s, true)`')],
                                 ('pcid-invpcid', 'base')),
    # Control changes (pcid-pcide, pcid-controls)
    'pcide-no-flush': ([(EXEC, 'CR4_SMAP | CR4_PCIDE | CR4_LA57;', 'CR4_SMAP | CR4_LA57;')], ('pcid-pcide', 'base')),
    'wp-no-flush': ([(EXEC, '(s.cpu.cr0 ^ c.cr0) & (CR0_PG | CR0_WP) != 0', '(s.cpu.cr0 ^ c.cr0) & CR0_PG != 0')], ('pcid-controls', 'base')),
    'smep-no-flush': ([(EXEC, 'CR4_PAE | CR4_SMEP | CR4_SMAP', 'CR4_PAE | CR4_SMAP')], ('pcid-controls', 'base')),
    'nxe-no-flush': ([(EXEC, '(s.cpu.efer ^ c.efer) & (EFER_NXE | EFER_LME | EFER_LMA) != 0', '(s.cpu.efer ^ c.efer) & (EFER_LME | EFER_LMA) != 0')],
                     ('pcid-controls', 'base')),
}
# Mutations whose case fails by natemu's own stop, not by the guest's oracle: the stop's name.
STOPS = {'capacity-cross-no-progress': 'no_progress'}
BASELINE = sorted({target for _, target in MUTATIONS.values()})


def verdict(name, report):
    """What `report`, a pcid_program.verdict per run, says of mutation `name` (the module's docstring)."""
    if not report:
        return 'broken: nothing ran'
    problems = [p for e in report for p in e['problems']]
    broken = [p for p in problems if p.startswith('driver exit')]
    if broken:
        return f'broken: {broken[0]}'
    if any(e['oracle'] for e in report) or name in STOPS and any(STOPS[name] in p for p in problems):
        return 'red'
    return f'not the oracle: {problems[0]}' if problems else 'GREEN'


def run_case(a, out, runtime, case, variant, cpus=1):
    """run_pcid.py's runs of one case and variant on `runtime`, each judged as its driver judges it."""
    report = []
    for r in P.BUILD[case](cpus, variant, False):
        g = pcid_program.group_of(case, cpus, 0, r)
        run, work = g.runs[0], out / g.name.replace('/', '-')
        work.mkdir(parents=True, exist_ok=True)
        (work / 'program.txt').write_text(run.program)
        p = program_harness.execute(program_harness.command(a.host, runtime, a.fexc, work / 'program.txt', work, None, launch.sets(run.sets),
                                                            run.options), run.deadline)
        result = Result(LaunchFile({}), p.returncode, p.report, p.stdout, p.stderr, p.elapsed, work)
        report.append({'name': g.name, **pcid_program.verdict(*g.data, result, False, False)})
    return report


def run_one(name, a):
    edits, target = MUTATIONS[name] if name != 'baseline' else ([], None)
    try: runtime = artifacts.patched_runtime(edits)
    except BuildFailure as e: return e.reason if e.name == 'patch' else 'build failed: ' + e.reason[-400:]
    if name == 'baseline':
        report = [e for case, variant, *cpus in BASELINE for e in run_case(a, a.out / name, runtime, case, variant, *cpus)]
    else:
        case, variant, *cpus = target
        report = run_case(a, a.out / name, runtime, case, variant, *cpus)
    (a.out / f'{name}.json').write_text(json.dumps(report, indent=1))
    if name != 'baseline': return verdict(name, report)
    bad = [e['name'] for e in report if e['problems']]
    return f'RED (the baseline fails: {bad})' if bad or not report else 'green'


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, help="default: the framework's build")
    ap.add_argument('--out', type=pathlib.Path)
    ap.add_argument('--host', type=pathlib.Path, help="default: the framework's build of the unmutated sources")
    ap.add_argument('--only', type=lambda s: s.split(','))
    ap.add_argument('--list', action='store_true')
    a = ap.parse_args()
    if a.list:
        for n, (edits, target) in MUTATIONS.items():
            print(f'{n}: {target}')
        return 0
    if not a.out: ap.error('--out is required')
    a.out = a.out.resolve()
    a.out.mkdir(parents=True, exist_ok=True)
    a.host, a.fexc = a.host or artifacts.natemu().host, a.fexc or artifacts.fexc()
    results = {}
    for name in a.only or ['baseline', *MUTATIONS]:
        results[name] = run_one(name, a)
        print(f'{name}: {results[name]}', flush=True)
    (a.out / 'mutations.json').write_text(json.dumps(results, indent=1))
    return 0 if all(v in ('red', 'green') for v in results.values()) else 1


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
