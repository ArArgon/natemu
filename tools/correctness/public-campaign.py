#!/usr/bin/env python3
"""The public-test boots' result classification (`classify`, `SPLAT`), judged by tests/correctness/verdicts.py; `--selftest`
checks it. (The manifest runner that used to live here had no producer left and started natemu with flags; it is gone.)"""
import re
import sys


# What the kernel prints when something went wrong, whatever the test's exit status: an Oops (in a kthread too), a BUG,
# a warning, a panic, an RCU stall, a failed torture run, a stack trace.
SPLAT = re.compile(r'BUG:|kernel BUG at |Oops: |general protection fault|WARNING: CPU:|Kernel panic|detected stall'
                   r'|End of test: FAILURE|Call Trace:')


def classify(text, case, capped=False):
    begins = re.findall(r'^CT-BEGIN suite=public part=(\S+) cpus=(\d+) kernel=(\S+)\r?$', text, re.M)
    starts = re.findall(r'^PUB-START id=(\S+) cap=(\d+)\r?$', text, re.M)
    results = re.findall(r'^PUB-RESULT id=(\S+) rc=(\d+)\r?$', text, re.M)
    ends = re.findall(r'^CT-END suite=public part=(\S+) rc=(\d+) guest_s=(\S+)\r?$', text, re.M)
    if capped:
        return 'host-cap'
    if len(begins) != 1 or len(starts) != 1 or len(results) != 1 or len(ends) != 1:
        return 'incomplete'
    if starts[0][0] != case['id'] or results[0][0] != case['id']:
        return 'identity-error'
    rc = int(results[0][1])
    if rc != int(ends[0][1]) or ends[0][0] != str(case['index']) + '/1' or begins[0][0] != ends[0][0]:
        return 'identity-error'
    if rc == 124:
        return 'guest-cap'
    if rc == 137:
        return 'killed-or-cap'
    failures = [s for s in text.splitlines() if re.match(r'^\s*(?:\[[^\]]+\]\s*)?not ok\b', s)
                and not re.search(r'#\s*(SKIP|TODO)\b', s, re.I)]
    if failures or SPLAT.search(text):
        return 'failure'
    if case['family'] == 'ltp':
        if rc & 1:
            return 'failure'
        if rc & 2:
            return 'broken'
        if rc & 4:
            return 'warning'
        if rc == 32:
            return 'skip'
    elif rc == 4:
        return 'skip'
    if rc:
        return 'failure'
    return 'completed-needs-oracle-review'


def selftest():
    c = dict(id='sample', index=0, family='tap')
    good = 'CT-BEGIN suite=public part=0/1 cpus=1 kernel=test\nPUB-START id=sample cap=3\nPUB-RESULT id=sample rc=0\nCT-END suite=public part=0/1 rc=0 guest_s=1\n'
    assert classify(good, c) == 'completed-needs-oracle-review'
    assert classify(good, c, True) == 'host-cap'
    assert classify(good + good, c) == 'incomplete'
    assert classify(good.replace('id=sample', 'id=other'), c) == 'identity-error'
    assert classify(good.replace('rc=0', 'rc=4'), c) == 'skip'
    assert classify(good.replace('rc=0', 'rc=124'), c) == 'guest-cap'
    assert classify('not ok 1 - broken\n' + good, c) == 'failure'
    assert classify(good.split('CT-END')[0], c) == 'incomplete'
    assert classify(good.replace('rc=0', 'rc=2'), dict(c, family='ltp')) == 'broken'
    assert classify(good.replace('rc=0', 'rc=137'), c) == 'killed-or-cap'
    assert classify('not ok 1 # SKIP unavailable\n' + good, c) == 'completed-needs-oracle-review'
    for splat in ('[ 9.1] Oops: general protection fault, probably for non-canonical address',
                  '[ 9.1] kernel BUG at mm/vmalloc.c:3125!', '[ 9.1] rcu: INFO: rcu_preempt detected stalls on CPUs/tasks:',
                  '[ 9.1] rcu-torture:--- End of test: FAILURE: nreaders=1', '[ 9.1] Call Trace:'):
        assert classify(splat + '\n' + good, c) == 'failure', splat
    print('16 result-classification checks passed')


if __name__ == '__main__':
    if sys.argv[1:] != ['--selftest']: sys.exit('usage: public-campaign.py --selftest')
    selftest()
