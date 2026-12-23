"""The EL0 sampler's files, NAME.samples and NAME.objects (docs/dev/el0-sampler.md; their layout: crates/abi/src/sample.rs): the
records decoded, and where in its object a sample lies."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401
import collections
import mmap
import struct


FILE_MAGIC = int.from_bytes(b'NATEMUSA', 'little')
OBJECTS_MAGIC = int.from_bytes(b'NATEMUOB', 'little')
VERSION = 3
VERSIONS = (1, 2, 3)        # 1/2: 32-byte records without v3 code_class/detached/block_id/store_epoch
RECORD_BYTES = 48
RECORD_BYTES_V1_V2 = 32
OBJECT_FILE_HEADER_BYTES = 32
OBJECT_HEADER_BYTES = 56
CLASS_UNKNOWN, CLASS_TIER0, CLASS_FEXC, CLASS_PIC, CLASS_SPLIT, CLASS_STEP, CLASS_TAIL = range(7)
CLASSES = {
    CLASS_UNKNOWN: 'unknown',
    CLASS_TIER0: 'tier0',
    CLASS_FEXC: 'fexc',
    CLASS_PIC: 'pic',
    CLASS_SPLIT: 'split',
    CLASS_STEP: 'step',
    CLASS_TAIL: 'tail',
}
DETACHED_BIT = 1
FILE, EL0, RESIDENT, HALTED, MARK, CLOCK, VCPU, COUNT, TOGGLE, PASS, EL0_UNKNOWN = range(11)
BLOCK, PROBE, DISPATCH, STEP, HEAD, NO_BLOCK, OUTSIDE = range(1, 8)
PLACES = {BLOCK: 'block', PROBE: 'probe', DISPATCH: 'dispatch', STEP: 'step', HEAD: 'head', NO_BLOCK: 'no_block',
          OUTSIDE: 'outside'}
HOT, DEAD, FAR = 1, 2, 4
OLD = 1                     # a resident sample's flags: rung before every stretch the resident kept (version 2)
AT_BIAS = 4                 # a block sample's `at` is its native offset + 4 (a PIC block's full entry word, -4, is 0)
CALL_SHIFT = 2
CALL_YES, CALL_NO, CALL_UNKNOWN = 1, 2, 3
CALLS = {0: 'none', CALL_YES: 'return', CALL_NO: 'not_call', CALL_UNKNOWN: 'unknown'}
COUNTERS = ['rings', 'halted', 'written', 'lost', 'bells', 'bells_in_wait', 'unknown_calls', 'drained', 'port_accesses',
            'port_ignored', 'not_sampling']
RUN = 0xffff_ffff           # a COUNT record's vCPU for the run's own counters
BY = {0: 'start', 1: 'port', 2: 'signal'}
CONTEXT_BITS, RIP_BITS = 40, 48
M56 = (1 << 56) - 1
# The code object a served answer is (crates/abi/src/code_object.rs `Header`): the fields the report reads.
CODE_MAGIC = b'NFXOBJ\0\x01'
CODE_HEADER = struct.Struct('<8sIIIIQIIIIIII')   # magic .. code_region_end
REC_V12 = struct.Struct('<4Q')
REC = struct.Struct('<6Q')
OBJ = struct.Struct('<IBBHQQQQQII')
KINDS = {EL0: 'el0', EL0_UNKNOWN: 'el0_unknown', RESIDENT: 'resident', HALTED: 'halted'}


class FormatError(Exception):
    pass


def sample(w):
    """A resident record ([`Sample::decode`]) as a dict (handles v1/v2 4-word and v3 6-word records)."""
    rip = w[1] & ((1 << RIP_BITS) - 1)
    if rip >> (RIP_BITS - 1): rip |= ~((1 << RIP_BITS) - 1) & (2 ** 64 - 1)
    if len(w) >= 6:
        raw_id = w[4] & 0xffff_ffff
        block_id = raw_id if raw_id else None
        code_class = CLASSES.get((w[4] >> 32) & 0xff, 'unknown')
        detached = bool((w[4] >> 40) & DETACHED_BIT)
        store_epoch = w[5]
    else:
        block_id = None
        code_class = 'unknown'
        detached = None
        store_epoch = None
    return dict(time=w[0], rip=rip, flushes=w[1] >> 48 & 0xfff, flags=w[1] >> 60, context=w[2] & ((1 << CONTEXT_BITS) - 1),
                at=w[2] >> 40 & 0xffff, place=w[2] >> 56 & 0xf, kind=w[2] >> 60, frame=w[3] & 0xffff_ffff, since=w[3] >> 32,
                block_id=block_id, code_class=code_class, detached=detached, store_epoch=store_epoch)


def host(w):
    """A host record ([`HostRecord::decode`]) as a dict."""
    return dict(kind=w[2] >> 60, time=w[0], value1=w[1], value2=w[2] & M56, value3=w[3] & 0xffff_ffff, value4=w[3] >> 32)


def offset(s):
    """A block sample's native offset in its block's code (from the object's code byte 0; -4: a PIC block's full entry), or
    None when it did not fit `at` (FAR)."""
    return None if s['flags'] & FAR else s['at'] - AT_BIAS


def privilege(context, rip, has_context):
    """'user' (CPL 3) or 'kernel' (CPL 0) from a code context; from the RIP's sign where there is none."""
    if has_context: return 'user' if context & 3 == 3 else 'kernel' if context & 3 == 0 else f'cpl{context & 3}'
    return 'kernel' if rip >> 63 else 'user'


def mode(context):
    return {1: '64', 2: '32', 3: '16'}.get(context >> 2 & 3, '?')


