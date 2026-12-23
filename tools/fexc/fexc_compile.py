"""Asks fexc for code, one program at a time or through `--serve`, and reads the object it writes."""
import struct
import subprocess
import sys
import json
from pathlib import Path


def serve(fexc):
    return subprocess.Popen([fexc, '--serve'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)


def answer(p, record):
    p.stdin.write(record); p.stdin.flush()
    head = p.stdout.read(4)
    if len(head) < 4: sys.exit('a compiler ended while answering')
    return p.stdout.read(struct.unpack('<I', head)[0])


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


BITS = []          # ['--bitness', '32'] under --bits32


def compile_(fexc, hexs, rip, extra=()):
    r = subprocess.run([fexc, '--profile', 'slice1', '--hex', hexs, '--rip', rip, *BITS, *extra], capture_output=True, text=True, timeout=120)
    return json.loads(r.stdout)


def read_object(path):
    f = Path(path).read_bytes()
    h = struct.unpack_from('<8sIIIIQ14I20sBBBBQBBHI', f, 0)
    assert h[0] == b'NFXOBJ\0\x01' and h[1] in (6, 8) and h[2] == 128 and h[3] == len(f)   # 6 (32-bit code 8): no PC table, the PC entries are FEX's RIP stream; SETTING_REGION carries RegionStop table
    (_, _, _, _, bitness, rip, gbytes, ginsns, coff, csize, body, marker, region_end, spill, soff, scount, stop_off, stop_count, roff, rcount,
     sra, nsra, profile, end_reason, settings, fbits, fcount, dcache, span_lo, pre_nzcv) = h
    if settings & 16:
        assert stop_count > 0 and stop_off >= 128 and stop_off + 8 * stop_count <= len(f)
        stops = [struct.unpack_from('<II', f, stop_off + 8 * i) for i in range(stop_count)]
    else:
        assert (stop_off, stop_count, span_lo) == (0, 0, 0)
        stops = []
    sites = [struct.unpack_from('<IIIIi20B', f, soff + 40 * i) for i in range(scount)]
    code = f[coff:coff + csize]
    n, at = struct.unpack_from('<II', code, region_end + 24)
    pcs, end = rip_entries(code, region_end + at, n)
    assert pcs is not None, 'RIP entries past the code'
    return dict(code=code, sites=sites, body=body, spill=spill, rip=rip, bitness=bitness, nsra=nsra, pcs=pcs, relocs=rcount,
                gbytes=gbytes, ginsns=ginsns, profile=profile, end_reason=end_reason, settings=settings, fbits=fbits, fcount=fcount,
                dcache=dcache, span_lo=span_lo, stops=stops, pre_nzcv=pre_nzcv, version=h[1])


END_REASONS = ['', 'end_of_input', 'block_ending_instruction', 'max_instructions', 'fex_instruction_limit', 'system_instruction',
               'unsupported_form', 'dispatch_failure', 'invalid_instruction', 'partial_decode', 'not_executable', 'bad_relocation',
               'unimplemented_instruction', 'instruction_too_long']


def object_vs_json(o, d):
    """Mismatches between the binary object header and the JSON (profile, settings, end reason, feature profile, counts)."""
    out = []
    st, g = d['settings'], d['guest']
    want = [('profile', 1 if st['profile'] == 'slice1' else 0), ('settings', st['tso'] + 2 * st['multiblock'] + 4 * st['dense_pc_table'] + 8 * st['end_marker']),
            ('end_reason', END_REASONS.index(g['end']['reason']) if g['end']['reason'] in END_REASONS else 255),
            ('ginsns', g['instructions_translated']), ('gbytes', g['bytes_translated']),
            ('fbits', sum(1 << i for i, v in enumerate(d['features']['host_features'].values()) if v)),
            ('fcount', len(d['features']['host_features'])), ('dcache', d['features']['dcache_line_log2']),
            ('pre_nzcv', d['state_abi']['state_offsets'].get('natemu_pre_nzcv_register', 0xFFFFFFFF)),
            ('pcs', [(e['native_offset'], e['guest_offset']) for e in d['pc_table']['entries']]), ('relocs', len(d['code']['relocations']))]
    for k, v in want:
        if o[k] != v:
            out.append(f'object {k}={o[k]} but JSON says {v}')
    return out
