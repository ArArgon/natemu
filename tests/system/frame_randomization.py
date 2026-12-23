"""Per-VM frame randomization, its selected-page hole and the dispatcher tables beside it. The programs and what each must
show are run_frame_randomization.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_frame_randomization as logic
from testkit.driver import Check, Driver, Group, Run


class FrameRandomization(Driver):
    @dataclass
    class Params:
        max_block: int | None = None            # None: the default block size
        samples: int = 8                        # VMs with a random alias

    def groups(self, ctx, case):
        p = case.params

        def run(name, text, alias=None):
            options = ('--code-shape', *(['--guest-state-alias', hex(alias)] if alias is not None else []),
                       *([str(p.max_block)] if p.max_block else []))
            return Run(name, text, options, {'debug.run.watchdog': 5}, deadline=30)

        def probed(kind, name, c, cpl, alias, data):
            """A group of the case's prefix alone and the whole case."""
            return Group(name, runs=(run('prefix', logic.strict.description(c, cpl, True)[0], alias),
                                     run('probe', logic.strict.description(c, cpl)[0], alias)), data=(kind, c, cpl, alias, data))

        for tag, alias in logic.ALIASES:
            for cpl in (0, 3):
                for kind, offset, store in [('selected-load', 0, False), ('selected-store', 0, True),
                                            ('before-load', -4096, False), ('before-store', -4096, True),
                                            ('after-load', 4096, False), ('after-store', 4096, True)]:
                    name = f'{tag}-{kind}-cpl{cpl}'
                    c = dict(name=name, regs={7: alias + offset + 0xff0, 3: logic.MARKER}, fault=13,
                             insn='mov [rdi], rbx\nmov rax, [rdi]' if store else 'mov rax, [rdi]')
                    yield probed('page', name, c, cpl, alias, (offset, store))
                for n in (1, 4):
                    name = f'{tag}-private-transitions-cpl{cpl}-n{n}'
                    yield Group(name, runs=(run('vm', logic.transition_program(n, cpl, alias), alias),),
                                data=('transitions', n, alias))
        for tag, alias, block, ctlb, holes in logic.TABLE_ALIASES:
            name = f'tables-{tag}-own-class-only'
            yield Group(name, runs=(run('vm', logic.table_program(block), alias),), data=('tables', alias))
            for hole in holes:
                for cpl in (0, 3):
                    name = f'tables-{tag}-hole-{hole:#x}-cpl{cpl}'
                    c = dict(name=name, regs={7: hole + 0x800}, fault=13, insn='mov rax, [rdi]')
                    yield probed('hole', name, c, cpl, alias, None)
            # The code TLB's block: a known deviation for loads (frame-keyed plan 2.3: the frames of the vCPU's own translations'
            # pages, the same class as the readable tables; at CPL 0 since U6, `crates/host/src/memory.rs` `guest_state_alias`).
            # The slot is non-canonical, and generated code makes no canonical check of its own: x86 would #GP. A store at
            # either CPL still #GPs without effects (the block is read-only).
            for kind, cpl, store in [('load', 0, False), ('load', 3, False), ('store', 0, True), ('store', 3, True)]:
                name = f'tables-{tag}-ctlb-{kind}-cpl{cpl}'
                c = dict(name=name, regs={7: ctlb + 0x800, 3: logic.MARKER}, fault=13,
                         insn='mov [rdi], rbx' if store else 'mov rax, [rdi]')
                yield probed('ctlb', name, c, cpl, alias, store)
        if p.samples:
            names = [f'random-transitions-{i}-n{1 if i % 2 == 0 else 4}' for i in range(p.samples)]
            runs = tuple(run(name, logic.transition_program(1 if i % 2 == 0 else 4, i % 2 * 3)) for i, name in enumerate(names))
            yield Group('random-transitions', checks=(*names, 'random-selection-sanity'), runs=runs,
                        data=('random', [(name, 1 if i % 2 == 0 else 4) for i, name in enumerate(names)]))

    def judge(self, ctx, case, group, results):
        def report(run):
            r = results[run]
            return r.report if r.status == 0 else None, r.status

        def check(name, errors, classification=''):
            return Check(name, 'fail' if errors else 'match', errors, classification)

        kind, *data = group.data
        if kind == 'transitions':
            n, alias = data
            got, rc = report('vm')
            yield check(group.name, logic.transition_judge(got, n, alias) if got else [f'driver failed: {rc}'],
                        'known selected-page deviation plus private-frame and transition checks')
        elif kind == 'tables':
            alias, = data
            got, rc = report('vm')
            yield check(group.name, logic.table_judge(got, alias) if got else [f'driver failed: {rc}'],
                        'known deviation: a space reads its own class\'s dispatcher tables')
        elif kind == 'random':
            sampled = []
            for name, n in data[0]:
                got, rc = report(name)
                errors = logic.transition_judge(got, n) if got else [f'driver failed: {rc}']
                values = [logic.strict.ref.num(c['guest_state_alias']) for c in got.get('cpus', [got])] if got else []
                if values:
                    sampled.append(values[0])
                yield check(name, errors, f'selected aliases {list(map(hex, values))}')
            if sampled:
                yield check('random-selection-sanity', [] if len(sampled) < 2 or len(set(sampled)) > 1 else ['all VMs reused one alias'],
                            f'{len(set(sampled))} unique of {list(map(hex, sampled))}; finite sampling only checks startup variation; '
                            'entropy strength is established by the OS API and mapping tests')
        else:
            c, cpl, alias, extra = data
            text, at, end = logic.strict.description(c, cpl)
            before, rc0 = report('prefix')
            got, rc = report('probe')
            if kind == 'page':
                offset, store = extra
                classification = 'known selected-page deviation' if offset == 0 else 'architectural GP'
                if not before or before['stop'] != 'reached' or not got:
                    errors = [f'prefix/probe failed: {rc0}/{rc}']
                elif offset == 0:
                    errors = logic.alias_errors(before, alias) + logic.selected_judge(before, got, end, alias, store)
                    if not logic.strict.judge(c, before, got, at, end):
                        errors.append('strict architectural oracle unexpectedly accepted the selected-page hole')
                else:
                    errors = logic.alias_errors(before, alias) + logic.alias_errors(got, alias) + logic.strict.judge(c, before, got, at, end)
                yield check(group.name, errors, classification)
            elif kind == 'hole':
                errors = ([f'prefix/probe failed: {rc0}/{rc}'] if not before or before['stop'] != 'reached' or not got
                          else logic.alias_errors(got, alias) + logic.strict.judge(c, before, got, at, end))
                yield check(group.name, errors, 'architectural GP')
            else:
                store = extra
                if not before or before['stop'] != 'reached' or not got:
                    yield check(group.name, [f'prefix/probe failed: {rc0}/{rc}'])
                elif not store:
                    cpu = got.get('cpus', [got])[0]
                    errors = logic.alias_errors(got, alias)
                    if cpu['stop'] != 'reached' or logic.strict.ref.num(cpu['rip']) != end:
                        errors.append(f'CPL {cpl} load of the code TLB did not complete: {cpu["stop"]} {cpu.get("fault")} '
                                      '(known deviation changed)')
                    yield check(group.name, errors, "known deviation: a space reads its code TLB (a non-canonical address)")
                else:
                    yield check(group.name, logic.alias_errors(got, alias) + logic.strict.judge(c, before, got, at, end), 'architectural GP')
