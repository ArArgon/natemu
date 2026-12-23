#!/usr/bin/env python3
"""The replay gate (tools/fexc/README.md, "Replay gate") as one check: a change to fexc, the shim, the FEX fork or the
feature tables that must not change 64-bit output is shown by sending the requests a boot made to the compiler before the
change and to the one after it, and comparing every reply whole (status, report, object, extent, args_read).

Run by the framework (tests/static/fexc_replay.py): `--old32` and `--program32` below are what it gives compare() and record().

It first records the stream: the Debian kernel and installer initrd booted at 1 vCPU to a busybox `poweroff -f`
(run_boot_smoke.py's boot) with the persistent cache off, so every request reaches the compiler, under
`debug.translation.record_requests` (the host appends each request body as it posts it: u32 length, then the body). Both compilers then
answer the stream as `fexc --serve` over the pipe (the channel transport has its own check, test_channel.py).
Exit 1 unless the stream holds requests and no reply differs; OLD and NEW the same binary is the self-check. (An OLD
from before lazy-exceptions A0 writes a PC table NEW does not: its replies are compared as A0 would write them,
without_pc_table.) The stream is
several hundred MiB: it stays in DIR, which the framework deletes after a pass.

--program32 FILE.asm (M2): the recording boot also runs that static 32-bit program (assembled with nasm, appended to
the initrd as run_boot_smoke.py's i386 case does), so the stream mixes 64-bit and 32-bit requests. NEW answers them all,
in the recorded order, from one process; OLD answers only the 64-bit ones, since the compiler on `main` refuses 32-bit
code until M2 merges (then OLD can answer them too: drop the filter). So the check also shows that a 64-bit reply does
not depend on 32-bit requests answered before it by the same compiler process. The program must print its `natemu-i386-ok`, and a stream without a 32-bit request fails.

--old32 FEXC: that compiler answers the 32-bit requests too, and each of NEW's 32-bit replies must be its reply or differ
only as only_moves allows (32-bit code's one guest-RIP move form, `movz w; movk w, lsl #16; nop`); each such reply changed
in one place (mutations) must then be reported, and the code bytes of both are summed (the form's growth). A stream of
32-bit requests alone: the host's `pic32_survey` (crates/host/src/execution.rs) records one offline."""
import argparse, json, os, pathlib, re, struct, subprocess, sys
from fexc_compile import answer, rip_entries, serve

MARKER = 'natemu-replay-recorded'
CMDLINE = f'console=ttyS0 earlyprintk=serial mitigations=off nokaslr rdinit=/bin/busybox -- sh -c "echo {MARKER}; poweroff -f"'


def newc(name, mode, data):
    """An uncompressed initramfs (cpio newc) holding one file."""
    out = b''
    for k, (n, m, d) in enumerate([(name, mode, data), ('TRAILER!!!', 0, b'')]):
        head = b'070701' + b''.join(b'%08X' % f for f in [k + 1, m, 0, 0, 1, 0, len(d), 0, 0, 0, 0, len(n) + 1, 0]) + n.encode() + b'\0'
        out += head + bytes(-len(head) % 4) + d + bytes(-len(d) % 4)
    return out


def record(a):
    stream = a.out / 'requests.stream'
    stream.unlink(missing_ok=True)
    launch = a.launch
    cmdline = CMDLINE
    if a.program32:
        subprocess.run(['nasm', '-f', 'bin', '-o', a.out / 'program32', a.program32], check=True)
        base = pathlib.Path(launch.get('boot.kernel.initrd')).read_bytes()
        initrd = a.out / 'initrd-32'
        initrd.write_bytes(base + bytes(-len(base) % 4) + newc('program32', 0o100755, (a.out / 'program32').read_bytes()))
        launch.set('boot.kernel.initrd', str(initrd))
        cmdline = CMDLINE.replace('echo ', '/program32; echo ')
    launch.set('boot.kernel.cmdline', cmdline).set('debug.translation.record_requests', str(stream))
    launch.set('serial.output', str(a.out / 'record.serial'))
    with a.natemu(launch, 'record') as vm:
        status = vm.wait(a.timeout)
        if status is None: vm.stop(); sys.exit(f'recording boot failed: no end within {a.timeout} s')
    serial = (a.out / 'record.serial').read_text(errors='replace') if (a.out / 'record.serial').exists() else ''
    if status or not any(line.strip() == MARKER for line in serial.splitlines()):
        sys.exit(f'recording boot failed: exit {status}, {vm.stderr().strip()[-400:]}')
    if a.program32 and not any(line.strip() == 'natemu-i386-ok' for line in serial.splitlines()):
        sys.exit('recording boot: the 32-bit program did not print natemu-i386-ok')
    return stream


