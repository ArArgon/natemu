"""The virtio-blk lifecycle program: guest code, queues and requests over a reset, a disable or a power action, and reading
the driver's final records."""
import hashlib
import json
import struct
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import ref

BASE, CODE, STACK, MMIO = 0x400000, 0x100000, 0x300000, 0xf0000000
SIZE, DISK_SIZE = 0x20000, 2 * 1024 * 1024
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


def final_records(stderr):
    result = []
    for prefix in ('io-state: ', 'io-disk: ', 'io-memory: ', 'io-counts: '):
        records = [json.loads(line[len(prefix):]) for line in stderr.splitlines() if line.startswith(prefix)]
        if len(records) != 1:
            raise ValueError('missing or duplicate final state/trace/memory')
        result.append(records[0])
    return result
