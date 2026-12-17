#!/usr/bin/env python3
"""The replay gate (tools/fexc/README.md, "Replay gate") as one check: a change to fexc, the shim, the FEX fork or the
feature tables that must not change 64-bit output is shown by sending the requests a boot made to the compiler before the
change and to the one after it, and comparing every reply whole (status, report, object, extent, args_read).

    replay.py --fexc NEW --old OLD --stub NATEMU --launch FILE --out DIR
    replay.py --fexc NEW --old OLD --stream FILE              (a stream recorded earlier, record_requests' format)

Without --stream it records one first: the Debian kernel and installer initrd booted at 1 vCPU to a busybox `poweroff -f`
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
    from testkit.launch import Natemu
    from testkit.launchfile import LaunchFile
    stream = a.out / 'requests.stream'
    stream.unlink(missing_ok=True)
    launch = LaunchFile.load(a.launch)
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
    with Natemu(a.stub, launch, a.out / 'record') as vm:
        status = vm.wait(a.timeout)
        if status is None: vm.stop(); sys.exit(f'recording boot failed: no end within {a.timeout} s')
    serial = (a.out / 'record.serial').read_text(errors='replace') if (a.out / 'record.serial').exists() else ''
    if status or not any(line.strip() == MARKER for line in serial.splitlines()):
        sys.exit(f'recording boot failed: exit {status}, {vm.stderr().strip()[-400:]}')
    if a.program32 and not any(line.strip() == 'natemu-i386-ok' for line in serial.splitlines()):
        sys.exit('recording boot: the 32-bit program did not print natemu-i386-ok')
    return stream


def serve(fexc):
    return subprocess.Popen([fexc, '--serve'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)


def answer(p, record):
    p.stdin.write(record); p.stdin.flush()
    head = p.stdout.read(4)
    if len(head) < 4: sys.exit('a compiler ended while answering')
    return p.stdout.read(struct.unpack('<I', head)[0])


MAGIC, STUB_KINDS, SPLIT = b'NFXOBJ\0\x01', {6, 7, 11, 14, 15, 16, 17, 19, 20, 21, 22, 23, 25, 26, 27, 28}, 7
BRK2, PLACEHOLDER, PROBE_BRANCH = 0xd4200040, 0x14000000, 5


def probe_index(bits32, reg, width):
    """The shared probe of a store of `width` bytes at x`reg` (natemu_abi::execution::probe::index), or None."""
    if width not in (2, 4, 8, 16, 32) or reg in (0, 28) or reg >= 31: return None
    return (160 if bits32 else 0) + 32 * (2, 4, 8, 16, 32).index(width) + reg


def only_probes(old, new):
    """M2 task 4, page-crossing stores without the trap: an intended change of 64-bit output, bounded here. None when the
    two replies differ only as that change allows, else what else differs. Allowed: split stubs that probe through their
    shared probe (two words, `adr x0, <the word after the check>; b .`, the `b` at a probe_branch relocation naming the
    store's probe: fexc_sites.inc FexcEmitStubs) where OLD has `brk #2`, hence later stubs and the words after them at
    other offsets, one probe_branch relocation per such stub after OLD's, and the header's sizes and table offsets.
    Everything else must be byte-identical: the bytes around the object, the header's other fields, the code before the
    first stub (every block's main line), each stub that is no split stub, the words after the stubs, every site record but
    a stub's native offset, the PC table and the other relocations."""
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    # A reply's payload: code, json_len, object_len, extent, args_read, json, object (fexc.cpp, --serve).
    if len(old) < 20 or len(new) < 20 or old[:8] != new[:8] or old[12:20] != new[12:20] or u32(old, 0) != 0: return 'the status, report, extent or args_read differ'
    at = 20 + u32(old, 4)
    if old[20:at] != new[20:at] or old[at:at + 8] != MAGIC or new[at:at + 8] != MAGIC: return 'the report differs, or no object'
    ho, hn = old[at:at + 128], new[at:at + 128]
    # (The header's sizes and offsets that lie behind the stubs move: total_size, code_size, end_marker_offset,
    # code_region_end and the three tables' offsets, and the relocation count grows; what they locate is compared below.)
    for o in range(0, 128, 4):
        if o not in (16, 44, 52, 56, 64, 72, 80, 84) and u32(hn, o) != u32(ho, o): return f'header word +{o}'
    if len(old) != at + u32(old, 8) or len(new) != at + u32(new, 8) or u32(old, 8) != u32(ho, 16) or u32(new, 8) != u32(hn, 16): return 'the object lengths'
    oo, on = old[at:], new[at:]
    table = lambda b, h, o, size: [b[u32(h, o) + size * k:u32(h, o) + size * (k + 1)] for k in range(u32(h, o + 4))]
    so, sn = table(oo, ho, 64, 40), table(on, hn, 64, 40)
    if table(oo, ho, 72, 12) != table(on, hn, 72, 12): return 'the PC table differs'
    if len(so) != len(sn): return 'the number of sites differs'
    co, cn = oo[u32(ho, 40):][:u32(ho, 44)], on[u32(hn, 40):][:u32(hn, 44)]
    stubs = [(u32(x, 0), u32(y, 0), y) for x, y in zip(so, sn) if x[20] in STUB_KINDS]
    for x, y in zip(so, sn):
        if x[4:] != y[4:] or (x[20] not in STUB_KINDS and x[:4] != y[:4]): return 'a site record differs'
    if not stubs: return 'the code differs in a block with no stub'
    # (The code's first word is FEX's block header, `udf` of the code's size: it moves with the stubs.)
    if stubs[0][0] != stubs[0][1] or u32(co, 0) >> 16 or u32(cn, 0) >> 16: return 'the main line differs'
    moved = {o: n for o, n, _ in stubs}
    for at in range(4, stubs[0][0], 4):
        x, y = u32(co, at), u32(cn, at)
        if x == y: continue
        # A branch to a stub behind a split stub: the same branch, to that stub where it is now.
        for mask, value, lo, bits in ((0x7e000000, 0x36000000, 5, 14), (0x7e000000, 0x34000000, 5, 19), (0xff000010, 0x54000000, 5, 19), (0xfc000000, 0x14000000, 0, 26)):
            field = ((1 << bits) - 1) << lo
            if x & mask == value and x & ~field == y & ~field:
                to = lambda w: at + 4 * (((w & field) >> lo) - (1 << bits if w >> (lo + bits - 1) & 1 else 0))
                if moved.get(to(x)) == to(y): break
        else:
            return f'the main line differs at +{at:#x}: {x:08x} | {y:08x}'
    rn_all = table(on, hn, 80, 16)
    probes = {u32(r, 0): struct.unpack_from('<Q', r, 8)[0] for r in rn_all if r[4] == PROBE_BRANCH}
    seen = set()
    for k, (o, n, site) in enumerate(stubs):
        word = u32(cn, n)
        if site[20] == SPLIT and word & 0x9f00001f == 0x10000000:
            imm = ((word >> 5 & 0x7ffff) << 2 | word >> 29 & 3)
            back = n + (imm - (1 << 21) if imm >> 20 else imm)
            # (64-bit code's probe; back: the word after the split check, a `tbnz` to this stub)
            check = u32(cn, back - 4) if back >= 8 else 0
            imm = check >> 5 & 0x3fff
            to = back - 4 + 4 * (imm - (1 << 14) if imm >> 13 else imm)
            if u32(co, o) != BRK2 or u32(cn, n + 4) != PLACEHOLDER or not 4 <= back <= u32(site, 8) or check & 0x7f000000 != 0x37000000 or \
                    to != n or probes.get(n + 4) != probe_index(False, site[25], site[21]):
                return 'a probing stub of another form'
            seen.add(n + 4)
            size = 8
        else:
            if u32(co, o) != word: return 'a stub that is no probing split stub differs'
            size = 4
        if (stubs[k + 1][1] if k + 1 < len(stubs) else n + size) != n + size or (stubs[k + 1][0] if k + 1 < len(stubs) else o + 4) != o + 4:
            return 'the stubs are not one after the other'
    if seen != set(probes): return 'a probe branch at no probing stub'
    # Behind the stubs: zero words up to an alignment, then FEX's tail (a literal, with its relocation): the same bytes at
    # another offset. Relocations: OLD's, that one moved as far as the tail did, then the probe branches.
    tail = [stubs[-1][0] + 4, stubs[-1][1] + (8 if stubs[-1][1] + 4 in probes else 4)]
    for k, c in enumerate((co, cn)):
        while tail[k] + 4 <= len(c) and u32(c, tail[k]) == 0: tail[k] += 4
    # (FEX's JITCodeTail starts with the code's size, which grows with the stubs; the rest is the same.)
    # (and zero bytes pad the code to its alignment)
    if co[tail[0] + 4:].rstrip(b'\0') != cn[tail[1] + 4:].rstrip(b'\0') or u32(cn, tail[1]) < u32(co, tail[0]):
        return 'the words after the stubs differ: ' + ' '.join(f'{u32(co, o):x}' for o in range(tail[0], len(co) - 3, 4)) + ' | ' + ' '.join(f'{u32(cn, o):x}' for o in range(tail[1], len(cn) - 3, 4))
    ro, rn = table(oo, ho, 80, 16), [r for r in rn_all if r[4] != PROBE_BRANCH]
    if len(ro) != len(rn) or rn_all[:len(rn)] != rn or u32(hn, 84) != u32(ho, 84) + len(probes) or \
            any(x[4:] != y[4:] or u32(y, 0) - u32(x, 0) != (tail[1] - tail[0] if u32(x, 0) >= stubs[0][0] else 0) for x, y in zip(ro, rn)):
        return 'the relocations differ'
    return None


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


def rip_entries(code, at, n):
    """FEX's RIP reconstruction entries (Utils/variable_length_integer.h vl64pair) at `at`: accumulated (host, guest)
    offsets, and where they end."""
    out, host, guest = [], 0, 0
    for _ in range(n):
        if at >= len(code): return None, at
        t = code[at]
        if t >> 7 == 0: dh, dg, size = ((t & 15) + 1) << 2, (t >> 4 & 7) + 1, 1
        elif t >> 6 == 2: dg, dh, size = (t & 63) - (64 if t & 32 else 0), struct.unpack_from('<b', code, at + 1)[0] << 2, 2
        elif t == 0xc0: (dh, dg), size = struct.unpack_from('<ii', code, at + 1), 9
        else: (dh, dg), size = struct.unpack_from('<qq', code, at + 1), 17
        host, guest, at = host + dh, guest + dg, at + size
        out.append((host, guest))
    return out, at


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


def with_arg(record, arg: bytes):
    """A recorded request with one more NUL-terminated argument after its arguments (fexc.cpp --serve's body: u32 length,
    u32 arguments' length, the arguments, the rest)."""
    body = record[4:]
    n = struct.unpack_from('<I', body, 0)[0]
    body = struct.pack('<I', n + len(arg)) + body[4:4 + n] + arg + body[4 + n:]
    return struct.pack('<I', len(body)) + body


# Bulk REP plan (section 14): FexcRepMovs's first word and its two flag-byte loads, three and five words on (fexc_sites.inc).
MOVS_WORDS = (0xd341fce0, 0x39501f80, 0x394feb80)


def has_bulk_movs(reply) -> bool:
    """The reply's code holds FexcRepMovs (its first word, then its fast-string and DF loads)."""
    p = parse(reply)
    if not p: return False
    code, words = p[3], MOVS_WORDS
    w = [struct.unpack_from('<I', code, o)[0] for o in range(0, len(code) - 3, 4)]
    return any(w[i] == words[0] and w[i + 3] == words[1] and w[i + 5] == words[2] for i in range(len(w) - 5))


def only_bulk_movs(old, new, answer_without):
    """Bulk REP plan (section 14): an intended change of 64-bit output, bounded here. None when NEW's reply holds FexcRepMovs
    and NEW's reply to the same request with `--no-bulk-movs` (FexcRepMovs not emitted) is OLD's, or differs from it only as
    only_probes allows; else what differs. So every other word of the reply is OLD's."""
    if not has_bulk_movs(new): return 'no FexcRepMovs in the new reply'
    without = answer_without()
    if without == old: return None
    return None if only_probes(old, without) is None else 'differs without FexcRepMovs too'


GATHER_ELEMENT = 0xC000_0002   # crates/abi code_object::GATHER_ELEMENT


def has_inline_gather(reply) -> bool:
    """The reply's object holds an inline gather's element load (a site whose guest_offset2 is GATHER_ELEMENT)."""
    p = parse(reply)
    return bool(p) and any(struct.unpack_from('<I', site, 8)[0] == GATHER_ELEMENT for site in p[4])


def only_inline_gather(old, new, answer_without):
    """Gather plan: an intended change of 64-bit output, bounded here. None when NEW's reply holds an inline gather and NEW's
    reply to the same request with `--no-inline-gather` (every gather the system cut, as before) is OLD's, or differs from it
    only as only_bulk_read (the gather's read of `--bulk` is gone with the flag: none) or only_probes allows; else what
    differs. So every other word of the reply is OLD's."""
    if not has_inline_gather(new): return 'no inline gather in the new reply'
    without = answer_without()
    if without == old: return None
    return None if only_probes(old, without) is None else 'differs without the inline gathers too'


MASKMOV_ELEMENT = 0xC000_0003   # crates/abi code_object::MASKMOV_ELEMENT


def has_inline_maskmov(reply) -> bool:
    """The reply's object holds an inline masked move element site (guest_offset2 == MASKMOV_ELEMENT)."""
    p = parse(reply)
    return bool(p) and any(struct.unpack_from('<I', site, 8)[0] == MASKMOV_ELEMENT for site in p[4])


def only_inline_maskmov(old, new, answer_without):
    """Inline VMASKMOV/VPMASKMOV: bounded change when NEW holds MASKMOV_ELEMENT sites and --no-inline-maskmov matches OLD."""
    if not has_inline_maskmov(new): return 'no inline maskmov in the new reply'
    without = answer_without()
    if without == old: return None
    return None if only_probes(old, without) is None else 'differs without the inline maskmovs too'


SVC_STRING = 0xd400_0001 | 6 << 5   # `svc #STRING` (fexc_hook.h FEXC_SVC_STRING; crates/host admission's SVC_STRING)


def only_inline_string(old, new, answer_without):
    """Inline PCMPxSTRx (fexc_sites.inc FexcStringSvc): an intended change of 64-bit output, bounded here. None when OLD's
    reply holds `svc #STRING`, NEW's none, and NEW's reply to the same request with `--string-svc` (each PCMPxSTRx the
    resident's, as before) is OLD's, or differs from it only as only_probes allows; else what differs. So every other word
    of the reply is OLD's."""
    words = lambda r: (lambda p: {struct.unpack_from('<I', p[3], o)[0] for o in range(0, len(p[3]) - 3, 4)} if p else set())(parse(r))
    if SVC_STRING not in words(old) or SVC_STRING in words(new): return 'not an inline string compare'
    without = answer_without()
    if without == old: return None
    return None if only_probes(old, without) is None else 'differs with --string-svc too'


def only_string_mmio(old, new):
    """String-MMIO completion (`StringCompletion` in `Site::guest_offset2`, crates/abi code_object.rs): an intended
    change of output, bounded here. None when OLD and NEW differ solely in replacing `NONE32` with a valid
    `StringCompletion` tag on matching string-instruction access sites, while head, JSON, header, code, PC entries,
    relocations, and every other byte of every site match byte for byte."""
    a, b = parse(old), parse(new)
    if a is None or b is None: return 'no object in a reply' if old != new else None
    (ha, ja, Ha, ca, sa, pa, ra), (hb, jb, Hb, cb, sb, pb, rb) = a, b
    u32 = lambda c, o: struct.unpack_from('<I', c, o)[0]
    if ha != hb or ja != jb or Ha != Hb or ca != cb or pa != pb or ra != rb or len(sa) != len(sb):
        return 'bytes outside Site::guest_offset2 differ'
    changed = 0
    for x, y in zip(sa, sb):
        if x == y: continue
        if x[:8] != y[:8] or x[12:] != y[12:] or u32(x, 8) != NONE32:
            return 'a site field other than guest_offset2 differs'
        r = u32(y, 8)
        if r >> 30 != 1 or (r & 0x3fff_8000) != 0:
            return f'invalid StringCompletion tag {r:#x}'
        length, op, w, rep, seg = r & 15, (r >> 4) & 7, 1 << ((r >> 7) & 3), (r >> 9) & 3, (r >> 12) & 7
        kind, width, rmw, data_class = y[20], y[21], y[23], y[33]
        if not length or op > 4 or rep > 2 or (rep == 2 and op not in (3, 4)) or seg > 5 or (op in (1, 4) and seg != 3) or rmw:
            return f'invalid StringCompletion fields {r:#x}'
        ok = ((op == 0 and ((kind in (0, 1) and width == w and data_class == 0) or (rep == 1 and kind in (2, 3) and width in (16, 32) and data_class in (0, 1)))) or
              (op == 1 and ((kind == 1 and width == w and data_class == 0) or (rep == 1 and kind == 3 and width in (16, 32) and data_class in (0, 1)))) or
              (op in (2, 3, 4) and kind == 0 and width == w and data_class == 0))
        if not ok:
            return f'StringCompletion {r:#x} mismatches site kind={kind} width={width} data_class={data_class}'
        changed += 1
    return None if changed else 'identical replies'


def string_mmio_mutations(new):
    """Mutations of a matched `StringCompletion` reply, each of which `only_string_mmio` must reject: (1) flip the
    tag bit in `guest_offset2`, (2) corrupt `native_offset` on that site, and (3) flip a code word."""
    p = parse(new)
    if p is None: return []
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    _, json, h, cb, sites, _, _ = p
    base = 20 + len(json) + u32(h, 40)
    sites_base = 20 + len(json) + u32(h, 64)
    def poke_u32(o, f):
        b = bytearray(new); struct.pack_into('<I', b, o, f(u32(new, o))); return bytes(b)
    for idx, s in enumerate(sites):
        if u32(s, 8) >> 30 == 1 and len(cb) >= 8:
            return [
                poke_u32(sites_base + 40 * idx + 8, lambda w: w ^ (1 << 30)),
                poke_u32(sites_base + 40 * idx, lambda w: w ^ 4),
                poke_u32(base + 4, lambda w: w ^ 1),
            ]
    return []


def only_bulk_read(old, new):
    """Bulk REP plan (section 14): NEW reads `--bulk` for every REP MOVSB/MOVSQ it decodes (a request without the flag: a
    step, alignment gating; or with it, for an instruction decoded past the block's final end), so its args_read may also
    have FEXC_ARG_BULK (bit 10, fexc_hook.h) where the reply is otherwise OLD's, byte for byte; None when that is all."""
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    if len(old) < 20 or len(old) != len(new) or old[:16] != new[:16] or old[20:] != new[20:]: return 'more than args_read differs'
    xo, xn = u32(old, 16), u32(new, 16)
    return None if not xo & 1 << 10 and xn == xo | 1 << 10 else 'args_read differs otherwise'


def bulk_stos_patterns():
    """Pinned `(loop16, loop64)` ARM64 word tuples for each `(w, d)` in `FexcRepStos` (`structure.rs:bulk_words`)."""
    out = []
    for w in (1, 2, 4, 8):
        d = 4 if w == 8 else 2
        step32 = 0xd100_00e7 | (32 // w) << 10
        loop16 = (
            0xa900_0160 | d << 10 | d,           # stp xD, xD, [x11]
            0x9100_416b,                         # add x11, x11, #16
            0xd100_00e7 | (16 // w) << 10,       # sub x7, x7, #(16/w)
            0xd100_0421,                         # sub x1, x1, #1
            0xb5ff_ff81,                         # cbnz x1, #-16
        )
        loop64 = (
            0xd342_fc20,                         # lsr x0, x1, #2
            0xb400_0180,                         # cbz x0, +48 (Loop16)
            0x4e08_0c00 | d << 5,                # dup v0.2d, xD
            0xad00_0160,                         # stp q0, q0, [x11]
            0x9100_816b,                         # add x11, x11, #32
            step32,                              # sub x7, x7, #(32/w)
            0xad00_0160,                         # stp q0, q0, [x11]
            0x9100_816b,                         # add x11, x11, #32
            step32,                              # sub x7, x7, #(32/w)
            0xd100_0400,                         # sub x0, x0, #1
            0xb5ff_ff20,                         # cbnz x0, -28 (Loop64)
            0x9240_0421,                         # and x1, x1, #3
            0xb400_00c1,                         # cbz x1, +24 (Skip)
        )
        out.append((loop16, loop64))
    return tuple(out)


BULK_STOS_PATTERNS = bulk_stos_patterns()


def only_bulk_stos(old, new):
    """64B unrolled `FexcRepStos` (`fexc_sites.inc`, `structure.rs:bulk_words`): an intended change of 64-bit output,
    bounded here. None when NEW differs from OLD solely by inserting the exact 13-word (52-byte) `Loop64` pre-loop before
    one or more `Loop16` `FexcRepStos` sites, adding their two `STORE_PAIR` (`width=32`, `data_class=1`, `data_reg=[0,0]`)
    sites, and shifting subsequent code words, PC-relative targets, tail/RIP entries, sites, relocations, and header
    offsets by those exact insertions."""
    a, b = parse(old), parse(new)
    if a is None or b is None: return 'no object in a reply' if old != new else None
    (ha, ja, Ha, ca, sa, pa, ra), (hb, jb, Hb, cb, sb, pb, rb) = a, b
    u32 = lambda c, o: struct.unpack_from('<I', c, o)[0]
    if ha[:8] != hb[:8] or ha[12:20] != hb[12:20] or ja != jb: return 'the status, report, extent or args_read differ'
    for o in range(0, 128, 4):
        if o not in (16, 44, 48, 52, 56, 64, 68, 72, 80) and u32(Ha, o) != u32(Hb, o): return f'header word +{o}'
    if len(pa) != len(pb) or len(ra) != len(rb): return 'the number of PC entries or relocations differs'
    tail = (u32(ca, 0), u32(cb, 0))
    if tail[0] > len(ca) or tail[1] > len(cb): return 'bad tail offset'
    wa_end, wb_end = tail[0], tail[1]
    edits = []
    x = 4
    while x + 20 <= wa_end:
        n = x + 52 * len(edits)
        if n + 72 > wb_end:
            x += 4
            continue
        wa5 = struct.unpack_from('<5I', ca, x)
        matched = False
        for loop16, loop64 in BULK_STOS_PATTERNS:
            if wa5 == loop16 and struct.unpack_from('<13I', cb, n) == loop64 and struct.unpack_from('<5I', cb, n + 52) == loop16:
                edits.append((x, n))
                matched = True
                break
        x += 20 if matched else 4
    if not edits:
        return 'no 64B FexcRepStos Loop64 insertion matches'
    if len(sb) != len(sa) + 2 * len(edits) or u32(Hb, 68) != u32(Ha, 68) + 2 * len(edits):
        return 'the site count does not match inserted Loop64 pairs'

    def code_at(off):
        shift = 0
        for o, _ in edits:
            if o <= off: shift += 52
        return off + shift

    at = lambda off: off - tail[0] + tail[1] if off >= tail[0] else code_at(off)
    end = [t for t in tail]
    for k, c in enumerate((ca, cb)):
        while end[k] > 4 and u32(c, end[k] - 4) == 0: end[k] -= 4
    if code_at(end[0]) != end[1]: return f'the code before the tail: {end[0]:#x} | {end[1]:#x}'
    for x in range(4, end[0], 4):
        y, wa, wb = at(x), u32(ca, x), u32(cb, at(x))
        pa_, pb_ = pcrel(wa), pcrel(wb)
        if wa != wb or pa_ is not None:
            if pa_ is None or pb_ is None or pa_[1] != pb_[1] or at(x + pa_[0]) != y + pb_[0]:
                return f'the code differs at +{x:#x} (NEW +{y:#x}): {wa:08x} | {wb:08x}'
    ta, tb = ca[tail[0]:], cb[tail[1]:]
    if len(ta) < 40 or len(tb) < 40 or ta[8:40] != tb[8:40]: return 'the tail differs'
    n_pcs, off = u32(ta, 24), u32(ta, 28)
    ea, enda = rip_entries(ta, off, n_pcs)
    eb, endb = rip_entries(tb, off, n_pcs)
    if ea is None or eb is None or [(at(h), g) for h, g in ea] != eb: return 'the RIP entries differ'
    if ta[enda:].strip(b'\0') or tb[endb:].strip(b'\0'): return 'the bytes after the RIP entries'
    edit_map = dict(edits)
    same = lambda x, y: x == y == NONE32 or (x != NONE32 and at(x) == y)
    j = 0
    for x_site in sa:
        nat = (0, 12) + ((8,) if x_site[20] in STUB and u32(x_site, 8) != X87_INT64 else ()) + ((16,) if x_site[20] == 25 else ())
        so = u32(x_site, 0)
        if so in edit_map:
            n = edit_map[so]
            if j + 3 > len(sb): return 'truncated Loop64 sites'
            s0, s1, y_site = sb[j], sb[j + 1], sb[j + 2]
            j += 3
            for k, ins_off in enumerate((n + 12, n + 24)):
                s_ins = sb[j - 3 + k]
                exp = bytearray(y_site)
                struct.pack_into('<I', exp, 0, ins_off)
                exp[21] = 32
                exp[31:33] = b'\x00\x00'
                exp[33] = 1
                if s_ins != bytes(exp): return 'Loop64 site record differs'
        else:
            if j >= len(sb): return 'site table length mismatch'
            y_site = sb[j]
            j += 1
        if any(not same(u32(x_site, k), u32(y_site, k)) for k in nat) or any(
                x_site[k:k + 4] != y_site[k:k + 4] for k in range(4, 40, 4) if k not in nat):
            return 'a site record differs'
    if j != len(sb): return 'extra site records'
    if any(not same(u32(x, 0), u32(y, 0)) or x[4:] != y[4:] for x, y in zip(pa, pb)): return 'a PC entry differs'
    if any(not same(u32(x, 0), u32(y, 0)) or x[4:] != y[4:] for x, y in zip(ra, rb)): return 'a relocation differs'
    for o in (48, 52, 56):
        if not same(u32(Ha, o), u32(Hb, o)): return f'header word +{o} does not map'
    return None


def stos_mutations(new):
    """Mutations of a matched 64B `FexcRepStos` reply, each of which `only_bulk_stos` must reject: (1) a word inside
    `Loop64`, (2) a non-`Loop64` code word, and (3) a `Loop64` site's width/offset."""
    p = parse(new)
    if p is None: return []
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    head, json, h, cb, sites, pcs, relocs = p
    base = 20 + len(json) + u32(h, 40)
    sites_base = 20 + len(json) + u32(h, 64)
    def poke_u32(o, f):
        b = bytearray(new); struct.pack_into('<I', b, o, f(u32(new, o))); return bytes(b)
    out = []
    wa_tail = u32(cb, 0)
    loop64_off = None
    for off in range(4, wa_tail - 52, 4):
        w13 = struct.unpack_from('<13I', cb, off)
        for loop16, loop64 in BULK_STOS_PATTERNS:
            if w13 == loop64 and off + 72 <= wa_tail and struct.unpack_from('<5I', cb, off + 52) == loop16:
                loop64_off = off
                break
        if loop64_off is not None:
            break
    if loop64_off is not None:
        out.append(poke_u32(base + loop64_off + 8, lambda w: w ^ (1 << 5)))   # (1) inside Loop64 (dup src reg)
        outside = [o for o in range(4, wa_tail, 4) if not (loop64_off <= o < loop64_off + 52) and u32(cb, o)]
        if outside:
            out.append(poke_u32(base + outside[0], lambda w: w ^ (1 << 12)))     # (2) word outside Loop64
        for idx, s in enumerate(sites):
            if u32(s, 0) == loop64_off + 12:
                out.append(poke_u32(sites_base + 40 * idx + 20, lambda w: w ^ (16 << 8)))  # (3) Loop64 site width
                break
    return out


def _has_word(cb, pred):
    if len(cb) < 4:
        return False
    tail = struct.unpack_from('<I', cb, 0)[0]
    if not (4 <= tail <= len(cb)):
        return False
    return any(pred(struct.unpack_from('<I', cb, o)[0]) for o in range(4, min(tail, len(cb) - 3), 4))


def _common_obj_ok(Ha, Hb, ja, jb):
    return (ja == jb and Ha[:16] == Hb[:16] and Ha[20:32] == Hb[20:32]
            and Ha[88:110] == Hb[88:110] and Ha[111:128] == Hb[111:128])


def _prefix_sites(sites, limit):
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    return [(u32(s, 4), s[20:24], s[24:34]) for s in sites if u32(s, 4) < limit]


def _is_cr0_popfq_stop(code, exto, extn):
    return (exto - extn == 11 and extn >= 6 and extn + 7 <= len(code)
            and code[extn - 6:extn - 4] == b'\x0f\x22' and code[extn - 1] == 0x9d
            and code[extn + 5:extn + 7] == b'\xff\x15')


def _match_inline_sys(old, new, code):
    """Inline RDTSCP, MOV CR8, and (V)LDMXCSR (`1a32c4d6` / `a126a9d3`): an intended change of 64-bit output on `perf/hv-pv`,
    bounded here against exact guest-offset bytes, headers, code words, sites, and JSON fields. Returns `(kind, None)`
    when bounded, or `(None, reason)` otherwise."""
    if len(old) < 20 or len(new) < 20:
        return None, 'truncated reply header'
    co, jlo, olo, exto, aro = struct.unpack_from('<iIIII', old, 0)
    cn, jln, oln, extn, arn = struct.unpack_from('<iIIII', new, 0)
    if 20 + jlo + olo != len(old) or 20 + jln + oln != len(new):
        return None, 'bad reply framing'
    jo, jn = old[20:20 + jlo], new[20:20 + jln]
    p_old, p_new = parse(old), parse(new)
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]

    # Subcase C1: both uncompiled (`MOV CRx` ModRM detail/extent diff, or earlier decode stop at `ff 15` after system cut).
    if co == 1 and cn == 1:
        if olo != 0 or oln != 0 or aro != arn:
            return None, 'unexpected head in C1'
        try:
            do, dn = json.loads(jo), json.loads(jn)
        except Exception:
            return None, 'bad JSON in C1'
        if do.get('status') != 'no_code' or dn.get('status') != 'no_code' or do.get('error') != dn.get('error'):
            return None, 'status or error differs in C1'
        go, gn = do.get('guest', {}), dn.get('guest', {})
        eo, en = go.get('end', {}), gn.get('end', {})
        if do == dn and eo.get('cut_fex_name') in ('CPUID', 'RDMSR', 'WRMSR') and _is_cr0_popfq_stop(code, exto, extn):
            return 'c1_ext', None
        if (eo.get('cut_opcode_map') != 1 or eo.get('cut_opcode') not in (0x20, 0x22)
                or eo.get('cut_fex_name') != 'MOV' or code[:2] not in (b'\x0f\x20', b'\x0f\x22')
                or dn.get('diagnostics') != []
                or not all(isinstance(d, str) and d.startswith('E: Invalid instruction') for d in do.get('diagnostics', []))):
            return None, 'JSON metadata or entry opcode differs in C1'
        en_norm = dict(en)
        en_norm['detail'] = re.sub(r'(opcode 0x2[02]) /[0-7],', r'\1,', en.get('detail', ''))
        if go != gn and go != {**gn, 'end': en_norm}:
            return None, 'JSON guest differs in C1'
        return 'c1_mov', None

    # RDTSCP (`0f 01 f9`): previously no_code cut at entry, now compiled inline with FEXC_TSC_AUX load and FEXC_ARG_TSC set.
    if co == 1 and cn == 0:
        if olo != 0 or p_new is None:
            return None, 'unexpected RDTSCP entry reply'
        Hb, cb = p_new[2], p_new[3]
        if (u32(Hb, 8) not in (5, 6) or u32(Hb, 20) != 64 or Hb[109] != 1
                or len(cb) < 4 or not (4 <= u32(cb, 0) <= len(cb) - 40)):
            return None, 'unexpected RDTSCP entry object header'
        if (arn & (1 << 9)) == 0 or code[:3] != b'\x0f\x01\xf9' or not _has_word(cb, lambda w: (w & 0xffff_ffe0) == 0xb940_4b80):
            return None, 'not an inline RDTSCP entry'
        try:
            do = json.loads(jo)
        except Exception:
            return None, 'bad JSON in RDTSCP cut'
        eo = do.get('guest', {}).get('end', {})
        if (do.get('status') == 'no_code' and eo.get('cut_fex_name') == 'RDTSCP'
                and eo.get('cut_opcode_map') == 1 and eo.get('cut_opcode') == 1):
            return 'rdtscp_c1', None
        return None, 'JSON metadata differs in RDTSCP cut'

    if co == 0 and cn == 0 and p_old is not None and p_new is not None:
        Ha, ca, sa, pa, ra = p_old[2:]
        Hb, cb, sb, pb, rb = p_new[2:]
        if (not _common_obj_ok(Ha, Hb, jo, jn) or len(ca) < 8 or len(cb) < 8
                or not (4 <= u32(ca, 0) <= len(ca) - 40) or not (4 <= u32(cb, 0) <= len(cb) - 40)):
            return None, 'object header, code bounds, or JSON differs'
        bo, bn = u32(Ha, 32), u32(Hb, 32)

        # RDTSCP (`0f 01 f9`) compiled inline mid-block.
        if (Ha[110] == 5 and bn > bo and arn == (aro | (1 << 9)) and code[bo:bo + 3] == b'\x0f\x01\xf9'
                and ca[4:8] == cb[4:8] and _has_word(cb, lambda w: (w & 0xffff_ffe0) == 0xb940_4b80)
                and _prefix_sites(sa, bo) == _prefix_sites(sb, bo)):
            return 'rdtscp_inline', None

        # (V)LDMXCSR (`0f ae /2`): previously cut at bo, now compiled inline with LDMXCSR site + `brk #15` (or rolled back).
        if (Ha[110] == 5 and arn == (aro | 1) and code[bo:bo + 2] == b'\x0f\xae'
                and bo + 2 < len(code) and ((code[bo + 2] >> 3) & 7) == 2 and ca[4:8] == cb[4:8]):
            if (bn > bo and any(s[20] == 26 and u32(s, 4) == bo for s in sb)
                    and _has_word(cb, lambda w: w == 0xd420_01e0)
                    and _prefix_sites(sa, bo) == _prefix_sites(sb, bo)):
                return 'ldmxcsr_inline', None
            if (bn < bo and Hb[110] == 2 and all(u32(s, 4) < bn for s in sb)
                    and _prefix_sites(sa, bn) == _prefix_sites(sb, bn)):
                return 'ldmxcsr_rollback', None

        # CRx (`0f 20`/`0f 22`) ModRM decode length / JITCodeTail GuestSize / extension diffs.
        if aro == arn:
            # Subcase C2/C3: identical objects (or identical except 4-byte JITCodeTail GuestSize word at tail+16..tail+20).
            if Ha == Hb and len(ca) == len(cb) and sa == sb and pa == pb and ra == rb:
                tail = u32(ca, 0)
                if (ca == cb and extn != exto
                        and ((code[bo:bo + 2] in (b'\x0f\x20', b'\x0f\x22') and 1 <= abs(extn - exto) <= 32)
                             or _is_cr0_popfq_stop(code, exto, extn))):
                    return 'c2_ext', None
                if (ca[:tail + 16] == cb[:tail + 16] and ca[tail + 20:] == cb[tail + 20:]
                        and u32(ca, tail + 16) != u32(cb, tail + 16)
                        and ((code[bo:bo + 2] in (b'\x0f\x20', b'\x0f\x22')
                              and u32(ca, tail + 16) <= exto and u32(cb, tail + 16) <= extn)
                             or (_is_cr0_popfq_stop(code, exto, extn)
                                 and u32(ca, tail + 16) == exto and u32(cb, tail + 16) == extn))):
                    return 'c3_tail', None
            # Subcase C4: extended from block_ending_instruction (2) to MOV CRx cut (5).
            if (Ha[110] == 2 and Hb[110] == 5 and bn > bo and extn > exto and u32(Hb, 36) > u32(Ha, 36)
                    and code[bn:bn + 2] in (b'\x0f\x20', b'\x0f\x22') and ca[4:8] == cb[4:8]
                    and _prefix_sites(sa, bo) == _prefix_sites(sb, bo)):
                return 'c4_crx_ext', None

    return None, 'not a bounded inline-sys difference'


def only_inline_sys(old, new, code):
    """Inline RDTSCP, MOV CR8, and (V)LDMXCSR (`1a32c4d6` / `a126a9d3`): an intended change of 64-bit output on `perf/hv-pv`."""
    return _match_inline_sys(old, new, code)[1]


def inline_sys_mutations(kind, old, new, code):
    """Mutations of a matched `_match_inline_sys` reply by exact `kind`; every mutation must cause `only_inline_sys` to reject it."""
    if kind is None or len(old) < 20 or len(new) < 20:
        return []
    u32 = lambda b, o: struct.unpack_from('<I', b, o)[0]
    jlo = u32(old, 4)
    jln = u32(new, 4)
    jn_b = new[20:20 + jln]
    def poke_u32(o, f):
        b = bytearray(new); struct.pack_into('<I', b, o, f(u32(new, o))); return bytes(b)
    def replace_json(old_tok, new_tok):
        jn2 = jn_b.replace(old_tok, new_tok)
        if jn2 == jn_b:
            return None
        b = bytearray(new[:20] + jn2 + new[20 + jln:])
        struct.pack_into('<I', b, 4, len(jn2))
        return bytes(b)
    if kind == 'c1_mov':
        out = [m for m in (replace_json(b'"MOV"', b'"NOP"'),) if m is not None]
        out.append(poke_u32(16, lambda v: v ^ 1))
        return out
    if kind == 'c1_ext':
        cut = json.loads(old[20:20 + jlo]).get('guest', {}).get('end', {}).get('cut_fex_name')
        out = []
        if cut:
            m = replace_json(f'"{cut}"'.encode(), b'"NOP"')
            if m is not None:
                out.append(m)
        out.append(poke_u32(12, lambda v: v + 1))
        return out
    p_old, p_new = parse(old), parse(new)
    if p_new is None:
        return []
    _, _, h, cb, sites, _, _ = p_new
    if len(cb) < 4:
        return []
    tail = u32(cb, 0)
    if not (4 <= tail <= len(cb) - 40):
        return []
    obj_off = 20 + len(jn_b)
    code_off = obj_off + u32(h, 40)
    sites_off = obj_off + u32(h, 64)
    out = []
    if kind == 'c2_ext':
        out.append(poke_u32(obj_off + 112, lambda w: w ^ 1))
        if tail > 8:
            out.append(poke_u32(code_off + 4, lambda w: w ^ (1 << 12)))
        out.append(poke_u32(12, lambda v: v + 100))
    elif kind == 'c3_tail':
        out.append(poke_u32(obj_off + 112, lambda w: w ^ 1))
        if tail > 8:
            out.append(poke_u32(code_off + 4, lambda w: w ^ (1 << 12)))
        out.append(poke_u32(16, lambda v: v ^ 1))
    elif kind == 'rdtscp_c1':
        out.append(poke_u32(16, lambda v: v & ~(1 << 9)))
        out.append(poke_u32(obj_off + 108, lambda w: w ^ (1 << 8)))
        tsc_words = [o for o in range(4, min(tail, len(cb) - 3), 4) if (u32(cb, o) & 0xffff_ffe0) == 0xb940_4b80]
        if tsc_words:
            b = bytearray(new)
            for o in tsc_words:
                struct.pack_into('<I', b, code_off + o, u32(cb, o) ^ 0x400)
            out.append(bytes(b))
    elif kind == 'rdtscp_inline':
        if p_old is None:
            return []
        bo = u32(p_old[2], 32)
        out.append(poke_u32(obj_off + 88, lambda w: w ^ 1))
        out.append(poke_u32(16, lambda v: v & ~(1 << 9)))
        tsc_words = [o for o in range(4, min(tail, len(cb) - 3), 4) if (u32(cb, o) & 0xffff_ffe0) == 0xb940_4b80]
        if tsc_words:
            b = bytearray(new)
            for o in tsc_words:
                struct.pack_into('<I', b, code_off + o, u32(cb, o) ^ 0x400)
            out.append(bytes(b))
        if tail > 8:
            out.append(poke_u32(code_off + 4, lambda w: w ^ (1 << 12)))
        for idx, s in enumerate(sites):
            if u32(s, 4) < bo:
                out.append(poke_u32(sites_off + 40 * idx + 20, lambda w: w ^ 1))
                break
    elif kind == 'ldmxcsr_inline':
        if p_old is None:
            return []
        bo = u32(p_old[2], 32)
        out.append(poke_u32(obj_off + 88, lambda w: w ^ 1))
        out.append(poke_u32(16, lambda v: v & ~1))
        b = bytearray(new)
        for idx, s in enumerate(sites):
            if s[20] == 26 and u32(s, 4) == bo:
                struct.pack_into('<I', b, sites_off + 40 * idx + 20, u32(new, sites_off + 40 * idx + 20) ^ 1)
        out.append(bytes(b))
        b2 = bytearray(new)
        for o in range(4, min(tail, len(cb) - 3), 4):
            if u32(cb, o) == 0xd420_01e0:
                struct.pack_into('<I', b2, code_off + o, 0xd420_0200)
        out.append(bytes(b2))
        if tail > 8:
            out.append(poke_u32(code_off + 4, lambda w: w ^ (1 << 12)))
        for idx, s in enumerate(sites):
            if u32(s, 4) < bo:
                out.append(poke_u32(sites_off + 40 * idx + 20, lambda w: w ^ 1))
                break
    elif kind == 'ldmxcsr_rollback':
        out.append(poke_u32(obj_off + 88, lambda w: w ^ 1))
        out.append(poke_u32(obj_off + 108, lambda w: w ^ (1 << 16)))
        out.append(poke_u32(16, lambda v: v & ~1))
        if tail > 8:
            out.append(poke_u32(code_off + 4, lambda w: w ^ (1 << 12)))
        if sites:
            out.append(poke_u32(sites_off + 20, lambda w: w ^ 1))
    elif kind == 'c4_crx_ext':
        if p_old is None:
            return []
        bo = u32(p_old[2], 32)
        out.append(poke_u32(obj_off + 88, lambda w: w ^ 1))
        out.append(poke_u32(obj_off + 108, lambda w: w ^ (1 << 16)))
        if tail > 8:
            out.append(poke_u32(code_off + 4, lambda w: w ^ (1 << 12)))
        for idx, s in enumerate(sites):
            if u32(s, 4) < bo:
                out.append(poke_u32(sites_off + 40 * idx + 20, lambda w: w ^ 1))
                break
    return out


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


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', required=True); ap.add_argument('--old', required=True)
    ap.add_argument('--stream', type=pathlib.Path)
    ap.add_argument('--stub'); ap.add_argument('--launch', type=pathlib.Path, help="the recording boot's launch file (runtime, fexc, kernel, initrd)")
    ap.add_argument('--out', type=pathlib.Path); ap.add_argument('--timeout', type=int, default=600)
    ap.add_argument('--program32', help='a static 32-bit program (nasm source) the recording boot also runs')
    ap.add_argument('--old32', help="a compiler that answers the 32-bit requests too, compared with NEW's by only_moves")
    a = ap.parse_args()
    if not a.stream:
        if not all((a.stub, a.launch, a.out)): ap.error('--stream, or --stub --launch --out')
        a.out.mkdir(parents=True, exist_ok=True)
    stream = a.stream or record(a)
    old, new = serve(a.old), serve(a.fexc)
    old32 = serve(a.old32) if a.old32 else None
    n = differ = n32 = v6_version = probes = movs = stos = stos_uncaught = gathers = maskmovs = strings = str_mmio = str_mmio_uncaught = inline_sys = inline_sys_uncaught = 0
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
            if ro != rn and b'--bulk\0' in args and only_bulk_movs(ro, rn, lambda: answer(new, with_arg(rec, b'--no-bulk-movs\0'))) is None:
                movs += 1
                continue
            if ro != rn and b'--bulk\0' in args and only_bulk_stos(ro, rn) is None:
                stos += 1
                if stos <= 5:
                    muts = stos_mutations(rn)
                    missed = [k for k, m in enumerate(muts) if only_bulk_stos(ro, m) is None]
                    if len(muts) != 3 or missed:
                        stos_uncaught += 1
                        if stos_uncaught <= 5:
                            print(f'request {n} (stos): mutations len={len(muts)} missed={missed}')
                continue
            if ro != rn and only_bulk_read(ro, rn) is None:
                movs += 1
                continue
            if ro != rn and b'--bulk\0' in args and only_inline_gather(ro, rn, lambda: answer(new, with_arg(rec, b'--no-inline-gather\0'))) is None:
                gathers += 1
                continue
            if ro != rn and b'--bulk\0' in args and only_inline_maskmov(ro, rn, lambda: answer(new, with_arg(rec, b'--no-inline-maskmov\0'))) is None:
                maskmovs += 1
                continue
            if ro != rn and only_inline_string(ro, rn, lambda: answer(new, with_arg(rec, b'--string-svc\0'))) is None:
                strings += 1
                continue
            if ro != rn and only_string_mmio(ro, rn) is None:
                str_mmio += 1
                if str_mmio <= 5:
                    muts = string_mmio_mutations(rn)
                    missed = [k for k, m in enumerate(muts) if only_string_mmio(ro, m) is None]
                    if len(muts) != 3 or missed:
                        str_mmio_uncaught += 1
                        if str_mmio_uncaught <= 5:
                            print(f'request {n} (str_mmio): mutations len={len(muts)} missed={missed}')
                continue
            code_bytes = rec[8 + struct.unpack('<I', rec[4:8])[0]:]
            if ro != rn:
                sys_kind, why_sys = _match_inline_sys(ro, rn, code_bytes)
                if why_sys is None:
                    inline_sys += 1
                    muts = inline_sys_mutations(sys_kind, ro, rn, code_bytes)
                    missed = [k for k, m in enumerate(muts) if only_inline_sys(ro, m, code_bytes) is None]
                    if len(muts) < 2 or missed:
                        inline_sys_uncaught += 1
                        if inline_sys_uncaught <= 5:
                            print(f'request {n} (inline_sys {sys_kind}): mutations len={len(muts)} missed={missed}')
                    continue
            if ro != rn and (why := only_probes(ro, rn)) is not None:
                differ += 1
                if differ <= 5:
                    print(f'request {n} differs ({why[:400]}): ' + args[:60].replace(b'\0', b' ').decode(errors='replace'))
            elif ro != rn:
                probes += 1
    for p in (old, new, old32):
        if p: p.stdin.close(); p.wait()
    same = os.path.realpath(a.old) == os.path.realpath(a.fexc)
    print(f'replay: {n} requests ({stream.stat().st_size >> 20} MiB), {differ} differences' +
          (f'; {v6_version} normalized for object version 5->6 (with_v6_version)' if v6_version else '') +
          (f'; {probes} more replies differ only by split stubs that probe (M2 task 4: only_probes)' if probes else '') +
          (f'; {movs} more differ only by bulk REP MOVS (only_bulk_movs, only_bulk_read)' if movs else '') +
          (f'; {stos} more differ only by 64B bulk REP STOS (only_bulk_stos, {stos_uncaught} uncaught mutations)' if stos else '') +
          (f'; {gathers} more differ only by inline gathers (only_inline_gather)' if gathers else '') +
          (f'; {maskmovs} more differ only by inline masked moves (only_inline_maskmov)' if maskmovs else '') +
          (f'; {strings} more differ only by inline string compares (only_inline_string)' if strings else '') +
          (f'; {str_mmio} more differ only by StringCompletion MMIO tags (only_string_mmio, {str_mmio_uncaught} uncaught mutations)' if str_mmio else '') +
          (f'; {inline_sys} more differ only by inline RDTSCP/CR8/LDMXCSR (only_inline_sys, {inline_sys_uncaught} uncaught mutations)' if inline_sys else '') + (' (OLD is NEW: the self-check only)' if same else '') +
          (f'; {n32} of them for 32-bit code, answered by NEW only (none compared: --old32 compares them)' if n32 and not old32 else ''))
    if old32:
        growth = 100 * (size32[1] - size32[0]) / max(size32[0], 1)
        print(f'32-bit: {n32} requests: {same32} replies the same, {moves32} differ only by moves (only_moves), {differ32} otherwise; '
              f'{uncaught} with a mutation not reported; code bytes {size32[0]} -> {size32[1]} ({growth:+.2f}%)')
    return 1 if differ or stos_uncaught or str_mmio_uncaught or inline_sys_uncaught or not n or (a.program32 and not n32) or (old32 and (differ32 or uncaught or not n32)) else 0


if __name__ == '__main__':
    sys.exit(main())
