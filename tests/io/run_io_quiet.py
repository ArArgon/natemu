#!/usr/bin/env python3
"""Forced N2 HLT quiescence across table/code writes and a later read-only grant.

self_check assembles and inspects fixtures; it never builds or launches a VM.
A run is one 120 s VM.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import testkit.results as tkr  # noqa: E402
import copy
import json
from pathlib import Path
import tempfile

from quiet_window_program import A, B, MARKER, fixture, word


def judge(report, config):
    errors = []
    need = tkr.Results(errors=errors).need
    cpus, io = report['cpus'], report['io_quiet']
    need(len(cpus) == 2, 'two participants')
    for v, cpu in enumerate(cpus):
        need(cpu['stop'] == 'reached' and int(cpu['rip'], 0) == config['ends'][v], f'CPU{v} clean end')
        registers = [int(n, 0) if isinstance(n, str) else n for n in cpu['gpr']]
        for r, value in ((14, A), (12, 1), (15, MARKER + v), (13, B), (11, 2), (10, 1)):
            need(registers[r] == value, f'CPU{v} r{r} expected {value:#x}, got {registers[r]:#x}')
        need(cpu['stats']['halts'] > 0 and cpu['stats']['interrupts'] > 0, f'CPU{v} HLT and IRQ delivery')
        need(cpu['frame_intact'] and not cpu['tampered'], f'CPU{v} frame/tamper')
    warm = bytearray(64)
    for v in range(2):
        word(warm, v * 32, A); word(warm, v * 32 + 8, 1); word(warm, v * 32 + 16, MARKER + v)
    need(io['warm'] == list(warm), 'both CPUs warmed old global mapping and compiled function')
    need(io['windows'] == 3 and io['cancel_prevented_grant'], 'three grants and pre-canceled zero-effect request')
    events = io['events']; need([e['stage'] for e in events] == ['quiet', 'warm-read', 'write', 'read-after-write', 'canceled', 'ended'], 'complete ordered host observations')
    states = [e['status'] for e in events]
    first = states[0]; base = first['request']; acks = first['acknowledged']
    need(len(acks) == 2 and all(a <= base for a in acks), 'initial ACK tuple')
    for i, s in enumerate(states):
        epoch = base + min(i, 3)
        need(s['request'] == s['request_after'] == s['released'] == s['released_after'] == epoch, f'stage{i} completed epoch')
        need(s['write_windows'] == first['write_windows'] + (i >= 2), f'stage{i}: exactly one write window, none from later read/cancel')
        need(s['quiescent'] == ([0, 0] if i == 5 else [1, 1]), f'stage{i} actual quiet flags')
        if i < 5: need(s['acknowledged'] == acks, f'stage{i} no synthesized or resident quiet ACK')
        else: need(s['acknowledged'] == [epoch, epoch], 'both resumed CPUs acknowledged final epoch')
    return errors


def self_check():
    with tempfile.TemporaryDirectory() as d:
        config = fixture(Path(d))
        warm = bytearray(64)
        for v in range(2): word(warm, v * 32, A); word(warm, v * 32 + 8, 1); word(warm, v * 32 + 16, MARKER + v)
        stages = ['quiet', 'warm-read', 'write', 'read-after-write', 'canceled', 'ended']
        events = [{'stage': stage, 'status': {'request': min(i, 3), 'request_after': min(i, 3), 'released': min(i, 3), 'released_after': min(i, 3),
                    'write_windows': 0 if i < 2 else 1, 'acknowledged': [3, 3] if i == 5 else [0, 0], 'quiescent': [0, 0] if i == 5 else [1, 1]}} for i, stage in enumerate(stages)]
        cpus = []
        for v in range(2):
            regs = [0] * 16
            for r, value in ((14, A), (12, 1), (15, MARKER + v), (13, B), (11, 2), (10, 1)): regs[r] = value
            cpus.append({'stop': 'reached', 'rip': hex(config['ends'][v]), 'gpr': regs, 'stats': {'halts': 1, 'interrupts': 1}, 'frame_intact': True, 'tampered': False})
        good = {'cpus': cpus, 'io_quiet': {'windows': 3, 'cancel_prevented_grant': True, 'warm': list(warm), 'events': events}}
        assert not judge(good, config), judge(good, config)
        bad = copy.deepcopy(good); bad['io_quiet']['events'][-1]['status']['acknowledged'] = [0, 0]; assert judge(bad, config)
        for field, value in [('acknowledged', [1, 0]), ('quiescent', [0, 1]), ('released_after', 0), ('write_windows', 3)]:
            bad = copy.deepcopy(good); bad['io_quiet']['events'][3]['status'][field] = value; assert judge(bad, config)
        for r, value in ((14, B), (12, 2), (13, A), (11, 1), (10, 0)):
            bad = copy.deepcopy(good); bad['cpus'][0]['gpr'][r] = value; assert judge(bad, config)
        bad = copy.deepcopy(good)
        for cpu in bad['cpus']: cpu['gpr'][13] = A
        failures = judge(bad, config)
        assert len(failures) == 2 and all('r13 expected' in e for e in failures), failures
    print('Fixture assembly and quiet/currency/code/IRQ oracle controls pass; no build/VM')


def judge_run(config, returncode, timeout, stderr, stdout):
    errors = []
    if timeout or returncode: errors.append('process/timeout failure')
    text = stderr
    if 'teardown: vcpus 2 joined 2 destroyed 2 vm_destroy 0 children none' not in text.splitlines(): errors.append('clean teardown absent')
    report = None
    try:
        report = json.loads(stdout); errors += judge(report, config)
    except (ValueError, KeyError, IndexError, TypeError) as e: errors.append('invalid report: ' + str(e))
    return errors
