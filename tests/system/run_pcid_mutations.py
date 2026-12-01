#!/usr/bin/env python3
"""Deliberate mutations of PCID stage 1 (docs/restructure/pcid-design.md sections 3.1, 3.2 and 5): each breaks one
architectural rule or invalidation in the resident's or the abi's sources, is built into its own target directory and run
against the tests/system/run_pcid.py case and variant that must turn red, then reverted (restored in a `finally`, checked
at the end).

    python3 tools/vmlock.py shared python3 tests/system/run_pcid_mutations.py --fexc FEXC --out DIR [--only NAME[,NAME]] [--list]
        [--host HOST]      (a release host built from the unmutated sources, default target/release/natemu-host; mutations change
                            the resident only)

The result of each is `red` (the case failed, as required), `GREEN` (it passed: the mutation survived, a defect of the
tests), `build failed` or `pattern not found` (the sources changed: update the table). The baseline (every case and
variant named below, unmutated) must be green first (`--only baseline`). Each case runs at 1 vCPU and the default block
size (`--cpus 1 --blocks 0`). Exit status 1 when any mutation is not red.

Not here: a no-flush load that keeps entries but switches to its PCID's own (stage 2's slots) has nothing to mutate in
stage 1, which keeps none; the mutations of stage 1 that would keep them (`noflush-keeps`, `flush-ignored`) are the
nearest, and pcid-flush must catch both."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, os, subprocess

ROOT = pathlib.Path(__file__).resolve().parents[2]
EXEC = 'crates/runtime/src/execution.rs'
ABI = 'crates/abi/src/execution.rs'
RULES = 'crates/abi/src/interp/system.rs'
SHADOW = 'crates/abi/src/shadow.rs'
CACHE = 'crates/runtime/src/cache.rs'
WRITERS = 'crates/abi/src/writers.rs'
SOURCES = (EXEC, ABI, RULES, SHADOW, CACHE, WRITERS)

# name: ([(file, old, new)], (case, variant) that must go red)
MUTATIONS = {
    # MOV to CR3 (pcid-flush, pcid-arch)
    'noflush-keeps': ([(EXEC, '    tlb_load(s, p, noflush); // a load of the same value too\n    let c = cache::control();\n    if c.pcid_seen',
                        '    if !noflush {\n        tlb_load(s, p, false);\n    }\n    let c = cache::control();\n    if c.pcid_seen')],
                      ('pcid-flush', 'base')),
    'noflush-keeps-user': ([(EXEC, '    tlb_load(s, p, noflush); // a load of the same value too\n    let c = cache::control();\n    if c.pcid_seen',
                             '    if !noflush {\n        tlb_load(s, p, false);\n    }\n    let c = cache::control();\n    if c.pcid_seen')],
                           ('pcid-flush', 'user')),
    'flush-ignored': ([(EXEC, '    tlb_load(s, p, noflush); // a load of the same value too\n    let c = cache::control();\n    if c.pcid_seen',
                        '    if s.cpu.cr4 & CR4_PCIDE == 0 {\n        tlb_load(s, p, false);\n    }\n    let c = cache::control();\n    if c.pcid_seen')],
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
    # Stage 2: the slots (crates/abi/src/shadow.rs, the writable map)
    'flush-keeps-slot': ([(SHADOW, '            if keep && k > 1 {', '            if k > 1 {'),
                          (SHADOW, '                Some(s) if keep && self.record(s, SLOT_NSAVED) != u64::MAX => {',
                           '                Some(s) if self.record(s, SLOT_NSAVED) != u64::MAX => {')], ('pcid-flush', 'base')),
    'switch-not-emptied': ([(SHADOW, '        self.set_record(slot, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));\n        self.empty_current();\n        true',
                            '        self.set_record(slot, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));\n        true')], ('pcid-flush', 'base')),
    'recycled-not-emptied': ([(SHADOW, '                    let evicted = free.is_none();\n                    self.drop_record(s);',
                              '                    let evicted = free.is_none();')], ('pcid-recycle', 'base')),
    'kept-list-kept': ([(SHADOW, '        for i in 0..self.get(STATE_OFFSET, LISTED) as usize {\n            match self.leaf(self.get(STATE_OFFSET, LIST + i), false) {\n                Ok(Some((table, index))) => self.set(table, index, 0),\n                Ok(None) => {}\n                Err(_) => {\n                    self.reset(pcid);\n                    return Switch::Reset;',
                          '        for i in 0..0 {\n            match self.leaf(self.get(STATE_OFFSET, LIST + i), false) {\n                Ok(Some((table, index))) => self.set(table, index, 0),\n                Ok(None) => {}\n                Err(_) => {\n                    self.reset(pcid);\n                    return Switch::Reset;')], ('pcid-nonglobal-kept', 'base')),
    'globals-ignored': ([(SHADOW, 'self.record(slot, SLOT_GLOBALS) & bit != 0 {', 'false {')], ('pcid-global', 'low')),
    'globals-not-saved': ([(SHADOW, '        self.set_record(slot, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));\n', '')], ('pcid-global', 'low')),
    'compat-not-unlinked': ([(SHADOW, '        self.unlink_compat();\n        self.set(STATE_OFFSET, BOTTOM, 0);\n        self.set(STATE_OFFSET, GLOBALS, 0);',
                              '        self.set(STATE_OFFSET, BOTTOM, 0);\n        self.set(STATE_OFFSET, GLOBALS, 0);')], ('pcid-compat', 'base')),
    'writer-elsewhere-ignored-smp': ([(CACHE, '        |slot| elsewhere |= 1 << slot,', '        |_| {},')], ('pcid-smp', 'shared', 2)),
    'invpcid-other-ignored': ([(SHADOW, '            Some(slot) => {\n                self.drop_record(slot);\n                1 << slot\n            }',
                                '            Some(slot) => 1 << slot,')], ('pcid-invpcid', 'base')),
    'invpcid3-others-ignored': ([(SHADOW, '    pub fn drop_others(&mut self) -> u64 {\n        let current = self.current_slot();',
                                  '    pub fn drop_others(&mut self) -> u64 {\n        return 0;\n        let current = self.current_slot();')], ('pcid-invpcid', 'base')),
    'kept-covers-slot': ([(WRITERS, '        if w[0] == first[0] && page_of(w) == page & 0xffff_ffff {',
                            '        if w[0] & !KEPT & !(7 << 2) == first[0] & !KEPT & !(7 << 2) && page_of(w) == page & 0xffff_ffff && (w[0] & KEPT != 0 || first[0] & KEPT == 0) {')],
                         ('pcid-smc', 'user-upper')),
    # Stage 3: the code TLB per slot (crates/runtime/src/cache.rs)
    'ctlb-restore-ignores-tags': ([(CACHE, '    if (0..3).any(|i| unsafe { save.add(SAVE_TAGS + i).read() } != tags[i]) {', '    if false {')],
                                  ('pcid-kill', 'arena')),
    'ctlb-global-unmarked': ([(CACHE, '        control().ctlb_globals |= 1 << ((rip >> 21) & 63);\n        crate::tables::mark_global(rip);\n', '')],
                             ('pcid-kill', 'global')),
    'ctlb-globals-not-saved': ([(CACHE, '    crate::tables::mark_globals(c.ctlb_globals);\n', '')], ('pcid-kill', 'global-capacity')),
    'ctlb-restore-ignores-generation': ([(CACHE, '        if !live(entry) {', '        if false {')], ('pcid-kill', 'base')),
    'writer-elsewhere-ignored': ([(CACHE, '        |slot| elsewhere |= 1 << slot,', '        |_| {},')], ('pcid-smc', 'base')),
    'pf-globals-ignored': ([(EXEC, '    slots_dropped(tables::drop_globals_elsewhere(cr2), area::pcid_switch::DROP_GLOBAL);\n', '')],
                           ('pcid-global', 'pf')),
    'capacity-cross-no-progress': ([(EXEC, '    s.last_retry = if (s.shadow_generation, cache::control().pcid_switch[area::pcid_switch::CAPACITY]) != before {', '    s.last_retry = if s.shadow_generation != before.0 {')],
                                   ('pcid-capacity', 'cross')),
    'reset-load-keeps-label': ([(SHADOW, '        self.reset_labelled(pcid + 1);\n    }', '        let _ = pcid;\n        self.reset_labelled(self.current_label());\n    }')],
                               ('pcid-nonglobal-kept', 'reset')),
    'reset-current-only': ([(SHADOW, '        for slot in 0..SLOTS_MAX {\n            self.drop_record(slot);\n        }\n', '')], ('pcid-pcide', 'base')),
    'reset-current-only-controls': ([(SHADOW, '        for slot in 0..SLOTS_MAX {\n            self.drop_record(slot);\n        }\n', '')], ('pcid-controls', 'base')),
    'invpcid-type2-not-global': ([(EXEC, '                _ => true, // [`tlb`]`(s, true)`', '                _ => {\n                    tlb(s, false);\n                    false\n                } // [`tlb`]`(s, true)`')],
                                 ('pcid-invpcid', 'base')),
    # Control changes (pcid-pcide, pcid-controls)
    'pcide-no-flush': ([(EXEC, 'CR4_SMAP | CR4_PCIDE | CR4_LA57;', 'CR4_SMAP | CR4_LA57;')], ('pcid-pcide', 'base')),
    'wp-no-flush': ([(EXEC, '(s.cpu.cr0 ^ c.cr0) & (CR0_PG | CR0_WP) != 0', '(s.cpu.cr0 ^ c.cr0) & CR0_PG != 0')], ('pcid-controls', 'base')),
    'smep-no-flush': ([(EXEC, 'CR4_PAE | CR4_SMEP | CR4_SMAP', 'CR4_PAE | CR4_SMAP')], ('pcid-controls', 'base')),
    'nxe-no-flush': ([(EXEC, '(s.cpu.efer ^ c.efer) & (EFER_NXE | EFER_LME | EFER_LMA) != 0', '(s.cpu.efer ^ c.efer) & (EFER_LME | EFER_LMA) != 0')],
                     ('pcid-controls', 'base')),
}
BASELINE = sorted({target for _, target in MUTATIONS.values()})


def sh(cmd, **kw):
    return subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, **kw)


def run_case(a, out, runtime, case, variant, cpus=1):
    r = sh([sys.executable, 'tests/system/run_pcid.py', '--fexc', str(a.fexc), '--out', str(out), '--case', case, '--variant', variant,
            '--cpus', str(cpus), '--blocks', '0', '--host', str(a.host), '--runtime', str(runtime), '--slots', '8'])
    return r


def run_one(name, a):
    if name == 'baseline':
        target = ROOT / 'target' / 'mut-pcid'
        r = sh(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime', '--target', 'aarch64-unknown-none'],
               env=dict(os.environ, CARGO_TARGET_DIR=str(target)))
        if r.returncode != 0:
            return 'build failed: ' + r.stderr[-400:]
        logs, bad = [], []
        for case, variant, *cpus in BASELINE:
            r = run_case(a, a.out / 'baseline' / f'{case}-{variant}', target / 'aarch64-unknown-none/release/natemu-runtime', case, variant, *cpus)
            logs.append(r.stdout[-4000:] + r.stderr[-1000:])
            if r.returncode != 0:
                bad.append(f'{case} {variant}')
        (a.out / 'baseline.log').write_text('\n'.join(logs))
        return 'green' if not bad else f'RED (the baseline fails: {bad})'
    edits, (case, variant, *cpus) = MUTATIONS[name]
    saved = {}
    try:
        for path, old, new in edits:
            text = saved.get(path) or (ROOT / path).read_text()
            saved.setdefault(path, text)
            current = (ROOT / path).read_text()
            if current.count(old) != 1:
                return 'pattern not found or not unique (the source changed: update this table): ' + path
            (ROOT / path).write_text(current.replace(old, new, 1))
        target = ROOT / 'target' / 'mut-pcid'
        r = sh(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime', '--target', 'aarch64-unknown-none'],
               env=dict(os.environ, CARGO_TARGET_DIR=str(target)))
        if r.returncode != 0:
            return 'build failed: ' + r.stderr[-400:]
        r = run_case(a, a.out / name, target / 'aarch64-unknown-none/release/natemu-runtime', case, variant, *cpus)
        (a.out / f'{name}.log').write_text(r.stdout[-8000:] + r.stderr[-2000:])
        return 'red' if r.returncode != 0 else 'GREEN'
    finally:
        for path, text in saved.items():
            (ROOT / path).write_text(text)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path)
    ap.add_argument('--out', type=pathlib.Path)
    ap.add_argument('--host', type=pathlib.Path, default=ROOT / 'target/release/natemu-host')
    ap.add_argument('--only', type=lambda s: s.split(','))
    ap.add_argument('--list', action='store_true')
    a = ap.parse_args()
    if a.list:
        for n, (edits, target) in MUTATIONS.items():
            print(f'{n}: {target}')
        return 0
    if not (a.fexc and a.out):
        ap.error('--fexc and --out are required')
    a.out.mkdir(parents=True, exist_ok=True)
    before = {p: (ROOT / p).read_text() for p in SOURCES}
    results = {}
    for name in a.only or ['baseline', *MUTATIONS]:
        results[name] = run_one(name, a)
        print(f'{name}: {results[name]}', flush=True)
    (a.out / 'mutations.json').write_text(json.dumps(results, indent=1))
    changed = [p for p in SOURCES if (ROOT / p).read_text() != before[p]]
    if changed:
        print(f'sources not restored: {changed}')
        return 1
    return 0 if all(v in ('red', 'green') for v in results.values()) else 1


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