class Objects:
    """NAME.objects: every distinct answer served, indexed by (RIP, frame, context) and by (frame, page offset, context)
    (a block placed from a template at another RIP of the same page offset has the bytes of the answer it came from, if the
    frame held the same bytes then: a frame can hold other pages over a run, and a pool copy's answer may have been served
    on another frame, so a page match is checked against the block's sampled offsets)."""

    def __init__(self, path):
        self.path = pathlib.Path(path)
        f = open(self.path, 'rb')
        size = self.path.stat().st_size
        self.data = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) if size else b''
        f.close()
        if size < OBJECT_FILE_HEADER_BYTES: raise FormatError(f'{self.path}: no header')
        magic, version, _, _ = REC_V12.unpack_from(self.data, 0)
        if magic != OBJECTS_MAGIC or version & 0xffff_ffff not in VERSIONS or version >> 32 != OBJECT_HEADER_BYTES:
            raise FormatError(f'{self.path}: not a version 1, 2 or 3 objects file')
        self.exact, self.page, self.count = collections.defaultdict(list), collections.defaultdict(list), 0
        at = OBJECT_FILE_HEADER_BYTES
        while at < size:
            if at + OBJECT_HEADER_BYTES > size: raise FormatError(f'{self.path}: record at {at} cut short')
            length, _, _, _, rip, frame0, _, context, _, nobj, nguest = OBJ.unpack_from(self.data, at)
            if length < OBJECT_HEADER_BYTES + nobj + nguest or length % 8 or at + length > size:
                raise FormatError(f'{self.path}: record at {at}: length {length} for {nobj} + {nguest} bytes')
            self.exact[(rip, frame0 >> 12, context)].append(at)
            self.page[(frame0 >> 12, rip & 0xfff, context)].append(at)
            self.count += 1
            at += length

    def record(self, at):
        length, source, vcpu, _, rip, frame0, frame1, context, hsh, nobj, nguest = OBJ.unpack_from(self.data, at)
        body = at + OBJECT_HEADER_BYTES
        obj = bytes(self.data[body:body + nobj])
        r = dict(offset=at, source=source, vcpu=vcpu, rip=rip, frame0=frame0, frame1=frame1, context=context, hash=hsh,
                 object=obj, guest=bytes(self.data[body + nobj:body + nobj + nguest]))
        r['code'] = code_header(obj)
        return r

    def find(self, rip, frame, context):
        """(record offsets, how): the answers served for this block, exactly or by page offset; ([], None) if none."""
        if hits := self.exact.get((rip, frame, context)): return hits, 'exact'
        if hits := self.page.get((frame, rip & 0xfff, context)): return hits, 'page'
        return [], None

    def find_rip(self, rip, context):
        """The record offsets of answers served for `rip` in `context`, on any frame (a link target's: its frame unknown)."""
        if not hasattr(self, 'by_rip'):
            self.by_rip = collections.defaultdict(list)
            for (r, _, c), hits in self.exact.items(): self.by_rip[(r, c)] += hits
        return self.by_rip.get((rip, context), [])


def code_header(obj):
    """The code object's header fields the report reads, or None if the bytes are not a code object."""
    if len(obj) < CODE_HEADER.size or obj[:8] != CODE_MAGIC: return None
    (_, version, header_size, total, bitness, rip, guest_bytes, guest_insns, code_offset, code_size, body_offset,
     end_marker, region_end) = CODE_HEADER.unpack_from(obj, 0)
    return dict(version=version, header_size=header_size, total_size=total, guest_bitness=bitness, guest_rip=rip,
                guest_bytes=guest_bytes, guest_insns=guest_insns, code_offset=code_offset, code_size=code_size,
                body_offset=body_offset, end_marker_offset=end_marker, code_region_end=region_end)


def locate(objects, s):
    """A block sample's (place BLOCK, PROBE or STEP) object and word: None if the place has no block or no object was
    served for it; else {record, how ('exact' or 'page'), candidates (answers with that key: their bytes differ), offset
    (the native offset in the object's code: a PIC block's full entry is at -4; None when it did not fit the record, FAR),
    word_index, word (its 4 bytes; None outside the code region: FEX's tail is not placed), beyond (a sample past the code
    region: a fault the report counts)}. The first candidate is taken; of a page match, the first whose code region holds
    the offset, and None (no object known) when none does."""
    if s['place'] not in (BLOCK, PROBE, STEP): return None
    if s.get('code_class') == 'tier0': return None
    hits, how = objects.find(s['rip'], s['frame'], s['context'])
    if not hits: return None
    off = offset(s)
    r = objects.record(hits[0])
    if how == 'page' and off is not None:
        # (A page match is the answer served for another RIP, of the bytes the frame held then: the first whose code region
        # holds the offset. None does: the block's code is another answer (the frame held other bytes when these were
        # served, and the block's came from the pool, served on another frame), so no object is known.)
        r = next((x for x in map(objects.record, hits) if x['code'] and off + 4 <= x['code']['code_region_end']), None)
        if r is None: return None
    c, word = r['code'], None
    # Admission places the code region only (code_region_end); FEX's tail after it is stripped, so no sample lies there.
    beyond = bool(c) and off is not None and (off < -4 or off + 4 > c['code_region_end'])
    if c and off is not None and 0 <= off and off + 4 <= c['code_region_end']:
        base = c['code_offset'] + off
        word = r['object'][base:base + 4] if base + 4 <= len(r['object']) else None
    return dict(record=r, how=how, candidates=len(hits), offset=off, word_index=off // 4 if off is not None and off >= 0 else None,
                word=word, beyond=beyond)
