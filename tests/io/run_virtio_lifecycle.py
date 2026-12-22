#!/usr/bin/env python3
"""Deterministic block lifecycle checks through ordinary guest virtio MMIO.

Uses the testing driver's native-call schedule only; queue validation, copies,
reset, IRQ and power drain are production paths. Run from a retained source build.
Fourteen N=1 cases and two N=2 cases (power/HLT, and code-page: a block read overwrites a page
both vCPUs executed, so the windowless copy must post both and wait for their drains before
publishing), no retries, at most 120 seconds per VM. Three cases force concurrent-request
schedules: out-of-order completion, a canceled completion window covering four requests, and a
reset with requests completed, running and queued. No throughput claims.
Windowless edge cases: table-page (N=1: a read into a page the guest walked as a page table, then
unlinked: no window, and the relinked walk must reach the new frame); inactive-root (N=1: the read
overwrites the page table of an address space the guest has left, and only the MOV to CR3 that
returns to it, with no INVLPG and no PCID, may show the new frames; a resident whose
`root_cache::validate_slot` answers true without comparing must fail it); drain-expiry
(N=2: the peer holder sits in a 300 ms port exit, so the 50 ms drain deadline expires and the
publication goes through a window); publish-reset/-disable/-power (N=1, hooks build: the code-page
completion is held just before publication until the lifecycle access defers behind it; it must
publish once without an interrupt and retire, then the fresh generation or S5 proceeds).
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import testkit.results as tkr  # noqa: E402
import argparse
import copy
import fcntl
import hashlib
import json
import pathlib
import struct
import subprocess
import sys
import tempfile
import time

from run_io_windows import ROOT, digest, stop_group
sys.path.insert(0, str(ROOT / 'tools/reference'))
import ref
from io_common import VM_LOCK
BASE, CODE, STACK, MMIO = 0x400000, 0x100000, 0x300000, 0xf0000000
SIZE, DISK_SIZE = 0x20000, 2 * 1024 * 1024
CASES = ('reset', 'disable', 'power-scalar', 'power-rep', 'power-sync-error',
         'read-error', 'write-error', 'malformed', 'malformed-later', 'fullqueue', 'power-rep-halt',
         'out-of-order', 'cancel-batch', 'reset-mixed', 'code-page',
         'table-page', 'inactive-root', 'drain-expiry', 'publish-reset', 'publish-disable', 'publish-power',
         'batch-read-error', 'batch-write-error', 'flush-error', 'flush-error-power', 'sync-error-writethrough')
# Cases whose judgement depends on scheduling (a 3 s schedule barrier, the 50 ms drain deadline, a fixed guest delay against
# a 300 ms port exit): they take the VM lock exclusively, the rest shared.
TIMED = ('reset', 'disable', 'power-scalar', 'power-rep', 'power-sync-error', 'power-rep-halt', 'out-of-order', 'cancel-batch',
         'reset-mixed', 'code-page', 'drain-expiry', 'publish-reset', 'publish-disable', 'publish-power')
# Cases using the flush-error schedule (the first plain sync fails; block.rs `Sticky` fails every later one).
FLUSH_ERROR_CASES = ('flush-error', 'flush-error-power', 'sync-error-writethrough')
BATCH_ERROR_CASES = ('batch-read-error', 'batch-write-error')
MODES = {'reset': 'hold-reset', 'disable': 'hold-disable', 'power-scalar': 'hold-power',
         'power-rep': 'hold-power', 'power-sync-error': 'power-sync-error', 'power-rep-halt': 'hold-power-halt',
         'out-of-order': 'out-of-order', 'cancel-batch': 'cancel-batch', 'reset-mixed': 'reset-mixed',
         **{c: 'flush-error' for c in FLUSH_ERROR_CASES}, 'publish-reset': 'hold-publish-reset', 'publish-disable': 'hold-publish-disable', 'publish-power': 'hold-publish-power'}
# The device reset's register readback (offset, saved at, value), shared by the reset cases.
RESET_READBACK = ((0x60, 0xe000, 0), (0x70, 0xe004, 0), (0x44, 0xe008, 0))
PEER_CODE, PEER_MARKER, PEER_R15 = 0x110000, 0x48414c5450454552, 0x5151
# code-page: the executed page the block read overwrites, its old and new results, the disk
# sector holding the new code, and the vCPUs' handshake words and results (in BASE RAM).
TARGET, OLD, NEW, TARGET_SECTOR = 0x120000, 0x11111111, 0x22222222, 8
GO1, ACK1, GO2, ACK2, RESULT1, RESULT2 = (BASE + 0xe200 + 4 * i for i in range(6))
# table-page: the guest's own tables (PML4, PDPT, PDs for 0-1 GiB and 3-4 GiB), the page PT_PAGE
# walked as the page table of TABLE_VA, its old and new frames' markers, and the sector holding
# PT_PAGE's new first entry.
PT_PAGE, PML4, PDPT, PD0, PD3 = (BASE + 0x8000 + 0x1000 * i for i in range(5))
FRAME_X, FRAME_Y, TABLE_VA, TABLE_SECTOR, MARK_X, MARK_Y = BASE + 0xd000, BASE + 0xf000, 0x800000, 16, 0x58581111, 0x59592222
# inactive-root: PT_PAGE's second entry maps CODE_X, then CODE_Y; the other root (its PML4, PDPT, PD) lacks TABLE_VA.
TABLE_CASES = ('table-page', 'inactive-root')
CODE_X, CODE_Y, OTHER_PML4, OTHER_PDPT, OTHER_PD0 = (BASE + 0x18000 + 0x1000 * i for i in range(5))
# Cases with a second vCPU, and the holder cases (the submitting vCPU or its peer executed the page).
PEER_CASES, HOLDER_CASES = ('power-rep-halt', 'code-page', 'drain-expiry'), ('code-page', 'drain-expiry', 'publish-reset', 'publish-disable', 'publish-power')


def target_code(value):
    return ref.assemble(f'mov eax, {value:#x}\nret')


def pattern(label, size):
    return b''.join(hashlib.sha256(label + i.to_bytes(8, 'little')).digest()
                    for i in range((size + 31) // 32))[:size]


def put(memory, address, fmt, *values):
    struct.pack_into(fmt, memory, address - BASE, *values)


def store(memory, address, data):
    memory[address - BASE:address - BASE + len(data)] = data


def fixture(case, work):
    """Generate one guest and its complete RAM/file oracle before execution."""
    memory = bytearray(SIZE)
    disk = pattern(b'natemu-lifecycle-disk-v1', DISK_SIZE)
    payload = pattern(b'natemu-lifecycle-out-v1', 512)
    split_payload = pattern(b'natemu-lifecycle-split-v1', 1024)
    assembly, check = [], 0

    def emit(text): assembly.append(text)
    # SIZE_MAX, SEG_MAX and FLUSH; write-through without FLUSH.
    driver_features = 0x6 if case == 'sync-error-writethrough' else 0x206
    def expect(operand, value, width='dword'):
        nonlocal check
        check += 1
        emit(f'mov r15, {check}\ncmp {width} ptr [{operand:#x}], {value}\njne failed')
    def reg(value):
        nonlocal check
        check += 1
        emit(f'mov r15, {check}\ncmp eax, {value}\njne failed')
    def mmwrite(offset, value): emit(f'mov dword ptr [r12 + {offset:#x}], {value}')
    def readreg(offset): emit(f'mov eax, dword ptr [r12 + {offset:#x}]')
    def negotiate():
        for offset, value in ((0x70, 0), (0x70, 1), (0x70, 3), (0x24, 0),
                              (0x20, driver_features), (0x24, 1), (0x20, 1), (0x70, 11)):
            mmwrite(offset, value)
        readreg(0x70); reg(11)
    def configure(q):
        for offset, value in ((0x30, 0), (0x38, 128), (0x80, q), (0x84, 0),
                              (0x90, q + 0x1000), (0x94, 0), (0xa0, q + 0x2000),
                              (0xa4, 0), (0x44, 1), (0x70, 15)):
            mmwrite(offset, value)
        readreg(0x44); reg(1)
        readreg(0x70); reg(15)
    def desc(q, i, addr, length, flags=0, next_=0):
        put(memory, q + i * 16, '<QIHH', addr, length, flags, next_)
    def request(q, head, kind, sector=0, malformed=False, data=None, segments=1):
        outside = data is not None
        header, status, data = q + 0x3000 + head * 32, q + 0x5000 + head, data if outside else q + 0x6000 + head * 512
        put(memory, header, '<IIQ', kind, 0, sector)
        store(memory, status, b'\xa5')
        if kind == 4:
            desc(q, head, header, 16, 1, head + 1)
            desc(q, head + 1, status, 1, 2)
        else:
            if not outside: store(memory, data, (payload if segments == 1 else split_payload) if kind == 1 else b'\xa5' * 512 * segments)
            desc(q, head, header, 16, 1, head + 1)
            if malformed:
                desc(q, head + 1, data, 256, 3, head + 2)
                desc(q, head + 2, 0x4000000 - 128, 256, 3, head + 3)
                desc(q, head + 3, status, 1, 2)
            else:
                # `segments` 512-byte data descriptors: one logical stream, one native call.
                for i in range(segments): desc(q, head + 1 + i, data + 512 * i, 512, 3 if kind == 0 else 1, head + 2 + i)
                desc(q, head + 1 + segments, status, 1, 2)
        return {'head': head, 'status': status, 'data': data, 'kind': kind, 'sector': sector, 'outside': outside}
    def avail(q, heads):
        put(memory, q + 0x1002, '<H', len(heads))
        for i, head in enumerate(heads): put(memory, q + 0x1004 + 2 * i, '<H', head)
    def wait_used(q, n):
        label = f'used_{q:x}_{n}'
        emit(f'{label}:\ncmp word ptr [{q + 0x2002:#x}], {n}\njne {label}')
    def irq(q, bit=1):
        # Wait for every bit: a concurrent completion may raise its own after another's.
        label = f'irq_{len(assembly)}'
        emit(f'{label}:'); readreg(0x60)
        emit(f'mov ecx, eax\nand ecx, {bit}\ncmp ecx, {bit}\njne {label}\nmov dword ptr [{q + 0xe00c:#x}], eax')
        reg(bit); mmwrite(0x64, bit); readreg(0x60); reg(0)
        emit(f'mov dword ptr [{q + 0xe010:#x}], eax')
    def hold():
        emit('mov edx, 0x600\nheld:\nin al, dx\ntest al, al\njz held')
    def notify(): mmwrite(0x50, 0)
    def submit_next(q, head, count):
        emit(f'mov word ptr [{q + 0x1004 + 2 * (count - 1):#x}], {head}\n'
             f'mov word ptr [{q + 0x1002:#x}], {count}')
        notify(); wait_used(q, count); irq(q)

    emit(f'mov r12, {MMIO:#x}')
    readreg(0); reg(0x74726976)
    readreg(4); reg(2)
    readreg(8); reg(2)
    negotiate(); configure(BASE)
    q, completed, later_avail, quiet = BASE, [], [], []
    expected_disk = bytearray(disk)
    canceled = case in ('reset', 'disable', 'malformed')
    power = case.startswith('power-') or case in ('publish-power', 'flush-error-power')
    if case == 'malformed-later':
        first = request(q, 0, 0)
        second = request(q, 3, 0, 1, malformed=True)
        # Both heads are published together: a valid first completion must not admit the
        # malformed captured successor or touch any of its payload/status bytes.
        avail(q, [0, 3]); notify(); wait_used(q, 1)
        emit('malformed_later_wait:'); readreg(0x70)
        emit('test eax, 64\njz malformed_later_wait')
        emit(f'mov dword ptr [{q + 0xe014:#x}], eax')
        irq(q, 3)
        expect(q + 0x2002, 1, 'word'); expect(first['status'], 0, 'byte'); expect(second['status'], 0xa5, 'byte')
        mmwrite(0x70, 0)
        completed.append((q, 0, first, 0, disk[:512]))
    elif case == 'out-of-order':
        # The sector-0 read is held until the sector-1 read has been published, so used slots
        # follow completion order, not admission order.
        first, second = request(q, 0, 0, 0), request(q, 3, 0, 1)
        avail(q, [0, 3]); notify(); wait_used(q, 2)
        mmwrite(0x44, 0); readreg(0x44); reg(0); irq(q)
        completed += [(q, 0, second, 0, disk[512:1024]), (q, 1, first, 0, disk[:512])]
    elif case in ('cancel-batch', 'reset-mixed'):
        if case == 'cancel-batch':
            # Four reads finish; the completion covering them is held until the reset defers
            # behind them, so that window is never granted.
            old, published = [request(q, 3 * i, 0, i) for i in range(4)], 0
        else:
            # A read and an unsupported request complete (the immediate answer first); five
            # sector-0 reads are then held on the four workers or queued when the reset defers.
            old = [request(q, 0, 0, 1), request(q, 3, 123)] + [request(q, 6 + 3 * i, 0, 0) for i in range(5)]
            published = 2
            quiet += [(q, 0, old[1], 2, b''), (q, 1, old[0], 0, disk[512:1024])]
        avail(q, [r['head'] for r in old]); notify()
        if published: wait_used(q, published)
        hold(); mmwrite(0x70, 0)
        for offset, saved, value in RESET_READBACK:
            readreg(offset); emit(f'mov dword ptr [{q + saved:#x}], eax'); reg(value)
        expect(q + 0x2002, published, 'word')
        for r in old[published:]: expect(r['status'], 0xa5, 'byte')
        fresh = request(q + 0x10000, 0, 0, 4)
        avail(q + 0x10000, [0]); negotiate()
        configure(q + 0x10000); notify(); wait_used(q + 0x10000, 1); irq(q + 0x10000)
        completed.append((q + 0x10000, 0, fresh, 0, disk[2048:2560]))
    elif case in TABLE_CASES:
        # table-page: the guest walks PT_PAGE as a page table, unlinks it (entry cleared, INVLPG), lets a
        # block read overwrite it, relinks it: the walk after it must reach the new frame, not a stale
        # translation of the old one. inactive-root: it leaves PT_PAGE's root for another instead, and
        # comes back to it.
        # Accessed (and leaf Dirty) bits are preset, so the walker's A/D updates leave RAM exact.
        def pte(table, index, value): put(memory, table + 8 * index, '<Q', value | 0x23 | (value & 0x80) >> 1)
        pte(PML4, 0, PDPT); pte(PDPT, 0, PD0); pte(PDPT, 3, PD3)
        for i in range(3): pte(PD0, i, i << 21 | 0x80)
        pte(PD0, TABLE_VA >> 21, PT_PAGE); pte(PD3, MMIO >> 21 & 511, MMIO | 0x98)
        pte(PT_PAGE, 0, FRAME_X | 0x40); put(memory, FRAME_X, '<I', MARK_X); put(memory, FRAME_Y, '<I', MARK_Y)
        inactive = case == 'inactive-root'
        entries = (FRAME_Y | 0x63).to_bytes(8, 'little')
        if inactive:
            pte(PT_PAGE, 1, CODE_X | 0x40); entries += (CODE_Y | 0x63).to_bytes(8, 'little')
            store(memory, CODE_X, target_code(OLD)); store(memory, CODE_Y, target_code(NEW))
            pte(OTHER_PML4, 0, OTHER_PDPT); pte(OTHER_PDPT, 0, OTHER_PD0); pte(OTHER_PDPT, 3, PD3)
            for i in range(3): pte(OTHER_PD0, i, i << 21 | 0x80)
        sector = entries.ljust(512, b'\0')
        disk = bytearray(disk); disk[512 * TABLE_SECTOR:512 * TABLE_SECTOR + 512] = sector
        disk = bytes(disk); expected_disk = bytearray(disk)
        entry = PD0 + 8 * (TABLE_VA >> 21)
        emit(f'mov rax, {PML4:#x}\nmov cr3, rax\nmov eax, dword ptr [{TABLE_VA:#x}]'); reg(MARK_X)
        emit(f'mov dword ptr [{RESULT1:#x}], eax')
        run = f'mov rax, {TABLE_VA + 0x1000:#x}\ncall rax'
        if inactive: emit(run); reg(OLD); emit(f'mov rax, {OTHER_PML4:#x}\nmov cr3, rax')
        else: emit(f'mov qword ptr [{entry:#x}], 0\ninvlpg [{TABLE_VA:#x}]')
        read = request(q, 0, 0, TABLE_SECTOR, data=PT_PAGE)
        avail(q, [0]); notify(); wait_used(q, 1); irq(q)
        expect(read['status'], 0, 'byte')
        if inactive: emit(f'mov rax, {PML4:#x}\nmov cr3, rax')
        else: emit(f'mov rax, {PT_PAGE | 0x23:#x}\nmov qword ptr [{entry:#x}], rax\ninvlpg [{TABLE_VA:#x}]')
        emit(f'mov eax, dword ptr [{TABLE_VA:#x}]'); reg(MARK_Y); emit(f'mov dword ptr [{RESULT2:#x}], eax')
        if inactive: emit(run); reg(NEW)
        completed.append((q, 0, read, 0, sector))
    elif case.startswith('publish-'):
        # The vCPU executed TARGET; a block read overwrites it and the driver holds the completion
        # just before publication (body written, drains done) until the reset, queue disable or S5
        # defers behind it. The granted completion must publish exactly once (no interrupt: the
        # lifecycle closed its incarnation) and retire; the vCPU then runs only the new code.
        kind = case.split('-')[1]
        disk = bytearray(disk)
        disk[512 * TARGET_SECTOR:512 * TARGET_SECTOR + 512] = target_code(NEW).ljust(512, b'\xcc')
        disk = bytes(disk); expected_disk = bytearray(disk)
        emit(f'mov rax, {TARGET:#x}\ncall rax'); reg(OLD)
        read = request(q, 0, 0, TARGET_SECTOR, data=TARGET)
        avail(q, [0]); notify(); hold()
        if kind == 'power':
            emit('xor r15d, r15d\nmov edx, 0xb004\nmov eax, 0x2000\npower_instruction:\nout dx, ax\npower_after:\nmov r15, 0xbad')
            completed.append((q, 0, read, 0, disk[512 * TARGET_SECTOR:512 * TARGET_SECTOR + 512]))
        else:
            mmwrite(0x44 if kind == 'disable' else 0x70, 0)
            for offset, saved, value in ((0x60, 0xe000, 0), (0x70, 0xe004, 15 if kind == 'disable' else 0), (0x44, 0xe008, 0)):
                readreg(offset); emit(f'mov dword ptr [{q + saved:#x}], eax'); reg(value)
            expect(q + 0x2002, 1, 'word'); expect(read['status'], 0, 'byte')
            emit(f'mov rax, {TARGET:#x}\ncall rax'); reg(NEW)
            quiet.append((q, 0, read, 0, disk[512 * TARGET_SECTOR:512 * TARGET_SECTOR + 512]))
            fresh = request(q + 0x10000, 0, 0, 1)
            avail(q + 0x10000, [0])
            if kind != 'disable': negotiate()
            configure(q + 0x10000); notify(); wait_used(q + 0x10000, 1); irq(q + 0x10000)
            completed.append((q + 0x10000, 0, fresh, 0, disk[512:1024]))
    elif case in ('code-page', 'drain-expiry'):
        # Both vCPUs execute TARGET (each marks it as translated); the peer then spins. A block
        # read overwrites TARGET with new code; both must run the new code after completion.
        # drain-expiry: the peer is in a 300 ms port exit (601H) when the read completes, so its
        # drain outlasts the 50 ms deadline and the publication must go through a window.
        def call_target(): emit(f'mov rax, {TARGET:#x}\ncall rax')
        def await_word(address):
            label = f'await_{len(assembly)}'
            emit(f'{label}:\ncmp dword ptr [{address:#x}], 1\njne {label}')
        disk = bytearray(disk)
        disk[512 * TARGET_SECTOR:512 * TARGET_SECTOR + 512] = target_code(NEW).ljust(512, b'\xcc')
        disk = bytes(disk); expected_disk = bytearray(disk)
        call_target(); reg(OLD)
        emit(f'mov dword ptr [{GO1:#x}], 1'); await_word(ACK1)
        # Let the peer reach its port exit (a few instructions after ACK1) before submitting.
        if case == 'drain-expiry': emit('mov ecx, 0x1000000\ndelay:\ndec ecx\njnz delay')
        read = request(q, 0, 0, TARGET_SECTOR, data=TARGET)
        avail(q, [0]); notify(); wait_used(q, 1); irq(q)
        expect(read['status'], 0, 'byte')
        call_target(); reg(NEW)
        emit(f'mov dword ptr [{GO2:#x}], 1'); await_word(ACK2)
        expect(RESULT1, OLD); expect(RESULT2, NEW)
        completed.append((q, 0, read, 0, disk[512 * TARGET_SECTOR:512 * TARGET_SECTOR + 512]))
    elif case == 'fullqueue':
        requests = [request(q, i, 4) for i in range(0, 128, 2)]
        avail(q, [r['head'] for r in requests]); notify(); wait_used(q, 64)
        # Close after RAM publication so a final IRQ cannot race the acknowledgement.
        mmwrite(0x44, 0); readreg(0x44); reg(0); irq(q)
        completed += [(q, i, r, 0, b'') for i, r in enumerate(requests)]
    elif case in BATCH_ERROR_CASES:
        # Four requests published together go to the worker pool. The two-segment request at
        # sector 2 is one 1024-byte call: short (256 bytes), then its continuation fails. Only it
        # reports IOERR: a failed IN leaves its whole buffer untouched (used length 0), a failed OUT
        # keeps its landed 256-byte prefix (no rollback; used length 1). The other three complete in
        # any order; a later FLUSH and a re-read of sectors 2-3 succeed.
        write = case == 'batch-write-error'
        split = request(q, 4, 1 if write else 0, 2, segments=2)
        others = [request(q, 0, 0, 0), request(q, 8, 1, 8), request(q, 12, 0, 10)]
        avail(q, [0, 4, 8, 12]); notify(); wait_used(q, 4); irq(q)
        for r in (split, *others): expect(r['status'], 1 if r is split else 0, 'byte')
        if write: expected_disk[1024:1280] = split_payload[:256]
        expected_disk[4096:4608] = payload
        completed += [(q, 0, split, 1, b''), (q, 1, others[0], 0, disk[:512]), (q, 2, others[1], 0, b''),
                      (q, 3, others[2], 0, disk[5120:5632])]
        flush = request(q, 16, 4)
        submit_next(q, 16, 5); later_avail.append((q, 5, 16))
        completed.append((q, 4, flush, 0, b''))
        reread = request(q, 20, 0, 2, segments=2)
        submit_next(q, 20, 6); later_avail.append((q, 6, 20))
        completed.append((q, 5, reread, 0, bytes(expected_disk[1024:2048])))
        readreg(0x70); reg(15)
    elif case == 'flush-error':
        # A write, then a FLUSH whose fsync fails (IOERR), then a second FLUSH: still IOERR, with no host call (a host
        # sync failure is sticky for the launch: block.rs `Sticky`), then a read of the written sector (reads still work).
        write = request(q, 0, 1, 8)
        avail(q, [0]); notify(); wait_used(q, 1); irq(q)
        expected_disk[4096:4608] = payload
        completed.append((q, 0, write, 0, b''))
        for index, head, status in ((1, 3, 1), (2, 5, 1)):
            flush = request(q, head, 4)
            submit_next(q, head, index + 1); later_avail.append((q, index + 1, head))
            expect(flush['status'], status, 'byte')
            completed.append((q, index, flush, status, b''))
        reread = request(q, 7, 0, 8)
        submit_next(q, 7, 4); later_avail.append((q, 4, 7))
        completed.append((q, 3, reread, 0, payload))
        readreg(0x70); reg(15)
    elif case == 'flush-error-power':
        # A write, a FLUSH whose fsync fails (IOERR), then S5: the final full sync fails without a call (sticky), so
        # power-off fails with the contained shutdown error. No IRQ acknowledgement (as the other power cases).
        write, flush = request(q, 0, 1, 8), request(q, 3, 4)
        avail(q, [0]); notify(); wait_used(q, 1)
        emit(f'mov word ptr [{q + 0x1006:#x}], 3\nmov word ptr [{q + 0x1002:#x}], 2'); notify(); wait_used(q, 2)
        later_avail.append((q, 2, 3))
        expect(write['status'], 0, 'byte'); expect(flush['status'], 1, 'byte')
        expected_disk[4096:4608] = payload
        completed += [(q, 0, write, 0, b''), (q, 1, flush, 1, b'')]
        emit('xor r15d, r15d\nmov edx, 0xb004\nmov eax, 0x2000\npower_instruction:\nout dx, ax\npower_after:\nmov r15, 0xbad')
    elif case == 'sync-error-writethrough':
        # FLUSH not negotiated: each OUT syncs. The first OUT's sync fails (IOERR, its data landed: no rollback); the
        # second OUT lands too but its sync is refused without a call (IOERR); a read still works.
        first = request(q, 0, 1, 8)
        avail(q, [0]); notify(); wait_used(q, 1); irq(q)
        second = request(q, 3, 1, 8)
        submit_next(q, 3, 2); later_avail.append((q, 2, 3))
        reread = request(q, 6, 0, 8)
        submit_next(q, 6, 3); later_avail.append((q, 3, 6))
        expect(first['status'], 1, 'byte'); expect(second['status'], 1, 'byte')
        expected_disk[4096:4608] = payload
        completed += [(q, 0, first, 1, b''), (q, 1, second, 1, b''), (q, 2, reread, 0, payload)]
        readreg(0x70); reg(15)
    else:
        kind = 1 if power or case == 'write-error' else 0
        first = request(q, 0, kind, 8 if kind == 1 else 0, case == 'malformed')
        avail(q, [0]); notify()
        if power:
            hold()
            put(memory, BASE + 0xf000, '<HH', 0x2000, 0x2000)
            emit('xor r15d, r15d\nmov edx, 0xb004')
            if case in ('power-rep', 'power-rep-halt'):
                emit(f'mov esi, {BASE + 0xf000:#x}\nmov ecx, 2\npower_instruction:\nrep outsw\npower_after:')
            else:
                emit('mov eax, 0x2000\npower_instruction:\nout dx, ax\npower_after:')
            emit('mov r15, 0xbad')
            expected_disk[4096:4608] = payload
            completed.append((q, 0, first, 0, b''))
        elif canceled:
            if case == 'malformed':
                emit('malformed_wait:'); readreg(0x70)
                emit('test eax, 64\njz malformed_wait')
                emit(f'mov dword ptr [{q + 0xe014:#x}], eax')
                irq(q, 2)
            else: hold()
            mmwrite(0x44 if case == 'disable' else 0x70, 0)
            for offset, saved, value in ((0x60, 0xe000, 0), (0x70, 0xe004, 15 if case == 'disable' else 0), (0x44, 0xe008, 0)):
                readreg(offset); emit(f'mov dword ptr [{q + saved:#x}], eax'); reg(value)
            expect(q + 0x2002, 0, 'word'); expect(first['status'], 0xa5, 'byte')
            fresh = request(q + 0x10000, 0, 0, 1)
            avail(q + 0x10000, [0])
            if case != 'disable': negotiate()
            configure(q + 0x10000); notify(); wait_used(q + 0x10000, 1); irq(q + 0x10000)
            completed.append((q + 0x10000, 0, fresh, 0, disk[512:1024]))
        else:
            wait_used(q, 1); irq(q)
            expect(first['status'], 1, 'byte')
            completed.append((q, 0, first, 1, b''))
            second = request(q, 3, 0, 8 if case == 'write-error' else 1)
            if case == 'write-error': expected_disk[4096:4352] = payload[:256]
            submit_next(q, 3, 2); later_avail.append((q, 2, 3))
            data = bytes(expected_disk[4096:4608]) if case == 'write-error' else disk[512:1024]
            completed.append((q, 1, second, 0, data))
            if case == 'write-error':
                flush = request(q, 6, 4)
                submit_next(q, 6, 3); later_avail.append((q, 3, 6))
                completed.append((q, 2, flush, 0, b''))
            readreg(0x70); reg(15)
    if not power: emit('xor r15d, r15d')
    emit('jmp finished\nfailed:\nnop\nfinished:\nnop')
    asm = '\n'.join(assembly)
    code, labels = ref.assemble(asm, labels=True)
    expected = bytearray(memory)
    for target, index, req, status, data in completed + quiet:
        store(expected, req['status'], bytes([status]))
        if data and not req['outside']: store(expected, req['data'], data)
        length = 0 if req['kind'] == 0 and status else len(data) + 1
        put(expected, target + 0x2004 + 8 * index, '<II', req['head'], length)
        put(expected, target + 0x2002, '<H', index + 1)
    # Completions the guest acknowledged by interrupt (not those a reset overtook).
    for target, *_ in completed:
        if not power: put(expected, target + 0xe00c, '<I', 1)
    for target, count, head in later_avail:
        put(expected, target + 0x1002, '<H', count)
        put(expected, target + 0x1004 + 2 * (count - 1), '<H', head)
    if case in ('disable', 'publish-disable'): put(expected, BASE + 0xe004, '<I', 15)
    if case in ('code-page', 'drain-expiry'):
        for address, value in ((GO1, 1), (ACK1, 1), (GO2, 1), (ACK2, 1), (RESULT1, OLD), (RESULT2, NEW)):
            put(expected, address, '<I', value)
    if case in TABLE_CASES:
        store(expected, PT_PAGE, completed[0][4])
        put(expected, RESULT1, '<I', MARK_X); put(expected, RESULT2, '<I', MARK_Y)
    if case in ('malformed', 'malformed-later'):
        put(expected, BASE + 0xe014, '<I', 15 | 64)
        put(expected, BASE + 0xe00c, '<I', 3 if case == 'malformed-later' else 2)
    regs = [0] * 16; regs[4] = STACK + 0xff0
    lines = ['identity', f'mmio {MMIO:#x} {MMIO:#x} unassigned', f'body {CODE:#x} {code.hex()}',
             f'memory {BASE:#x} {memory.hex()}', f'region {STACK:#x} 0x1000']
    peer_rip = None
    work.mkdir(parents=True, exist_ok=True)
    if case in HOLDER_CASES:
        lines.append(f'body {TARGET:#x} {target_code(OLD).hex()}')
    if case in PEER_CASES:
        helper = f'mov r14, {PEER_MARKER:#x}\ncli\nhlt\nhelper_after:\nmov r15, 0xbad\nnop\n'
        if case in ('code-page', 'drain-expiry'):
            # Execute TARGET, report, spin (running, so its post must drain), run it again.
            slow = 'mov edx, 0x601\nin al, dx\n' if case == 'drain-expiry' else ''
            helper = (f'p1:\ncmp dword ptr [{GO1:#x}], 1\njne p1\nmov rax, {TARGET:#x}\ncall rax\n'
                      f'mov dword ptr [{RESULT1:#x}], eax\nmov dword ptr [{ACK1:#x}], 1\n{slow}'
                      f'p2:\ncmp dword ptr [{GO2:#x}], 1\njne p2\nmov rax, {TARGET:#x}\ncall rax\n'
                      f'mov dword ptr [{RESULT2:#x}], eax\nmov dword ptr [{ACK2:#x}], 1\n') + helper
        peer_code, peer_labels = ref.assemble(helper, labels=True)
        peer_rip = PEER_CODE + peer_labels['helper_after']
        lines += [f'body {PEER_CODE:#x} {peer_code.hex()}', f'region {STACK + 0x1000:#x} 0x1000']
        (work / 'peer.asm').write_text('.intel_syntax noprefix\n' + helper)
    lines += ['cpu', f'rip {CODE:#x}', 'gpr ' + ' '.join(hex(v) for v in regs), 'cpl 0', 'rflags 0x2', 'if 0']
    if peer_rip is not None:
        peer_regs = [0] * 16; peer_regs[4], peer_regs[15] = STACK + 0x1ff0, PEER_R15
        lines += ['cpu', f'rip {PEER_CODE:#x}', 'gpr ' + ' '.join(hex(v) for v in peer_regs), 'cpl 0', 'rflags 0x2', 'if 0']
    (work / 'program.asm').write_text('.intel_syntax noprefix\n' + asm + '\n')
    (work / 'program.txt').write_text('\n'.join(lines) + '\n')
    (work / 'disk.raw').write_bytes(disk)
    (work / 'expected-disk.raw').write_bytes(expected_disk)
    (work / 'expected-memory.bin').write_bytes(expected)
    meta = {'case': case, 'n': 2 if peer_rip is not None else 1, 'peer_rip': peer_rip, 'mode': MODES.get(case, case if case in ('read-error', 'write-error') else 'batch-error' if case in BATCH_ERROR_CASES else 'normal'),
            'power': power, 'sync_error': case in ('power-sync-error', 'flush-error-power'), 'expected_rip': CODE + (labels['power_instruction'] if case in ('power-rep', 'power-rep-halt') else labels['power_after']) if power else CODE + len(code),
            'disk_before_sha256': hashlib.sha256(disk).hexdigest(),
            'disk_after_sha256': hashlib.sha256(expected_disk).hexdigest(),
            'memory_after_sha256': hashlib.sha256(expected).hexdigest(),
            # Concurrent flushes finish in any order: their used elements are a permutation.
            'unordered_used': [0x2004, 64] if case == 'fullqueue' else [0x2004, 4] if case in BATCH_ERROR_CASES else None}
    (work / 'oracle.json').write_text(json.dumps(meta, indent=2) + '\n')
    return meta


def ordered(events, sequence):
    cursor = 0
    for event in events:
        if cursor < len(sequence) and event == sequence[cursor]: cursor += 1
    return cursor == len(sequence)


def canonical(meta, memory):
    """The RAM image with an unordered used-element run sorted, so any completion order compares equal."""
    if not meta.get('unordered_used'): return memory
    offset, count = meta['unordered_used']
    elements = sorted(memory[offset + 8 * i:offset + 8 * i + 8] for i in range(count))
    return memory[:offset] + b''.join(elements) + memory[offset + 8 * count:]


def verify(meta, report, state, io, stderr, returncode, timed_out, disk, expected_disk, expected_memory, post_memory, counts=None):
    errors, case, n = [], meta['case'], meta['n']
    require = tkr.Results(errors=errors).need
    expected_memory = canonical(meta, expected_memory)
    def same(data): return canonical(meta, bytes.fromhex(data)) == expected_memory
    require(not timed_out, 'VM timeout')
    require(returncode != 0 if meta['sync_error'] else returncode == 0, 'unexpected process status')
    require(f'teardown: vcpus {n} joined {n} destroyed {n} vm_destroy 0 children none' in stderr.splitlines(), 'unclean teardown')
    require(disk == expected_disk, 'disk differs from exact expected contents')
    require(len(post_memory) == n and all(len(memory) == 1
            and ref.num(memory[0]['addr']) == BASE
            and same(memory[0]['data']) for memory in post_memory),
            'post-VM RAM differs from complete expected image')
    events = io['events']
    require(io['entered'] == (case != 'fullqueue'), 'unexpected positioned-I/O entry state')
    require(not any(e in events for e in ('barrier-timeout', 'trace-overflow')), 'invalid test schedule')
    require(len(state) == n, 'wrong state count')
    cpu = state[0]
    require(ref.num(cpu['rip']) == meta['expected_rip'], 'architectural RIP mismatch')
    require(ref.num(cpu['gpr'][15]) == 0, 'guest assertion or forbidden post-power instruction ran')
    if case in ('power-rep', 'power-rep-halt'):
        require(ref.num(cpu['gpr'][1]) == 1 and ref.num(cpu['gpr'][6]) == BASE + 0xf002, 'REP progress mismatch')
    if not meta['sync_error']:
        require(len(report['cpus']) == n, 'wrong CPU count')
        cpu = report['cpus'][0]
        require(cpu['stop'] == ('poweroff' if meta['power'] else 'reached'), 'wrong terminal stop')
        require(ref.num(cpu['rip']) == meta['expected_rip'], 'report/state RIP mismatch')
        for v, item in enumerate(report['cpus']):
            memories = item['memory']
            require(len(memories) == 1 and ref.num(memories[0]['addr']) == BASE and same(memories[0]['data']), f'CPU {v} RAM differs from complete expected image')
        if meta['peer_rip'] is not None:
            peer = report['cpus'][1]
            # Power drain releases the disk's busy guard after its final sync; the driver's halted rule may then end the
            # sleeping peer (nothing can wake it) before the power stop cancels it. Either ending is correct.
            ended = peer['stop'] == 'cancelled' or peer['stop'] == 'resident' and peer['reason'].startswith('halted ')
            require(ended and peer['stats']['halts'] > 0, 'peer did not halt then end')
            for record in (state[1], peer):
                require(ref.num(record['rip']) == meta['peer_rip'], 'peer advanced beyond HLT')
                require(ref.num(record['gpr'][14]) == PEER_MARKER and ref.num(record['gpr'][15]) == PEER_R15, 'peer marker/progress mismatch')
        require(report['io_disk'] == io, 'stderr/stdout trace mismatch')
    else:
        require('disk shutdown full-sync:' in stderr, 'wrong contained shutdown error')
        require(not report, 'failed full-sync reported normal power success')
    c = counts or {}
    if case.startswith('publish-'):
        kind = case.split('-')[1]
        boundary = {'reset': 'reset-deferred', 'disable': 'disable-deferred', 'power': 'power-poll'}[kind]
        hold = c.get('hold') or {}
        require(hold.get('reached') is True and hold.get('released') is True and hold.get('hits') == 1 and hold.get('timeout') == 0,
                'publication hook not reached, released or clean')
        read = [f'read:{512 * TARGET_SECTOR}:512', 'read-result:Ok(512)']
        after = ['sync-enter', 'sync-ok'] if kind == 'power' else ['read:512:512', 'read-result:Ok(512)', 'commit']
        require(ordered(events, ['backend-held', 'publish-armed', 'backend-released'] + read + [boundary, 'commit'] + after),
                'held publication did not wait for the lifecycle access then publish')
        require(events.count('commit') == (1 if kind == 'power' else 2) and io['calls'] == (1 if kind == 'power' else 2),
                'held completion lost, duplicated or recovery missing')
        require(c.get('windowless_posted', 0) >= 1 and c.get('drain_waits', 0) >= 1 and c.get('drain_expiries') == 0
                and c.get('windows') == 0, 'held completion did not post and drain its holder windowlessly')
        if report.get('cpus'): require(report['cpus'][0]['stats']['invalidations'] >= 1, 'the holder took no invalidation')
    elif case in ('reset', 'disable'):
        boundary = 'reset-deferred' if case == 'reset' else 'disable-deferred'
        require(ordered(events, ['backend-held', boundary, 'backend-released', 'read:0:512', 'read-result:Ok(512)', 'read:512:512', 'read-result:Ok(512)', 'commit']), 'reset/disable schedule mismatch')
        require(events.count('commit') == 1 and io['calls'] == 2, 'canceled queue published or recovery missing')
    elif case == 'flush-error-power':
        require(io['calls'] == 1 and events.count('sync-enter') == 1 and events.count('commit') == 2, 'final sync reached the host or a completion lost')
        require(ordered(events, ['write:4096:512', 'write-result:Ok(512)', 'commit', 'sync-enter', 'sync-error', 'commit']), 'flush failure order mismatch')
        require('lane-joined' not in events and 'an earlier host sync of this disk failed' in stderr, 'S5 succeeded or failed for another reason')
    elif case == 'sync-error-writethrough':
        require(events == ['write:4096:512', 'write-result:Ok(512)', 'sync-enter', 'sync-error', 'commit', 'write:4096:512', 'write-result:Ok(512)',
                           'commit', 'read:4096:512', 'read-result:Ok(512)', 'commit'] and io['calls'] == 3,
                'write-through sync failure not sticky, or order mismatch')
    elif meta['power']:
        end = 'sync-error' if meta['sync_error'] else 'sync-ok'
        sequence = ['backend-held', 'power-poll', 'backend-released', 'write:4096:512', 'write-result:Ok(512)', 'commit', 'sync-enter', end]
        if case == 'power-rep-halt': sequence.insert(2, 'peer-halted')
        if not meta['sync_error']: sequence += ['lane-joined']
        require(ordered(events, sequence), 'power drain order mismatch')
        require(io['calls'] == 1 and events.count('commit') == 1, 'power request duplicated or lost')
        require(('lane-joined' not in events) if meta['sync_error'] else True, 'failed sync acknowledged quiescence')
    elif case in ('read-error', 'write-error'):
        verb, offset = ('read', 0) if case == 'read-error' else ('write', 4096)
        recovery = 512 if case == 'read-error' else 4096
        require(ordered(events, [f'{verb}:{offset}:512', f'{verb}-result:Ok(256)', f'{verb}:{offset + 256}:256', 'injected-eio', 'commit', f'read:{recovery}:512', 'read-result:Ok(512)', 'commit']), 'partial-I/O recovery order mismatch')
        require(io['calls'] == 3 and events.count('injected-eio') == 1, 'wrong partial I/O attempt count')
        require(events.count('commit') == (3 if case == 'write-error' else 2), 'wrong completion count')
        if case == 'write-error': require(ordered(events, ['sync-enter', 'sync-ok', 'commit']), 'partial write not flushed')
    elif case in BATCH_ERROR_CASES:
        verb = 'write' if case == 'batch-write-error' else 'read'
        require(io['calls'] == 6 and events.count('injected-eio') == 1 and events.count('commit') == 6, 'wrong call, failure or completion count')
        require(ordered(events, [f'{verb}:1024:1024', f'{verb}-result:Ok(256)', f'{verb}:1280:768', 'injected-eio']), 'split request not short then failed')
        require(all(e in events for e in ('read:0:512', 'read-result:Ok(512)', 'write:4096:512', 'write-result:Ok(512)', 'read:5120:512')),
                'a batch neighbour did not run')
        require(ordered(events, ['injected-eio', 'sync-enter', 'sync-ok', 'read:1024:1024', 'read-result:Ok(1024)', 'commit']), 'flush or re-read after the failure missing')
    elif case == 'flush-error':
        require(io['calls'] == 2 and events.count('commit') == 4, 'wrong call or completion count')
        require(events == ['write:4096:512', 'write-result:Ok(512)', 'commit', 'sync-enter', 'sync-error', 'commit', 'commit',
                           'read:4096:512', 'read-result:Ok(512)', 'commit'], 'flush failure not sticky, or order mismatch')
    elif case == 'out-of-order':
        require(io['calls'] == 2 and events.count('commit') == 2 and events.count('backend-held') == 1, 'wrong call or completion count')
        require(ordered(events, ['read:512:512', 'read-result:Ok(512)', 'commit', 'backend-released', 'read:0:512', 'read-result:Ok(512)', 'commit']),
                'held read did not complete after the later one')
    elif case == 'cancel-batch':
        require(io['calls'] == 5 and events.count('commit') == 1 and events.count('read-result:Ok(512)') == 5, 'canceled batch published or recovery missing')
        held = events.index('batch-held') if 'batch-held' in events else -1
        require(all(f'read:{512 * i}:512' in events[:held] for i in range(4)) and events[:held].count('read-result:Ok(512)') == 4,
                'batch held before its four reads finished')
        require(ordered(events, ['batch-held', 'reset-deferred', 'batch-released', 'read:2048:512', 'read-result:Ok(512)', 'commit']), 'canceled batch order mismatch')
    elif case == 'reset-mixed':
        require(io['calls'] == 7 and events.count('commit') == 3 and events.count('read:0:512') == 5, 'wrong call or completion count')
        require(events.count('backend-held') == 5 and events.count('read-result:Ok(512)') == 7, 'held sector-0 reads missing')
        require(ordered(events, ['commit', 'commit', 'reset-deferred', 'backend-released', 'read:2048:512', 'read-result:Ok(512)', 'commit']),
                'mixed reset order mismatch')
        # The reset retired only after every old request: all six old reads returned before the fresh one.
        fresh = events.index('read:2048:512') if 'read:2048:512' in events else 0
        require(events[:fresh].count('read-result:Ok(512)') == 6, 'reset retired before every old request')
    elif case in TABLE_CASES:
        require(io['calls'] == 1 and events == [f'read:{512 * TABLE_SECTOR}:512', 'read-result:Ok(512)', 'commit'], 'table read not completed exactly once')
        require(c.get('windows') == 0, 'write to a walked table page paused the vCPUs')
        if case == 'inactive-root':
            # The slot was kept while inactive, and its changed leaf entries (level 1) refused it: neither dropped before nor reused.
            require(report['cpus'][0]['stats']['k1']['pcid']['root_cache']['l1'] >= 1, 'the return did not find the kept slot changed')
    elif case in ('code-page', 'drain-expiry'):
        require(io['calls'] == 1 and events == [f'read:{512 * TARGET_SECTOR}:512', 'read-result:Ok(512)', 'commit'], 'code-page read not completed exactly once')
        # The completion went windowless, posted the page's holders and waited for their drains.
        require(c.get('windowless_posted', 0) >= 1 and c.get('drain_waits', 0) >= 1, 'no windowless post and drain wait')
        if case == 'code-page':
            require(c.get('drain_expiries') == 0 and c.get('windows') == 0, 'completion fell back to a window')
        else:
            # The peer sat in a 300 ms host exit: the drain deadline expired and a window published.
            require(c.get('drain_expiries', 0) >= 1 and c.get('windows', 0) >= 1, 'drain deadline did not expire into a window')
        if not meta['sync_error'] and len(report.get('cpus', [])) == 2:
            require(all(cpu['stats']['invalidations'] >= 1 for cpu in report['cpus']), 'a holder took no invalidation')
    elif case == 'malformed-later':
        require(io['calls'] == 1 and events.count('commit') == 1, 'malformed captured successor reached backend or publication')
        require(ordered(events, ['read:0:512', 'read-result:Ok(512)', 'commit']), 'valid captured prefix did not complete')
    elif case == 'malformed':
        require(io['calls'] == 1 and events.count('commit') == 1, 'malformed chain reached backend or publication')
        require(ordered(events, ['read:512:512', 'read-result:Ok(512)', 'commit']), 'malformed reset recovery missing')
    else:
        require(io['calls'] == 0 and events.count('commit') == 64 and events.count('sync-ok') == 64, 'full descriptor queue did not drain exactly once')
    return errors


def final_records(stderr):
    result = []
    for prefix in ('io-state: ', 'io-disk: ', 'io-memory: ', 'io-counts: '):
        records = [json.loads(line[len(prefix):]) for line in stderr.splitlines() if line.startswith(prefix)]
        if len(records) != 1:
            raise ValueError('missing or duplicate final state/trace/memory')
        result.append(records[0])
    return result


def run_case(args, case):
    work = args.out / case
    meta = fixture(case, work)
    command = [str(args.host), '--config', str(args.launch), str(args.runtime), 'run-program', str(args.fexc), str(work / 'program.txt'), str(work),
               '--code-shape',
               '--io-disk', str(work / 'disk.raw'), '--io-script', meta['mode']]
    (work / 'command.json').write_text(json.dumps(command, indent=2) + '\n')
    started, timed_out = time.monotonic(), False
    with (work / 'stdout.log').open('wb') as stdout, (work / 'stderr.log').open('wb') as stderr:
        process = subprocess.Popen(command, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr, start_new_session=True)
        try: process.wait(timeout=120)
        except subprocess.TimeoutExpired: timed_out = True; stop_group(process)
        except BaseException: stop_group(process); raise
    stderr = (work / 'stderr.log').read_text(errors='replace')
    result = {'case': case, 'returncode': process.returncode, 'timeout': timed_out, 'seconds': time.monotonic() - started}
    try:
        stdout = (work / 'stdout.log').read_text()
        report = json.loads(stdout) if stdout.strip() else {}
        state, trace, memory, counts = final_records(stderr)
        holds = [json.loads(line[len('io-hold: '):]) for line in stderr.splitlines() if line.startswith('io-hold: ')]
        if case.startswith('publish-'): counts['hold'] = holds[0] if len(holds) == 1 else None
        result['io_disk'], result['io_counts'] = trace, counts
        result['errors'] = verify(meta, report, state, trace, stderr, process.returncode, timed_out,
                                  (work / 'disk.raw').read_bytes(), (work / 'expected-disk.raw').read_bytes(),
                                  (work / 'expected-memory.bin').read_bytes(), memory, counts)
    except (ValueError, KeyError, TypeError, IndexError) as error: result['errors'] = [f'invalid report: {error}']
    result['pass'] = not result['errors']
    (work / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
    print(f"{case}: {'PASS' if result['pass'] else 'FAIL'} ({result['seconds']:.2f}s) {result['errors']}", flush=True)
    return result


def self_check():
    # Assemble all real guests; the oracle controls are filled from explicit successful traces.
    traces = {
        'reset': ['backend-held', 'reset-deferred', 'backend-released', 'read:0:512', 'read-result:Ok(512)', 'read:512:512', 'read-result:Ok(512)', 'commit'],
        'disable': ['backend-held', 'disable-deferred', 'backend-released', 'read:0:512', 'read-result:Ok(512)', 'read:512:512', 'read-result:Ok(512)', 'commit'],
        'read-error': ['read:0:512', 'read-result:Ok(256)', 'read:256:256', 'injected-eio', 'commit', 'read:512:512', 'read-result:Ok(512)', 'commit'],
        'write-error': ['write:4096:512', 'write-result:Ok(256)', 'write:4352:256', 'injected-eio', 'commit', 'read:4096:512', 'read-result:Ok(512)', 'commit', 'sync-enter', 'sync-ok', 'commit'],
        'malformed': ['read:512:512', 'read-result:Ok(512)', 'commit'],
        'flush-error-power': ['write:4096:512', 'write-result:Ok(512)', 'commit', 'sync-enter', 'sync-error', 'commit', 'power-poll'],
        'sync-error-writethrough': ['write:4096:512', 'write-result:Ok(512)', 'sync-enter', 'sync-error', 'commit', 'write:4096:512', 'write-result:Ok(512)',
                                    'commit', 'read:4096:512', 'read-result:Ok(512)', 'commit'],
        'flush-error': ['write:4096:512', 'write-result:Ok(512)', 'commit', 'sync-enter', 'sync-error', 'commit', 'commit',
                        'read:4096:512', 'read-result:Ok(512)', 'commit'],
        'malformed-later': ['read:0:512', 'read-result:Ok(512)', 'commit'],
        'fullqueue': ['sync-enter', 'sync-ok', 'commit'] * 64,
        'out-of-order': ['backend-held', 'read:512:512', 'read-result:Ok(512)', 'commit', 'backend-released', 'read:0:512', 'read-result:Ok(512)', 'commit'],
        'cancel-batch': [e for i in range(4) for e in (f'read:{512 * i}:512', 'read-result:Ok(512)')]
        + ['batch-held', 'reset-deferred', 'batch-released', 'read:2048:512', 'read-result:Ok(512)', 'commit'],
        'code-page': [f'read:{512 * TARGET_SECTOR}:512', 'read-result:Ok(512)', 'commit'],
        'drain-expiry': [f'read:{512 * TARGET_SECTOR}:512', 'read-result:Ok(512)', 'commit'],
        **{case: [f'read:{512 * TABLE_SECTOR}:512', 'read-result:Ok(512)', 'commit'] for case in TABLE_CASES},
        **{f'publish-{kind}': ['backend-held', 'publish-armed', 'backend-released', f'read:{512 * TARGET_SECTOR}:512', 'read-result:Ok(512)', boundary, 'commit']
           + (['sync-enter', 'sync-ok', 'lane-joined'] if kind == 'power' else ['read:512:512', 'read-result:Ok(512)', 'commit'])
           for kind, boundary in (('reset', 'reset-deferred'), ('disable', 'disable-deferred'), ('power', 'power-poll'))},
        **{case: ['read:0:512', f'{verb}:1024:1024', 'write:4096:512', 'read:5120:512', 'read-result:Ok(512)', f'{verb}-result:Ok(256)',
                  f'{verb}:1280:768', 'injected-eio', 'write-result:Ok(512)', 'read-result:Ok(512)', 'commit', 'commit', 'commit', 'commit',
                  'sync-enter', 'sync-ok', 'commit', 'read:1024:1024', 'read-result:Ok(1024)', 'commit']
           for case, verb in (('batch-read-error', 'read'), ('batch-write-error', 'write'))},
        'reset-mixed': ['read:512:512', 'read-result:Ok(512)', 'commit', 'commit'] + ['backend-held'] * 4 + ['reset-deferred']
        + ['backend-released', 'read:0:512', 'read-result:Ok(512)'] * 4 + ['backend-held', 'backend-released', 'read:0:512', 'read-result:Ok(512)']
        + ['read:2048:512', 'read-result:Ok(512)', 'commit'],
    }
    # Schedule corruptions each concurrent case must reject.
    def late_old_read(e):
        # One old read returns after the fresh read started: the reset did not wait for it.
        e = list(e); fresh = e.index('read:2048:512')
        e.pop(fresh - 1); e.insert(fresh, 'read-result:Ok(512)')
        return e
    corrupt = {
        'out-of-order': [lambda e: e[:3] + [e[4], e[3]] + e[5:]],  # released before the first commit
        'cancel-batch': [lambda e: e[:-1] + ['commit', 'commit']],
        # No injected failure, or no flush between the failure and the re-read.
        # The first sync succeeded, or the second FLUSH made a host call (the failure was not sticky).
        # The final sync reached the host and succeeded; the second write-through sync reached the host.
        'flush-error-power': [lambda e: e + ['sync-enter', 'sync-ok', 'lane-joined']],
        'sync-error-writethrough': [lambda e: e[:7] + ['sync-enter', 'sync-ok'] + e[7:]],
        'flush-error': [lambda e: [x.replace('sync-error', 'sync-ok') for x in e],
                        lambda e: e[:6] + ['sync-enter', 'sync-ok'] + e[6:]],
        **{case: [lambda e: [x for x in e if x != 'injected-eio'], lambda e: [x for x in e if not x.startswith('sync-')]] for case in BATCH_ERROR_CASES},
        'reset-mixed': [lambda e: e[:4] + e[5:], late_old_read],
        # Published before the lifecycle access deferred, or a second publication.
        **{f'publish-{kind}': [lambda e, b=boundary: [x for x in e if x != b] + [b], lambda e: e + ['commit']]
           for kind, boundary in (('reset', 'reset-deferred'), ('disable', 'disable-deferred'), ('power', 'power-poll'))},
    }
    controls = 0
    record_lines = ['io-state: []', 'io-disk: {}', 'io-memory: []', 'io-counts: {}']
    assert final_records('\n'.join(record_lines)) == [[], {}, [], {}]
    for i in range(4):
        for invalid in (record_lines[:i] + record_lines[i + 1:], record_lines + [record_lines[i]]):
            try: final_records('\n'.join(invalid))
            except ValueError: controls += 1
            else: raise AssertionError('accepted missing/duplicate final record')
    with tempfile.TemporaryDirectory() as tmp:
        for case in CASES:
            work = pathlib.Path(tmp) / case
            meta = fixture(case, work)
            events = traces.get(case, ['backend-held', 'power-poll', 'backend-released', 'write:4096:512', 'write-result:Ok(512)', 'commit', 'sync-enter'] + (['sync-error'] if meta['sync_error'] else ['sync-ok', 'lane-joined']))
            if case == 'power-rep-halt': events.insert(2, 'peer-halted')
            calls = {'fullqueue': 0, 'reset': 2, 'disable': 2, 'read-error': 3, 'write-error': 3, 'out-of-order': 2, 'cancel-batch': 5, 'reset-mixed': 7, 'batch-read-error': 6, 'batch-write-error': 6, 'flush-error': 2, 'sync-error-writethrough': 3,
                     'publish-reset': 2, 'publish-disable': 2}.get(case, 1)
            io = {'entered': case != 'fullqueue', 'calls': calls, 'events': events}
            gpr = [0] * 16
            if case in ('power-rep', 'power-rep-halt'): gpr[1], gpr[6] = 1, BASE + 0xf002
            state = [{'rip': hex(meta['expected_rip']), 'gpr': gpr}]
            memory = (work / 'expected-memory.bin').read_bytes()
            disk = (work / 'expected-disk.raw').read_bytes()
            cpu = {**state[0], 'stop': 'poweroff' if meta['power'] else 'reached', 'memory': [{'addr': hex(BASE), 'data': memory.hex()}]}
            if case in HOLDER_CASES: cpu['stats'] = {'invalidations': 1}
            if case == 'inactive-root': cpu['stats'] = {'k1': {'pcid': {'root_cache': {'l1': 1}}}}
            cpus = [copy.deepcopy(cpu)]
            if meta['peer_rip'] is not None:
                peer_gpr = [0] * 16; peer_gpr[14], peer_gpr[15] = PEER_MARKER, PEER_R15
                state.append({'rip': hex(meta['peer_rip']), 'gpr': peer_gpr})
                cpus.append({**copy.deepcopy(state[1]), 'stop': 'cancelled', 'stats': {'halts': 1, 'invalidations': 1}, 'memory': copy.deepcopy(cpu['memory'])})
            report = {} if meta['sync_error'] else {'cpus': cpus, 'io_disk': io}
            n = meta['n']
            stderr = f'teardown: vcpus {n} joined {n} destroyed {n} vm_destroy 0 children none\n' + (
                ('disk shutdown full-sync: an earlier host sync of this disk failed\n' if case == 'flush-error-power' else 'disk shutdown full-sync: injected\n')
                if meta['sync_error'] else '')
            counts = {'windows': 0, 'windowless_posted': 1, 'drain_waits': 1, 'drain_expiries': 0}
            if case == 'drain-expiry': counts.update(windows=1, drain_expiries=1)
            if case.startswith('publish-'): counts['hold'] = {'reached': True, 'released': True, 'hits': 1, 'timeout': 0}
            args = [meta, report, state, io, stderr, 1 if meta['sync_error'] else 0, False, disk, disk, memory, [copy.deepcopy(cpu['memory']) for _ in range(n)], counts]
            assert not verify(*args), (case, verify(*args))
            # New edge cases: each judged counter, hook record or result word must matter.
            bad_counts = {'table-page': (('windows', 1),), 'inactive-root': (('windows', 1),),
                          'drain-expiry': (('drain_expiries', 0), ('windows', 0), ('windowless_posted', 0)),
                          'publish-reset': (('drain_waits', 0), ('drain_expiries', 1), ('hold', None), ('hold', {'reached': True, 'released': False, 'hits': 1, 'timeout': 0}),
                                            ('hold', {'reached': True, 'released': True, 'hits': 1, 'timeout': 1}))}
            bad_counts['publish-disable'] = bad_counts['publish-power'] = bad_counts['publish-reset']
            for key, value in bad_counts.get(case, ()):
                bad = copy.deepcopy(args); bad[11][key] = value
                assert verify(*bad), (case, key); controls += 1
            if case == 'inactive-root':
                bad = copy.deepcopy(args); bad[1]['cpus'][0]['stats']['k1']['pcid']['root_cache']['l1'] = 0
                assert verify(*bad), case; controls += 1
            if case in (*TABLE_CASES, 'drain-expiry') or case.startswith('publish-'):
                # A stale translation (old frame's marker) or stale code result in RAM must fail;
                # publish cases: an old ring left unpublished (used index 0) must fail.
                image = bytearray(memory)
                if case in TABLE_CASES: struct.pack_into('<I', image, RESULT2 - BASE, MARK_X)
                elif case == 'drain-expiry': struct.pack_into('<I', image, RESULT2 - BASE, OLD)
                else: struct.pack_into('<H', image, 0x2002, 0)
                bad = copy.deepcopy(args); bad[10][0][0]['data'] = image.hex()
                assert verify(*bad), case; controls += 1
            if case in HOLDER_CASES and case != 'code-page':
                bad = copy.deepcopy(args); bad[1]['cpus'][-1]['stats']['invalidations'] = 0
                assert verify(*bad), case; controls += 1
            if case == 'code-page':
                # No post or drain wait, a fallback window, a holder without invalidation, or the
                # peer having run the stale code must each fail.
                for key, value in (('windowless_posted', 0), ('drain_waits', 0), ('drain_expiries', 1), ('windows', 1)):
                    bad = copy.deepcopy(args); bad[11][key] = value
                    assert verify(*bad), key; controls += 1
                for v in (0, 1):
                    bad = copy.deepcopy(args); bad[1]['cpus'][v]['stats']['invalidations'] = 0
                    assert verify(*bad); controls += 1
                image = bytearray(memory); struct.pack_into('<I', image, RESULT2 - BASE, OLD)
                for target in (lambda b: b[10][1][0], lambda b: b[1]['cpus'][1]['memory'][0]):
                    bad = copy.deepcopy(args); target(bad)['data'] = image.hex()
                    assert verify(*bad); controls += 1
            if case in ('flush-error-power', 'sync-error-writethrough'):
                # A failed request reported OK, or (power) S5 failing for another reason, must fail.
                image = bytearray(memory); image[0x5003 if case == 'flush-error-power' else 0x5000] = 0
                bad = copy.deepcopy(args); bad[10][0][0]['data'] = image.hex()
                assert verify(*bad), case; controls += 1
                if case == 'flush-error-power':
                    bad = copy.deepcopy(args); bad[4] = bad[4].replace('an earlier host sync of this disk failed', 'injected')
                    assert verify(*bad); controls += 1
            if case == 'flush-error':
                # Either FLUSH reported OK (the second: a non-sticky failure) must fail.
                for status in (0x5003, 0x5005):
                    image = bytearray(memory); image[status] = 0
                    bad = copy.deepcopy(args); bad[10][0][0]['data'] = image.hex()
                    assert verify(*bad); controls += 1
            if case in BATCH_ERROR_CASES:
                # The batch's used elements may come in any order; the failed request's short prefix
                # published as data, or its status reported OK, must fail.
                image = bytearray(memory)
                image[0x2004:0x200c], image[0x2014:0x201c] = memory[0x2014:0x201c], memory[0x2004:0x200c]
                good = copy.deepcopy(args); good[10][0][0]['data'] = image.hex(); good[1]['cpus'][0]['memory'][0]['data'] = image.hex()
                assert not verify(*good), verify(*good)
                for offset, data in ((0x6800, (work / 'disk.raw').read_bytes()[1024:1280]), (0x5004, b'\0')):
                    if case == 'batch-write-error' and offset == 0x6800: continue
                    image = bytearray(memory); image[offset:offset + len(data)] = data
                    bad = copy.deepcopy(args); bad[10][0][0]['data'] = image.hex()
                    assert verify(*bad), (case, offset); controls += 1
                # A disk without the neighbouring write, or (OUT) without the failed write's landed prefix.
                original = (work / 'disk.raw').read_bytes()
                for bad_disk in (disk[:4096] + original[4096:4608] + disk[4608:], disk[:1024] + original[1024:1280] + disk[1280:]):
                    if bad_disk == disk: continue
                    bad = copy.deepcopy(args); bad[7] = bad_disk
                    assert verify(*bad), case; controls += 1
            if case == 'fullqueue':
                # Any completion order passes; a duplicated element (one flush lost) does not.
                image = bytearray(memory)
                image[0x2004:0x200c], image[0x200c:0x2014] = memory[0x200c:0x2014], memory[0x2004:0x200c]
                good = copy.deepcopy(args); good[10][0][0]['data'] = image.hex(); good[1]['cpus'][0]['memory'][0]['data'] = image.hex()
                assert not verify(*good), verify(*good)
                image[0x2004:0x200c] = image[0x200c:0x2014]
                bad = copy.deepcopy(args); bad[10][0][0]['data'] = image.hex()
                assert verify(*bad); controls += 1
            for mutate in corrupt.get(case, []):
                bad = copy.deepcopy(args); bad[3]['events'] = mutate(bad[3]['events'])
                if not meta['sync_error']: bad[1]['io_disk'] = bad[3]
                assert verify(*bad), case; controls += 1
            for index, mutate in ((2, lambda v: [dict(v[0], rip='0')] + v[1:]),
                                  (3, lambda v: dict(v, events=v['events'] + ['barrier-timeout'])),
                                  (3, lambda v: dict(v, events=v['events'] + ['trace-overflow'])),
                                  (4, lambda v: ''), (6, lambda v: True),
                                  (7, lambda v: bytes([v[0] ^ 1]) + v[1:])):
                bad = copy.deepcopy(args); bad[index] = mutate(bad[index])
                assert verify(*bad), (case, index); controls += 1
            bad = copy.deepcopy(args)
            bad[10][0][0]['data'] = ('00' if memory[0] else 'ff') + memory.hex()[2:]
            assert verify(*bad); controls += 1
            if not meta['sync_error']:
                bad = copy.deepcopy(args); bad[1]['cpus'][0]['memory'][0]['data'] = ('00' if memory[0] else 'ff') + memory.hex()[2:]
                assert verify(*bad); controls += 1
            if meta['peer_rip'] is not None:
                for index in (1, 2, 10):
                    for field in (('rip', 'r14', 'r15') if index in (1, 2) else ('memory',)):
                        bad = copy.deepcopy(args)
                        if index == 10: bad[10][1][0]['data'] = 'ff' + memory.hex()[2:]
                        else:
                            peer = bad[index]['cpus'][1] if index == 1 else bad[index][1]
                            if field == 'rip': peer['rip'] = '0'
                            else: peer['gpr'][int(field[1:])] = 0
                        assert verify(*bad); controls += 1
                for mutate in ('stop', 'reason', 'halts', 'trace', 'memory'):
                    bad = copy.deepcopy(args)
                    if mutate == 'stop': bad[1]['cpus'][1]['stop'] = 'reached'
                    elif mutate == 'halts': bad[1]['cpus'][1]['stats']['halts'] = 0
                    elif mutate == 'reason': bad[1]['cpus'][1].update(stop='resident', reason='exception status=1 detail=0')
                    elif mutate == 'memory': bad[1]['cpus'][1]['memory'][0]['data'] = 'ff' + memory.hex()[2:]
                    elif case == 'power-rep-halt': bad[3]['events'].remove('peer-halted')
                    else: continue
                    assert verify(*bad); controls += 1
    print(f'PASS: assembled {len(CASES)} guests; {controls} negative oracle controls')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='action', required=True)
    sub.add_parser('self-check')
    prepare = sub.add_parser('prepare'); prepare.add_argument('--out', required=True, type=pathlib.Path)
    run = sub.add_parser('run')
    for key in ('host', 'launch', 'runtime', 'fexc', 'out'): run.add_argument('--' + key, type=pathlib.Path, required=True)
    run.add_argument('--lock', type=pathlib.Path, default=VM_LOCK)
    run.add_argument('--no-lock', action='store_true', help='the caller holds the VM lock (tools/natemu-test)')
    run.add_argument('--cases', nargs='+', choices=CASES, default=list(CASES))
    args = parser.parse_args()
    if args.action == 'self-check': self_check(); return 0
    args.out = args.out.resolve(); args.out.mkdir(parents=True, exist_ok=True)
    if args.action == 'prepare':
        for case in CASES: fixture(case, args.out / case)
        return 0
    if len(set(args.cases)) != len(args.cases): parser.error('duplicate cases are not allowed')
    for key in ('host', 'runtime', 'fexc'): setattr(args, key, getattr(args, key).resolve(strict=True))
    sources = [p for p in (ROOT / 'crates').rglob('*') if p.is_file()]
    sources += [ROOT / p for p in ('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'tests/io/run_virtio_lifecycle.py', 'tests/io/run_io_windows.py', 'tools/reference/ref.py', 'tools/reference/flags.py')]
    manifest = {'purpose': 'deterministic lifecycle integration, not performance evidence', 'source_root': str(ROOT),
                'source_sha256': {str(p.relative_to(ROOT)): digest(p) for p in sorted(sources)},
                'artifacts': {key: {'path': str(getattr(args, key)), 'sha256': digest(getattr(args, key))} for key in ('host', 'runtime', 'fexc')},
                'limits': {'vm_launches': len(args.cases), 'seconds_per_vm': 120, 'cpus_by_case': {case: 2 if case in PEER_CASES else 1 for case in args.cases}},
                'excluded': ['SMP reset and running power peers', 'real stalled OS syscall', 'performance', 'malicious concurrent descriptor mutation']}
    (args.out / 'manifest.json').write_text(json.dumps(manifest, indent=2) + '\n')
    results = []
    with args.lock.open('a') as lock:
        # Correctness-only cases share the VM lock (tools/vmlock.py); scheduling-sensitive ones (TIMED) take it alone.
        if not args.no_lock: fcntl.flock(lock, fcntl.LOCK_EX if set(args.cases) & set(TIMED) else fcntl.LOCK_SH)
        for case in args.cases:
            result = run_case(args, case); results.append(result)
            rows = [dict(r, name=r['case'], outcome='match' if r['pass'] else 'fail', diffs=r['errors']) for r in results]   # per-case rows for the framework
            tkr.from_entries(rows).write(args.out / 'results.json')
            if not result['pass']: break
    return 0 if len(results) == len(args.cases) and all(r['pass'] for r in results) else 1


if __name__ == '__main__':
    testenv.require_framework(__file__)
    raise SystemExit(main())
