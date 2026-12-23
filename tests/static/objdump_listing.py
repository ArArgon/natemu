"""Reads an `objdump -d` listing of the resident."""
import re
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401


def parse(text):
    """Functions (name -> [(address, normalized instruction)]) and literal words (address -> 32-bit value) of an
    `objdump -d -C --no-show-raw-insn` listing; names drop LLVM's ` (.llvm.N)` suffix."""
    funcs, words, current = {}, {}, None
    for line in text.splitlines():
        if m := re.match(r'^([0-9a-f]+) <(.+)>:$', line):
            # Two codegen units may each keep a copy of one function (one of them with the suffix): later copies of a
            # name are keyed `name #2`, ... so each is analysed at its own address.
            name, k = re.sub(r' \(\.llvm\.\d+\)$', '', m[2]), 1
            while funcs.get(key := name if k == 1 else f'{name} #{k}'):
                k += 1
            current = funcs.setdefault(key, [])
        elif m := re.match(r'^\s*([0-9a-f]+):\s+(?:[0-9a-f]{2} ){4}\s*\.word\s+(0x[0-9a-f]+)', line):
            words[int(m[1], 16)] = int(m[2], 16)
        elif (m := re.match(r'^\s*([0-9a-f]+):\s+(\S+)(?:\s+([^/]*?))?\s*(?://.*)?$', line)) and current is not None:
            current.append((int(m[1], 16), f'{m[2].lower()} {(m[3] or "").lower()}'.strip()))
    return funcs, words
