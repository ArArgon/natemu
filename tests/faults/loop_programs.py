"""Structured loop programs (plain instructions, counted loops, leaf calls) in two forms: the looping one the VM runs and its
unrolling, a straight line with the same effects."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import gen_slice1 as gen
import ref

CODE, DATA, STACK = 0x100000, 0x200000, 0x300000


class Form:
    """Emits the looping (`loop=True`) or unrolled form of a structured program."""
    def __init__(self, functions, loop, returns=None):
        self.functions, self.loop, self.returns, self.lines, self.labels = functions, loop, returns or {}, [], 0

    def label(self):
        self.labels += 1
        return f'l{self.labels}'

    def emit(self, items):
        for item in items:
            if isinstance(item, str):
                self.lines.append(item)
            elif item[0] == 'loop':
                _, reg, trips, body = item
                self.lines.append(f'mov {reg}, {trips}')
                top = self.label()      # labels are numbered alike in both forms
                if self.loop:
                    self.lines.append(f'{top}:'); self.emit(body); self.lines += [f'dec {reg}', f'jnz {top}']
                else:
                    start = self.labels
                    for _ in range(trips):     # each copy numbers its labels as the looping form's one body
                        self.labels = start
                        self.emit(body); self.lines.append(f'dec {reg}')
            elif item[0] == 'call':
                back = self.label()     # the looping form's return address
                if self.loop:
                    self.lines += [f'call {item[1]}', f'{back}:']
                else:
                    self.lines.append(f'push {self.returns[back]:#x}')
                    self.emit(self.functions[item[1]]); self.lines.append('lea rsp, [rsp + 8]')
            elif item[0] == 'gap':      # ends the block with a jump over `item[1]` bytes that never execute
                after = self.label()
                if self.loop:
                    self.lines += [f'jmp {after}'] + ([f'.fill {item[1]}, 1, 0xcc'] if item[1] else []) + [f'{after}:']

    def program(self, main):
        self.emit(main)
        if self.loop and self.functions:
            self.lines.append('jmp end')
            for name, body in self.functions.items():
                self.lines.append(f'{name}:'); self.emit(body); self.lines.append('ret')
            self.lines.append('end:')
        return self.lines


def build(probe):
    """(looping program description, unrolled reference program, end RIP of the looping form)."""
    functions, main = probe.get('functions', {}), probe['main']
    assert all(isinstance(i, str) for body in functions.values() for i in body), 'leaf functions of plain instructions only'
    looping, labels = ref.assemble('\n'.join(Form(functions, True).program(main)), labels=True)
    returns = {name: CODE + offset for name, offset in labels.items()}
    unrolled = Form(functions, False, returns).program(main)
    code = ref.assemble('\n'.join(unrolled))
    common = {'rip': CODE, 'gpr': probe['gpr'], 'rflags': 0, 'memory': probe['memory']}
    reference = {'name': probe['name'], 'code': code.hex(), 'insns': [gen.annotate(t) for t in unrolled], **common}
    return {'name': probe['name'], 'code': looping.hex(), **common}, reference, CODE + len(looping)
