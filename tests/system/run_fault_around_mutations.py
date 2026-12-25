#!/usr/bin/env python3
"""Deliberate mutations of the shadow fault-around fill (docs/restructure/fault-around-plan.md section 7's M1-M16 and review 9.1's
B1, B2): each is applied to a copy of the resident's or the abi's sources, built by the framework (testkit.artifacts.patched_runtime; the
checkout is not touched) and run against the K1 fill programs that must turn red (tests/system/run_k1.py `fa_fill_setup`).

    python3 tools/vmlock.py shared python3 tests/system/run_fault_around_mutations.py --out DIR [--only NAME[,NAME]] [--list]
        [--host HOST] [--fexc FEXC]      (built from the unmutated sources, default the framework's; mutations change the resident only)

The result of each is `red` (a named program's check failed, as required), `GREEN` (they passed: the mutation survived, a defect of the
tests), `broken` (the driver failed or timed out, or there is no report of them: nothing was shown), `build failed` or `pattern not found` (the sources changed: update the table). The baseline (the same programs unmutated) must be green
first (`--only baseline`). Exit status 1 when any mutation is not red.

Not here, with where they are caught: M10 (a valid slot replaced, nothing published) is `Space::fill`'s, caught by its abi unit test
`fill_writes_only_empty_slots_and_publishes_once` (which also refuses M3's kept-half non-global entries: `m3-kept-non-global` removes
both that refusal and the resident's check before it); M12 (`Translation`'s parents' bits from the leaf) by the abi unit test
`translation_hands_over_the_leaf_table_and_the_parents_bits`; M4 (a device page mapped as RAM) has no form here: the target IPA comes
from guest RAM's own range, which refuses any other page (`fa-fill-mmio` checks the device's answer); M16 is chunk 0's study build."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, pathlib, sys, types
from testkit import artifacts
from testkit.prepare import BuildFailure
import run_k1  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parents[2]
FILL = 'crates/runtime/src/execution/fault_around.rs'
RULE = 'crates/abi/src/fault_around.rs'
TABLES = 'crates/runtime/src/tables.rs'
SHADOW = 'crates/abi/src/shadow.rs'

# name: ([(file, old, new)], programs that must go red)
MUTATIONS = {
    'm1-ignores-a': ([(RULE, 'if entry & crate::paging::ACCESSED == 0 {', 'if false {')], 'fa-fill-ad'),
    'm2-writable-without-d': ([(RULE, 'writable: grant && entry & crate::paging::DIRTY != 0,', 'writable: grant,')], 'fa-fill-ad'),
    'm2-large-writable-without-d': ([(FILL, 'let large_writable = t.writable && t.dirty;', 'let large_writable = t.writable;')], 'fa-fill-large'),
    'm2-ignores-wt': ([(FILL, "if !matches!(kind, cpu::memory_type::WB | cpu::memory_type::WC) {", 'if false {')], 'fa-fill-wt'),
    'm2-fills-uc': ([(FILL, 'if k == cpu::memory_type::UC {\n                        count(count::UNCACHED);', 'if false {\n                        count(count::UNCACHED);')], 'fa-fill-wt'),
    'm5-no-writable-bit': ([(FILL, 'any_newly_set |= cache::shadowed_writable_release(gpas[i]);', '{}')], 'fa-fill-smc'),
    'b1-no-reverse-map': ([(FILL, '            cache::writable_installed(user, va, gpa);\n', '')], 'fa-fill-smc'),
    'm6-skips-translated': ([(FILL, '} else if cache::translated(page.gpa) {', '} else if false {'),
                            (FILL, 'if !cache::translated(gpas[i]) {', 'if true {')], 'fa-fill-smc'),
    'm7-ignores-us': ([(RULE, 'if c.cpl == 3 && !user {', 'if false {')], 'fa-fill-user'),
    'm8-ignores-rw': ([(RULE, 'let rw = parent_rw && entry & 2 != 0;', 'let rw = true;')], 'fa-fill-rw'),
    'm9-disabled': ([(FILL, '    if w == 0 {\n        return;\n    }', '    if true {\n        return;\n    }')], 'fa-fill-counts'),
    'm9-off-ignored': ([(FILL, 'let w = cache::control().fault_around;', 'let w = 16;')], 'fa-fill-counts'),
    'm14-ignores-present': ([(RULE, 'if entry & 1 == 0 {\n        return Err(count::NOT_PRESENT);', 'if false {\n        return Err(count::NOT_PRESENT);')], 'fa-fill-none'),
    'm14-ignores-reserved': ([(RULE, 'if entry & 0x000f_ff00_0000_0000 != 0 || (c.nxe == 0 && entry >> 63 != 0) {', 'if false {')], 'fa-fill-none'),
    'm15-wrong-space': ([(FILL, 'if tables::fill_table(cpl, table, region, &mut batch[..n]) == 0 {', 'if let Ok(Some((t, _))) = tables::valid_table(3, region, 0..512) { let _ = tables::fill_table(3, t, region, &mut batch[..n]); }\n    if false {')], 'fa-fill-user'),
    'm15-both-spaces': ([(FILL, 'if tables::fill_table(cpl, table, region, &mut batch[..n]) == 0 {', 'if let Ok(Some((t, _))) = tables::valid_table(3, region, 0..512) { let _ = tables::fill_table(3, t, region, &mut batch[..n]); }\n    if tables::fill_table(cpl, table, region, &mut batch[..n]) == 0 {')], 'fa-fill-user'),
    'b2-supervisor-writable': ([(FILL, '                if page.writable && !user && !fa::SUPERVISOR_WRITABLE {', '                if false {')], 'fa-fill-user'),   # (counter-only: the rule is not guest-visible)
    'm3-kept-non-global': ([(FILL, 'if !user && nva >> 47 != 0 && !global {', 'if false {'), (SHADOW, '&& !(kept && !e.global)', '&& true')], 'fa-fill-kept'),
    'batch-skips-tlbi': ([(TABLES, '                unsafe { asm!("tlbi vae1, {0}", in(reg) page | self.asid) };\n', '')], 'fa-fill-invlpg'),
    # Shadow-cost fix (DC ZVA zeroing of a new table page, `Tlb::zero_table`): a quarter of the page zeroed, or none of it.
    'zva-stride': ([(TABLES, '            at += block;', '            at += 4 * block;')], 'fa-fill-reuse'),
    'zva-early-return': ([(TABLES, '        let mut at = page as usize;', '        if true {\n            return;\n        }\n        let mut at = page as usize;')], 'fa-fill-reuse'),
}


def verdict(programs, doc):
    """What run_k1.whole's result says of the mutation that `programs` must catch (the module's docstring)."""
    if not any(r['name'].startswith(f'k1-{programs}') for r in doc['report']):
        return f'broken: no report of {programs}: {doc["failures"][:1]}'
    broken = [f for f in doc['failures'] if 'driver exit' in f]
    if broken:
        return f'broken: {broken[0]}'
    return 'red' if any(f.removeprefix('k1-').startswith(programs) for f in doc['failures']) else 'GREEN'


def run_one(name, a):
    edits, programs = MUTATIONS[name] if name != 'baseline' else ([], 'fa-fill')
    try: runtime = artifacts.patched_runtime(edits)
    except BuildFailure as e: return e.reason if e.name == 'patch' else 'build failed: ' + e.reason[-400:]
    doc = run_k1.whole(types.SimpleNamespace(fexc=a.fexc, out=a.out / name, launch=None, cpus=[1], programs=[programs], build=lambda _: (a.host, runtime)))
    if name == 'baseline': return 'RED (the baseline fails)' if doc['failures'] else 'green'
    return verdict(programs, doc)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, help="default: the framework's build")
    ap.add_argument('--out', type=pathlib.Path)
    ap.add_argument('--host', type=pathlib.Path, help="default: the framework's build of the unmutated sources")
    ap.add_argument('--only', type=lambda s: s.split(','))
    ap.add_argument('--list', action='store_true')
    a = ap.parse_args()
    if a.list:
        for n, (edits, programs) in MUTATIONS.items():
            print(f'{n}: {programs}')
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