MAGIC = b'NFXOBJ\0\x01'


NOP, NONE32, X87_INT64 = 0xd503201f, 0xffffffff, 0xc0000001
GUEST_RIP_LITERAL, GUEST_RIP_MOVE = 1, 3
STUB = {6, 7, 11, 14, 15, 16, 17, 19, 20, 21, 22, 23, 25, 26, 27, 28}   # natemu_abi::code_object::kind::is_stub_kind


def bitmask(w, sf):
    """The value of A64's logical immediate in `w` (N:immr:imms), at 64 or 32 bits."""
    n, immr, imms = w >> 22 & 1, w >> 16 & 63, w >> 10 & 63
    x = (n << 6 | (~imms & 63))
    size = 1 << (x.bit_length() - 1)
    ones = (imms & (size - 1)) + 1
    r = immr & (size - 1)
    elem = (1 << ones) - 1
    elem = (elem >> r | elem << (size - r)) & ((1 << size) - 1)
    width = 64 if sf else 32
    return sum(elem << (size * k) for k in range(width // size))


def move_value(code, at, reg):
    """FEX's move into `reg` at `at` (movz/movn/orr #bitmask, then movk; natemu_abi::execution::move_value): (bytes, value)."""
    u = lambda o: struct.unpack_from('<I', code, o)[0]
    w = u(at)
    sf = w >> 31
    mask = (1 << 64) - 1 if sf else 0xffffffff
    imm, sh = w >> 5 & 0xffff, 16 * (w >> 21 & 3)
    if w & 31 != reg: return None
    if w & 0x7f800000 == 0x12800000: v = ~(imm << sh) & mask
    elif w & 0x7f800000 == 0x52800000: v = imm << sh
    elif w & 0x7f800000 == 0x32000000 and w >> 5 & 31 == 31: v = bitmask(w, sf) & mask
    else: return None
    end = at + 4
    while end + 4 <= len(code) and u(end) & 0xff80001f == (0x72800000 | sf << 31 | reg):
        k = u(end); sh = 16 * (k >> 21 & 3)
        v = (v & ~(0xffff << sh) | (k >> 5 & 0xffff) << sh) & mask
        end += 4
    return end - at, v


def move32(code, at, reg):
    """32-bit code's one guest-RIP move (natemu_abi::execution::move32_value): `movz w; movk w, lsl #16; nop`, or None."""
    if at + 12 > len(code): return None
    z, k, n = struct.unpack_from('<III', code, at)
    if z & 0xffe0001f != 0x52800000 | reg or k & 0xffe0001f != 0x72a00000 | reg or n != NOP: return None
    return z >> 5 & 0xffff | (k >> 5 & 0xffff) << 16


# A64's PC-relative words: (mask, value, field's low bit, field bits; ADR's split field below).
PCREL = ((0x7c000000, 0x14000000, 0, 26), (0xff000010, 0x54000000, 5, 19), (0x7e000000, 0x34000000, 5, 19),
         (0x7e000000, 0x36000000, 5, 14), (0x3b000000, 0x18000000, 5, 19))


def pcrel(w):
    """The byte offset a PC-relative word reaches and the word with that field cleared, or None."""
    if w & 0x9f000000 == 0x10000000:   # adr
        imm = (w >> 5 & 0x7ffff) << 2 | w >> 29 & 3
        return imm - (1 << 21) if imm >> 20 else imm, w & ~(0x7ffff << 5 | 3 << 29)
    for mask, value, lo, bits in PCREL:
        if w & mask == value:
            f = w >> lo & ((1 << bits) - 1)
            return 4 * (f - (1 << bits) if f >> (bits - 1) else f), w & ~(((1 << bits) - 1) << lo)
    return None


def without_pc_table(reply):
    """Lazy-exceptions A0 (object version 5, 32-bit 8): an intended change of the object, bounded here. A reply of a compiler
    before it (object version 4 or 7, with a PC table of its own) as A0's compiler writes it: the PC table dropped, header
    words +72 and +76 zero, the relocations moved up to its place, the version one higher and the sizes fixed; everything
    else byte for byte. Only when the table is FEX's RIP stream in the code's tail entry for entry (native and guest offsets;
    its CF byte 0, 1 or 2): any other reply is returned as it is, and so differs from NEW's. A reply of A0's compiler and one
    with no object are returned as they are too (after A0 reaches main both compilers write version 5: nothing changes)."""
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    if len(reply) < 20 or u32(reply, 0) != 0: return reply
    at = 20 + u32(reply, 4)
    o = reply[at:]
    if len(o) < 128 or o[:8] != MAGIC or len(o) != u32(reply, 8) or u32(o, 8) not in (4, 7): return reply
    po, pn, ro, rn = u32(o, 72), u32(o, 76), u32(o, 80), u32(o, 84)
    if po < u32(o, 64) + 40 * u32(o, 68) or ro < po + 12 * pn or ro + 16 * rn != len(o): return reply
    pcs = [struct.unpack_from('<IIB3x', o, po + 12 * k) for k in range(pn)]
    code = o[u32(o, 40):][:u32(o, 44)]
    if len(code) < 4 or len(code) < u32(code, 0) + 40: return reply
    tail = u32(code, 0)   # (FEX's block header word: its tail's offset)
    entries, _ = rip_entries(code, tail + u32(code, tail + 28), u32(code, tail + 24))
    if entries != [(n, g) for n, g, _ in pcs] or any(c > 2 for _, _, c in pcs): return reply
    new = bytearray(o[:po] + o[ro:])
    struct.pack_into('<I', new, 8, u32(o, 8) + 1); struct.pack_into('<III', new, 72, 0, 0, po); struct.pack_into('<I', new, 16, len(new))
    head = bytearray(reply[:at]); struct.pack_into('<I', head, 8, len(new))
    return bytes(head) + bytes(new)


SETTING_REGION = 16   # crates/abi code_object::SETTING_REGION


def with_v6_version(old, new):
    """Stage 2 Variant C regions (object version 6): an intended version bump of 64-bit objects, bounded here.
    Rewrites OLD's 64-bit header word +8 from 5 to 6 only when OLD is version 5, NEW is version 6, both are 64-bit,
    both have zero region fields (`stops_offset`, `stops_count`, `span_lo`, and `settings & SETTING_REGION`), and
    every other byte of the reply (head, JSON, header, code, sites, relocations) is identical. Any other reply is
    returned unchanged, so any real difference is still reported."""
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    u16 = lambda b, o: struct.unpack_from('<H', b, o)[0]
    if len(old) < 20 or len(old) != len(new) or u32(old, 0) != 0 or old[:20] != new[:20]:
        return old
    at = 20 + u32(old, 4)
    if old[20:at] != new[20:at]:
        return old
    oo, on = old[at:], new[at:]
    if len(oo) < 128 or oo[:8] != MAGIC or on[:8] != MAGIC or len(oo) != u32(old, 8):
        return old
    if u32(oo, 8) != 5 or u32(on, 8) != 6 or u32(oo, 20) != 64 or u32(on, 20) != 64:
        return old
    if (u32(oo, 72) or u32(oo, 76) or u16(oo, 122) or oo[111] & SETTING_REGION or
            u32(on, 72) or u32(on, 76) or u16(on, 122) or on[111] & SETTING_REGION):
        return old
    if oo[:8] != on[:8] or oo[12:] != on[12:]:
        return old
    out = bytearray(old)
    struct.pack_into('<I', out, at + 8, 6)
    return bytes(out)


def first_difference(a, b):
    return next((k for k, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))


def parse(reply):
    """A reply's parts (fexc.cpp --serve): its 20-byte head, JSON, object header, code and the site, PC and relocation
    tables as records; None for a reply with no object."""
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    if len(reply) < 20 or u32(reply, 0) != 0: return None
    at = 20 + u32(reply, 4)
    o = reply[at:]
    if o[:8] != MAGIC or len(o) != u32(reply, 8): return None
    h = o[:128]
    table = lambda off, size: [o[u32(h, off) + size * k:u32(h, off) + size * (k + 1)] for k in range(u32(h, off + 4))]
    return reply[:20], reply[20:at], h, o[u32(h, 40):][:u32(h, 44)], table(64, 40), table(72, 12), table(80, 16)


def only_moves(old, new):
    """32-bit code shared position-independent (fexc: every guest-RIP move of 32-bit code is `movz w; movk w, lsl #16;
    nop`, FEX's InsertGuestRIPMove under fexc_bits32): None when NEW's reply is OLD's but for that, else what else
    differs. Each of OLD's moves (FEX's LoadConstant form: one or two words) is NEW's three words building the same value
    in the same register, at the offset OLD's maps to; every other word of the code is the same, or a PC-relative word
    (b, b.cond, cbz/cbnz, tbz/tbnz, adr, ldr literal) of the same form whose target maps to its target (a far form FEX
    restarted to, its range exceeded by the longer code, is a real difference: reported); the zero words before FEX's tail
    may differ in number; the tail is the same but for its size, its RIP-reconstruction entries the same with their host
    offsets mapped; the head, JSON, header (but its sizes, offsets and the code's size), every site, PC entry and
    relocation the same with their native offsets mapped."""
    a, b = parse(old), parse(new)
    if a is None or b is None: return 'no object in a reply' if old != new else None
    (ha, ja, Ha, ca, sa, pa, ra), (hb, jb, Hb, cb, sb, pb, rb) = a, b
    u32 = lambda c, o: struct.unpack_from('<I', c, o)[0]
    if ha[:8] != hb[:8] or ha[12:20] != hb[12:20] or ja != jb: return 'the status, report, extent or args_read differ'
    # (Header words that move with the code: +16 total_size and +44 code_size, which the longer code changes (the parts they
    # cover are compared below), +64/+72/+80 the tables' offsets behind it, +48/+52/+56 code offsets, mapped below.)
    for o in range(0, 128, 4):
        if o not in (16, 44, 48, 52, 56, 64, 72, 80) and u32(Ha, o) != u32(Hb, o): return f'header word +{o}'
    if len(sa) != len(sb) or len(pa) != len(pb) or len(ra) != len(rb): return 'the number of sites, PC entries or relocations'
    # The moves, in OLD's offset order: (OLD offset, OLD bytes, NEW offset).
    edits, shift = [], 0
    for x, y in sorted(zip(ra, rb), key=lambda r: u32(r[0], 0)):
        if x[4:] != y[4:]: return 'a relocation differs'
        if x[4] != GUEST_RIP_MOVE: continue
        o, n, reg, value = u32(x, 0), u32(y, 0), x[5], struct.unpack_from('<Q', x, 8)[0]
        # (OLD's move: FEX's LoadConstant form, or already the one form, as in a self-check of NEW against itself.)
        m = (12, value) if move32(ca, o, reg) == value else move_value(ca, o, reg)
        if m is None or m[1] != value or n != o + shift or move32(cb, n, reg) != value:
            return f'the move at +{o:#x} (NEW +{n:#x}) is not the same value in the one form'
        edits.append((o, m[0], n)); shift += 12 - m[0]
    tail = (u32(ca, 0), u32(cb, 0))   # FEX's block header word: the offset of its tail (JITCodeTail)

    def code_at(x):
        """NEW's offset of OLD's offset `x` in the code before the tail (a word boundary outside a move's later words), or None."""
        d = 0
        for o, size, n in edits:
            if o < x < o + size: return None
            if o == x: return n
            if o + size <= x: d = n + 12 - (o + size)
        return x + d
    at = lambda x: x - tail[0] + tail[1] if x >= tail[0] else code_at(x)
    # The code before the tail: OLD's last non-zero word maps to NEW's.
    end = [t for t in tail]
    for k, c in enumerate((ca, cb)):
        while end[k] > 4 and u32(c, end[k] - 4) == 0: end[k] -= 4
    if code_at(end[0]) != end[1]: return f'the code before the tail: {end[0]:#x} | {end[1]:#x}'
    moves = {o: size for o, size, _ in edits}
    x = 4
    while x < end[0]:
        if x in moves: x += moves[x]; continue
        y, wa, wb = at(x), u32(ca, x), u32(cb, at(x))
        pa_, pb_ = pcrel(wa), pcrel(wb)
        # (A PC-relative word is checked by its target whether or not its words differ: one that spans a move must change.)
        if wa != wb or pa_ is not None:
            if pa_ is None or pb_ is None or pa_[1] != pb_[1] or at(x + pa_[0]) != y + pb_[0]:
                far = pa_ is not None and pb_ is not None and wa >> 24 in (0x34, 0x35, 0x36, 0x37, 0xb4, 0xb5, 0xb6, 0xb7) and pb_[0] == 8
                return (f'a far form at +{x:#x} (NEW +{y:#x}): FEX restarted with it' if far else
                        f'the code differs at +{x:#x} (NEW +{y:#x}): {wa:08x} | {wb:08x}')
        x += 4
    # The tail: its size, then the same fields, its RIP entries mapped, zero padding.
    ta, tb = ca[tail[0]:], cb[tail[1]:]
    if len(ta) < 40 or len(tb) < 40 or ta[8:40] != tb[8:40]: return 'the tail differs'
    n, off = u32(ta, 24), u32(ta, 28)
    ea, enda = rip_entries(ta, off, n)
    eb, endb = rip_entries(tb, off, n)
    if ea is None or eb is None or [(at(h), g) for h, g in ea] != eb: return 'the RIP entries differ'
    if ta[enda:].strip(b'\0') or tb[endb:].strip(b'\0'): return 'the bytes after the RIP entries'
    same = lambda x, y: x == y == NONE32 or (x != NONE32 and at(x) == y)
    for x, y in zip(sa, sb):
        nat = (0, 12) + ((8,) if x[20] in STUB and u32(x, 8) != X87_INT64 else ())
        if x[20] == 25:   # SEGMENT: imm is the native continuation after its guard
            nat += (16,)
        if any(not same(u32(x, k), u32(y, k)) for k in nat) or any(x[k:k + 4] != y[k:k + 4] for k in range(4, 40, 4) if k not in nat):
            return 'a site record differs'
    if any(not same(u32(x, 0), u32(y, 0)) or x[4:] != y[4:] for x, y in zip(pa, pb)): return 'a PC entry differs'
    if any(not same(u32(x, 0), u32(y, 0)) for x, y in zip(ra, rb)): return 'a relocation offset differs'
    for o in (48, 52, 56):
        if not same(u32(Ha, o), u32(Hb, o)): return f'header word +{o} does not map'
    return None


def mutations(reply):
    """NEW's reply changed in one place each, each a change only_moves must report: a move's value, the `nop` after it, a
    word of the code, a PC-relative word's target, a site's native offset."""
    p = parse(reply)
    if p is None: return []
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    head, json, h, code, sites, pcs, relocs = p
    base = 20 + len(json) + u32(h, 40)   # the code's offset in the reply
    def poke(o, f):
        b = bytearray(reply); struct.pack_into('<I', b, o, f(u32(reply, o))); return bytes(b)
    out = []
    moves = [u32(r, 0) for r in relocs if r[4] == GUEST_RIP_MOVE]
    if moves:
        out += [poke(base + moves[0] + 4, lambda w: w ^ 1 << 5), poke(base + moves[0] + 8, lambda w: 0xaa0003e0)]
    inside = {m + k for m in moves for k in (0, 4, 8)}
    words = [o for o in range(4, u32(code, 0), 4) if o not in inside and u32(code, o)]
    if words: out.append(poke(base + words[len(words) // 2], lambda w: w ^ 1 << 12))
    def retarget(w):   # the target one unit on: b's field is at bit 0, adr's low bits at 29, the others' at bit 5
        return w + 1 if w & 0x7c000000 == 0x14000000 else w + (1 << 29) if w & 0x9f000000 == 0x10000000 else w + (1 << 5)
    rel = [o for o in words if pcrel(u32(code, o)) and pcrel(u32(code, o))[0]]
    if rel: out.append(poke(base + rel[0], retarget))
    # A PC-relative word over a move, its target 4 bytes short (OLD's own word where OLD's move was one word shorter).
    span = [o for o in rel if any(min(o, o + pcrel(u32(code, o))[0]) < m < max(o, o + pcrel(u32(code, o))[0]) for m in moves)]
    if span:
        o = span[0]
        def shorter(w, back=pcrel(u32(code, o))[0] < 0):
            unit = 1 if w & 0x7c000000 == 0x14000000 else 1 << 5   # 4 bytes: b's field at bit 0, adr's high bits and the others' at 5
            return (w + unit if back else w - unit) & 0xffffffff
        out.append(poke(base + o, shorter))
    if sites: out.append(poke(20 + len(json) + u32(h, 64), lambda w: w + 4))
    return out


def compare(a, stream):
    """1 unless the stream holds requests and no reply differs (the module's docstring)."""
    old, new = serve(a.old), serve(a.fexc)
    old32 = serve(a.old32) if a.old32 else None
    n = differ = n32 = v6_version = 0
    same32 = moves32 = differ32 = uncaught = 0
    size32 = [0, 0]   # the 32-bit replies' code bytes, OLD32's and NEW's
    code_size = lambda r: (lambda p: len(p[3]) if p else 0)(parse(r))
    with open(stream, 'rb') as f:
        while head := f.read(4):
            rec = head + f.read(struct.unpack('<I', head)[0])
            n += 1
            args = rec[8:8 + struct.unpack('<I', rec[4:8])[0]]
            if b'--bitness\x0032\0' in args:        # NEW only (and --old32): main's compiler refuses 32-bit code
                n32 += 1
                rn = answer(new, rec)
                if old32:
                    ro = answer(old32, rec)
                    size32[0] += code_size(ro); size32[1] += code_size(rn)
                    why = only_moves(ro, rn)
                    if why is not None:
                        differ32 += 1
                        if differ32 <= 5:
                            print(f'request {n} (32-bit) differs ({why[:400]}): ' + args[:60].replace(b'\0', b' ').decode(errors='replace'))
                    else:
                        same32 += ro == rn; moves32 += ro != rn
                        # (The check, shown to fail: each change of NEW's reply in one place is reported.)
                        missed = [k for k, m in enumerate(mutations(rn)) if only_moves(ro, m) is None]
                        if missed:
                            uncaught += 1
                            if uncaught <= 5: print(f'request {n} (32-bit): mutations {missed} not reported')
                continue
            ro, rn = without_pc_table(answer(old, rec)), answer(new, rec)
            if ro != rn:
                ro_v6 = with_v6_version(ro, rn)
                if ro_v6 != ro:
                    v6_version += 1
                    ro = ro_v6
            if ro != rn:
                differ += 1
                if differ <= 5:
                    print(f'request {n} differs (first at byte {first_difference(ro, rn)}, {len(ro)} | {len(rn)} bytes): ' +
                          args[:60].replace(b'\0', b' ').decode(errors='replace'))
    for p in (old, new, old32):
        if p: p.stdin.close(); p.wait()
    same = os.path.realpath(a.old) == os.path.realpath(a.fexc)
    print(f'replay: {n} requests ({stream.stat().st_size >> 20} MiB), {differ} differences' +
          (f'; {v6_version} normalized for object version 5->6 (with_v6_version)' if v6_version else '') +
          (' (OLD is NEW: the self-check only)' if same else '') +
          (f'; {n32} of them for 32-bit code, answered by NEW only (none compared: --old32 compares them)' if n32 and not old32 else ''))
    if old32:
        growth = 100 * (size32[1] - size32[0]) / max(size32[0], 1)
        print(f'32-bit: {n32} requests: {same32} replies the same, {moves32} differ only by moves (only_moves), {differ32} otherwise; '
              f'{uncaught} with a mutation not reported; code bytes {size32[0]} -> {size32[1]} ({growth:+.2f}%)')
    return 1 if differ or not n or (a.program32 and not n32) or (old32 and (differ32 or uncaught or not n32)) else 0

