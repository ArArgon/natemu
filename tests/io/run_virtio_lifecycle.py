#!/usr/bin/env python3
"""Deterministic block lifecycle checks through ordinary guest virtio MMIO.

Uses the testing driver's native-call schedule only; queue validation, copies,
reset, IRQ and power drain are production paths. Run from a retained source build.
N=1 cases, except power-rep-halt (a peer in HLT), code-page (a block read overwrites a page
both vCPUs executed, so the windowless copy must post both and wait for their drains before
publishing) and drain-expiry (N=2), no retries, at most 120 seconds per VM. Three cases force concurrent-request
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
import copy
import dataclasses
import json
import pathlib
import struct
import sys
import tempfile
from dataclasses import dataclass

from io_common import ROOT
sys.path.insert(0, str(ROOT / 'tools/reference'))
import ref
from testkit.driver import Check, Driver, Group, Run
from virtio_lifecycle_program import (BASE, BATCH_ERROR_CASES, HOLDER_CASES, MARK_X, OLD, PEER_MARKER, PEER_R15,
                                      RESULT2, TABLE_CASES, TABLE_SECTOR, TARGET_SECTOR, final_records, fixture, ordered)
CASES = ('reset', 'disable', 'power-scalar', 'power-rep', 'power-sync-error',
         'read-error', 'write-error', 'malformed', 'malformed-later', 'fullqueue', 'power-rep-halt',
         'out-of-order', 'cancel-batch', 'reset-mixed', 'code-page',
         'table-page', 'inactive-root', 'drain-expiry', 'publish-reset', 'publish-disable', 'publish-power',
         'batch-read-error', 'batch-write-error', 'flush-error', 'flush-error-power', 'sync-error-writethrough')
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


class VirtioLifecycle(Driver):
    """One check per name of `cases`: a guest program of its own, in a VM of its own."""
    @dataclass
    class Params:
        cases: list             # of CASES; the publish cases need build = "hooks"
        build: str = 'natemu'

    def groups(self, ctx, case):
        for name in case.params.cases:
            if name not in CASES: raise ValueError(f'no case {name}')
            yield Group(name)

    def run(self, ctx, case, group):
        work = ctx.out / 'fixture'
        meta = fixture(group.name, work)
        results = ctx.programs([Run('vm', (work / 'program.txt').read_text(), ('--code-shape', '--io-disk', str(work / 'disk.raw'), '--io-script', meta['mode']),
                                    build=case.params.build, deadline=120)])
        for c in self.judge(ctx, case, dataclasses.replace(group, data=meta), results): ctx.check(c)

    def judge(self, ctx, case, group, results):
        r, meta, work, timed_out = results['vm'], group.data, ctx.out / 'fixture', results['vm'].status == 'timeout'
        case, returncode, stdout, stderr = group.name, r.status, r.stdout, r.stderr
        try:
            report = json.loads(stdout) if stdout.strip() else {}
            state, trace, memory, counts = final_records(stderr)
            holds = [json.loads(line[len('io-hold: '):]) for line in stderr.splitlines() if line.startswith('io-hold: ')]
            if case.startswith('publish-'): counts['hold'] = holds[0] if len(holds) == 1 else None
            errors = verify(meta, report, state, trace, stderr, returncode, timed_out,
                            (work / 'disk.raw').read_bytes(), (work / 'expected-disk.raw').read_bytes(),
                            (work / 'expected-memory.bin').read_bytes(), memory, counts)
        except (ValueError, KeyError, TypeError, IndexError) as error: errors = [f'invalid report: {error}']
        yield Check(case, 'fail' if errors else 'match', errors, note='timeout' if timed_out else '')
