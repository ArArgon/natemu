#!/usr/bin/env python3
"""f80.S and f80r.S -> fexc_f80.inc: each operation's words with the positions of its temporaries and register operands
(each assembled under two register choices). f80_gen.py SHIM_FOLDER."""
import re, subprocess, sys, tempfile, os
shim = sys.argv[1]
def build(src, temps, inputs, *more):
    with tempfile.TemporaryDirectory() as d:
        o = os.path.join(d, 'o.o')
        subprocess.check_call(['clang', '-target', 'arm64-apple-macos13', '-c', os.path.join(shim, src), '-o', o, *more]
                              + [f'-DT{i}={temps + i}' for i in range(6)] + [f'-DI{i}={inputs + i}' for i in range(4)])
        syms = {l.split()[2]: int(l.split()[0], 16) for l in subprocess.check_output(['nm', o], text=True).splitlines() if len(l.split()) == 3}
        dump = subprocess.check_output(['otool', '-t', '-X', o], text=True).split('\n')
        return syms, [int(w, 16) for l in dump for w in l.split()[1:]]
lines = ['// Generated from f80.S and f80r.S by f80_gen.py: do not edit.',
         '// Regs: four bits for the register field at bit 0, 5, 10 and 16: 0 fixed, 1..6 temporary T0.., 7..10 operand I0...',
         'struct FexcF80Word { uint32_t Word; uint16_t Regs; };']
def emit(src, *more, only=None, prefix='F80_'):
    (sa, a), (sb, b) = build(src, 9, 20, *more), build(src, 19, 4, *more)
    assert sa == sb and len(a) == len(b)
    for n, at in sorted(sa.items(), key=lambda x: x[1]):
        if n + '_end' not in sa: continue
        name = re.sub('^_f80r?_', '', n)
        if only and name not in only: continue
        ws, used = [], 0
        for x, y in zip(a[at // 4:sa[n + '_end'] // 4], b[at // 4:sa[n + '_end'] // 4]):
            t = 0
            for i, p in enumerate((0, 5, 10, 16)):
                f, h = x >> p & 31, y >> p & 31
                if f != h:
                    k = f - 9 + 1 if h - f == 10 and 9 <= f <= 14 else f - 20 + 7 if f - h == 16 and 20 <= f <= 23 else None
                    assert k, (n, hex(x), hex(y))
                    t |= k << 4 * i; y += (f - h) << p
                    if k <= 6: used = max(used, k)
            assert x == y, (n, hex(x), hex(y))
            ws.append(f'{{0x{x:08x},0x{t:04x}}}')
        lines.append(f'constexpr FexcF80Word Fexc{prefix}{name}[] = {{   // {len(ws)} words, {used} temporaries')
        lines.extend(['  ' + ','.join(ws[i:i + 8]) + ',' for i in range(0, len(ws), 8)] + ['};'])
        print(prefix + name, len(ws), used)
emit('f80.S')
emit('f80.S', '-DREG', only=('st64', 'st32', 'cmp'), prefix='F80R_')
emit('f80r.S', prefix='F80R_')
open(os.path.join(shim, 'fexc_f80.inc'), 'w').write('\n'.join(lines) + '\n')
