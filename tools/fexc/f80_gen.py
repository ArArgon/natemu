#!/usr/bin/env python3
"""f80.S -> fexc_f80.inc: each operation's words with the positions of its temporaries (assembled under two register choices)."""
import re, struct, subprocess, sys, tempfile, os
src, out = sys.argv[1:3]
def build(base):
    with tempfile.TemporaryDirectory() as d:
        o = os.path.join(d, 'o.o')
        subprocess.check_call(['clang', '-target', 'arm64-apple-macos13', '-c', src, '-o', o] + [f'-DT{i}={base+i}' for i in range(6)])
        syms = {l.split()[2]: int(l.split()[0], 16) for l in subprocess.check_output(['nm', o], text=True).splitlines() if len(l.split()) == 3}
        dump = subprocess.check_output(['otool', '-t', '-X', o], text=True).split('\n')
        assert not re.search(r'\d', subprocess.check_output(['otool', '-r', o], text=True).split('\n', 1)[1].strip() or ''), 'relocations'
        words = [int(w, 16) for l in dump for w in l.split()[1:]]
        return syms, words
sa, a = build(9)
sb, b = build(19)
assert sa == sb and len(a) == len(b)
lines = ['// Generated from f80.S by f80_gen.py: do not edit.', 'struct FexcF80Word { uint32_t Word; uint8_t Temps; };   // Temps: bit i set, the register field at bit {0, 5, 10, 16}[i] is temporary (field - 9)']
for n, at in sorted(sa.items(), key=lambda x: x[1]):
    if n + '_end' not in sa: continue
    ws, used = [], 0
    for x, y in zip(a[at // 4:sa[n + '_end'] // 4], b[at // 4:sa[n + '_end'] // 4]):
        t = 0
        for i, p in enumerate((0, 5, 10, 16)):
            f, h = x >> p & 31, y >> p & 31
            if f != h:
                assert h - f == 10 and 9 <= f <= 14, (n, hex(x), hex(y))
                t |= 1 << i; used = max(used, f - 8); y = y - (10 << p)
        assert x == y, (n, hex(x), hex(y))
        ws.append(f'{{0x{x:08x},{t}}}')
    lines.append(f'constexpr FexcF80Word Fexc{n[1:].replace("f80_", "F80_")}[] = {{   // {len(ws)} words, {used} temporaries')
    lines += ['  ' + ','.join(ws[i:i + 8]) + ',' for i in range(0, len(ws), 8)] + ['};']
    print(n, len(ws), used)
open(out, 'w').write('\n'.join(lines) + '\n')
