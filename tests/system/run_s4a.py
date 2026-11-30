#!/usr/bin/env python3
"""S4a shared-store placement (owner-only), ChunkTable oracle, D14 reclamation, forward progress, and R4 DMA tests.

    tests/system/run_s4a.py --fexc FEXC --out DIR [--only block-at-oracle,owner-only,flush-store,zero-store-dma]

- `block-at-oracle`: independent `block_at` oracle across store and zero-store K1 stops (`NATEMU_CHECK_BLOCK_AT=1`).
- `owner-only`: 2-4 vCPUs executing shared guest code (each vCPU places its own copy, `foreign_entries == 0`), plus owner
  execution and peer skip on a `BLOCK_READY | BLOCK_UNSHAREABLE` record.
- `flush-store`: 2-4 vCPU store reclamation across code/record/`l2_limit` exhaustion with running peers, HLT/cold AP/INIT
  re-park across epochs, held host reply (`active-peers`), non-idempotent `TestDevice` read + MMIO `PENDING` eviction
  (`deferred-device`), held `mmio::page` reply (`page-catchup` & `mmio-ones-page-race`), `u64::MAX -> 1` epoch rollover,
  `STOP_TEST_FLUSH` handoff, `store_test` across last-region reclamation (`store_foreign == 0`), windowless DMA near-wrap
  (`GEN_ROLLED`), linker `PAGES`-only race, both requester-loses-space schedules (one reclamation per instruction: the requester completes with
  the peer refilling the store, `store_full_retries >= 1`; and `store_full_fallbacks >= 1` + `step_here`), repeated epoch loss during pooled validation
  (`store-lost-epoch`: `store_lost_fallbacks >= 1`, the guest keeps advancing), and oversized `fits_empty_store == false -> BAD_REPLY`.
- `zero-store-dma`: `(NATEMU_STORE_OFF=1, link_form_plain=0/2)` guest write + DMA invalidation/unlink (`LOCAL` + `CHECKED`,
  including targets evicted from L1).

Writes DIR/s4a.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, os, subprocess, types

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import apic, events, programs as P, ref, run_slice1_vm as vm, run_slice3_vm as s3, smp  # noqa: E402

CODE, GPA = 0x100000, 0xfeb0_0000
SYNC_BASE = 0x3d0000
JUMPS = b'\x74\x00' * 81_920 + bytes.fromhex('49ffc7c3')  # > 512 KiB generated code, ends `inc r15; ret`
CHAIN_A = 0x180000
CHAIN_B = 0x1c0000


def _hooks(a):
    if not hasattr(a, 'hooks_host'):
        sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
        from run_k1 import hooks_build
        ns = types.SimpleNamespace(hooks_host=None, hooks_runtime=None)
        a.hooks_host, a.hooks_runtime = hooks_build(ns)
    return a.hooks_host, a.hooks_runtime


def _clean_env(**updates):
    env = dict(os.environ)
    for k in (
        'NATEMU_STOP_TEST', 'NATEMU_PIC_TEST', 'NATEMU_STORE_TEST', 'NATEMU_STORE_TEST_WATCH',
        'NATEMU_STORE_OFF', 'NATEMU_STORE_CODE_LIMIT', 'NATEMU_STORE_RECORD_LIMIT',
        'NATEMU_STORE_L2_LIMIT', 'NATEMU_STORE_L2_WINDOW', 'NATEMU_STORE_REGION_CAP',
        'NATEMU_CHECK_BLOCK_AT', 'NATEMU_LINK_FORM', 'NATEMU_GUARDS', 'NATEMU_PIC',
        'NATEMU_LOW_CR3', 'NATEMU_MISS_FAST',
    ):
        env.pop(k, None)
    env.update(updates)
    return env


def _parse_kv_json(stderr, prefix):
    for line in reversed(stderr.splitlines()):
        if line.startswith(prefix):
            return json.loads(line[len(prefix):])
    return None


def _regs(**kv):
    order = ['rax', 'rcx', 'rdx', 'rbx', 'rsp', 'rbp', 'rsi', 'rdi'] + [f'r{i}' for i in range(8, 16)]
    return 'gpr ' + ' '.join(hex(kv.get(r, 0)) for r in order)


def _mem_map(cpu):
    return {smp.num(m['addr']): bytes.fromhex(m['data']) for m in cpu.get('memory', [])}


def _run_raw(host, runtime, fexc, text, work, extra=(), env=None, timeout=180):
    return s3.driver(host, runtime, fexc, text, work, list(extra), timeout=timeout, env=env)


def _run_checked(host, runtime, fexc, text, work, ends, extra=(), env=None, timeout=180):
    rc, out, err = _run_raw(host, runtime, fexc, text, work, extra=extra, env=env, timeout=timeout)
    if rc or not out:
        return None, err, [f'driver exit {rc}: {err[-400:]}']
    cpus = out.get('cpus') or [out]
    problems = []
    for v, c in enumerate(cpus):
        if ends[v] is not None and (c['stop'] != 'reached' or smp.num(c['rip']) != ends[v]):
            problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {ends[v]:#x})")
        problems += [f'cpu{v}: {p}' for p in s3.per_vcpu_checks(c)]
    return out, err, problems


def _run_subtool(cmd, env, log_path):
    res = subprocess.run(cmd, env=env, stdout=open(log_path, 'w'), stderr=subprocess.STDOUT, text=True)
    return res.returncode


def case_block_at_oracle(a, _host, _runtime):
    """Independent `block_at` oracle across store & zero-store K1 stops (`NATEMU_CHECK_BLOCK_AT=1`)."""
    failures, rows = [], []
    out_dir = a.out / 'block-at-oracle'
    out_dir.mkdir(parents=True, exist_ok=True)
    progs = 'probe-copy,pic-two,cr3-link,local-write,kill-out,regions'
    runs = [
        ('k1-store-oracle',
         [sys.executable, str(ROOT / 'tests/system/run_k1.py'), '--fexc', a.fexc, '--out', str(out_dir / 'k1-store'),
          '--cpus', '1', '2', '--programs', progs, '--check-block-at', '--timeout', '300'],
         _clean_env(NATEMU_CHECK_BLOCK_AT='1', NATEMU_K1_SUBRUN='1'),
         out_dir / 'k1-store' / 'k1.json'),
        ('stop-store-oracle',
         [sys.executable, str(ROOT / 'tests/system/run_stop.py'), '--fexc', a.fexc, '--out', str(out_dir / 'stop-store'),
          '--cpus', '2', '--modes', 'tail'],
         _clean_env(NATEMU_CHECK_BLOCK_AT='1'),
         out_dir / 'stop-store' / 'results.json'),
        ('stop-zero-store-oracle',
         [sys.executable, str(ROOT / 'tests/system/run_k1.py'), '--fexc', a.fexc, '--out', str(out_dir / 'k1-zero-stop'),
          '--cpus', '1', '--programs', 'probe-copy,pic-two,cr3-link,local-write,kill-out',
          '--check-block-at', '--store-off', '--timeout', '300'],
         _clean_env(NATEMU_CHECK_BLOCK_AT='1', NATEMU_STORE_OFF='1', NATEMU_STOP_TEST='tail', NATEMU_K1_SUBRUN='1'),
         out_dir / 'k1-zero-stop' / 'k1.json'),
    ]
    for label, cmd, env, json_path in runs:
        log = out_dir / f'{label}.log'
        rc = _run_subtool(cmd, env, log)
        probs = []
        if rc != 0:
            tail = log.read_text()[-400:] if log.exists() else ''
            probs.append(f'{label}: exit {rc}: {tail}')
        if not json_path.exists():
            probs.append(f'{label}: missing {json_path}')
        else:
            data = json.loads(json_path.read_text())
            if 'report' in data:
                rep = data['report']
                if not rep:
                    probs.append(f'{label}: empty report')
                for r in rep:
                    if r.get('problems'):
                        probs.append(f"{label}/{r['name']}: {r['problems'][:2]}")
                    for st in r.get('stats') or []:
                        k1 = (st or {}).get('k1', {})
                        if k1.get('block_at_oracle_checks', 0) < 1 or k1.get('block_at_oracle_mismatches', 0) != 0:
                            probs.append(f"{label}/{r['name']}: oracle={k1.get('block_at_oracle_checks')}/{k1.get('block_at_oracle_mismatches')}")
            elif 'results' in data:
                for r in data['results']:
                    if r.get('outcome') != 'match':
                        probs.append(f"{label}/{r['name']}: {r.get('diffs')}")
        rows.append({'name': label, 'ok': not probs, 'problems': probs})
        failures += probs
        print(f"block-at-oracle/{label}: {'ok' if not probs else probs}", flush=True)
    return rows, failures


def case_owner_only(a, host, runtime):
    """Owner-only execution + `BLOCK_READY | BLOCK_UNSHAREABLE`: every vCPU places its own copy of the shared functions
    (their RIPs in each vCPU's `block_rips`), the results are right and `foreign_entries == 0`. A peer's copy is no longer
    read on a lookup (S4a perf plan (2): owner-salted L2 keys), so `peer_blocks_skipped` is not required. No private code
    is placed in store mode (S4a perf plan (1): `used[0] == peak[0]`, the head's end)."""
    failures, rows = [], []
    out_dir = a.out / 'owner-only'
    fn1, fn2 = 0x120000, 0x120400
    fn1_bytes = ref.assemble('add r8, 3\nret')
    fn2_bytes = ref.assemble('add r9, 5\nret')

    for n in (2, 4):
        sig0, done_cnt = SYNC_BASE, SYNC_BASE + 8
        c0 = ref.assemble(
            f'xor r8d, r8d\nxor r9d, r9d\n'
            f'mov eax, {fn1:#x}\ncall rax\nmov eax, {fn2:#x}\ncall rax\n'
            f'mov qword ptr [{sig0:#x}], 1\n'
            f'1: pause\ncmp qword ptr [{done_cnt:#x}], {n - 1}\njne 1b\n'
            f'mov eax, {fn1:#x}\ncall rax\nmov eax, {fn2:#x}\ncall rax\n'
        )
        peer = ref.assemble(
            f'1: pause\ncmp qword ptr [{sig0:#x}], 1\njne 1b\n'
            f'xor r8d, r8d\nxor r9d, r9d\nmov ecx, 4\n'
            f'2: mov eax, {fn1:#x}\ncall rax\nmov eax, {fn2:#x}\ncall rax\n'
            f'dec ecx\njnz 2b\n'
            f'mov eax, 1\nlock xadd qword ptr [{done_cnt:#x}], rax\n'
        )
        bodies = [f'body {CODE:#x} {c0.hex()}', f'body {CODE + 0x2000:#x} {peer.hex()}',
                  f'body {fn1:#x} {fn1_bytes.hex()}', f'body {fn2:#x} {fn2_bytes.hex()}']
        cpus_txt = [f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}']
        ends = [CODE + len(c0)]
        for v in range(1, n):
            cpus_txt.append(f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800 - 0x400 * v)}')
            ends.append(CODE + 0x2000 + len(peer))
        text = f'identity\nregion {SYNC_BASE:#x} 0x4000\n' + '\n'.join(bodies + cpus_txt) + '\n'
        out, _err, probs = _run_checked(host, runtime, a.fexc, text, out_dir / f'n{n}', ends,
                                        env=_clean_env())
        if not probs and out:
            for v, c in enumerate(out['cpus']):
                k1 = c['stats']['k1']
                if k1['store'][0] < 1:
                    probs.append(f'cpu{v} store_regions={k1["store"][0]}')
                if k1.get('foreign_entries', 0) != 0:
                    probs.append(f'cpu{v} foreign_entries={k1["foreign_entries"]}')
                placed = {smp.num(x) for x in c.get('block_rips', [])}
                if not {fn1, fn2} <= placed:
                    probs.append(f'cpu{v} placed {sorted(hex(r) for r in placed)}, want its own {fn1:#x} and {fn2:#x}')
                if k1['used'][0] != k1['peak'][0]:
                    probs.append(f'cpu{v} private code used/peak={k1["used"][0]}/{k1["peak"][0]}: placed outside the store')
            g0 = [smp.num(x) for x in out['cpus'][0]['gpr']]
            if (g0[8], g0[9]) != (6, 10):
                probs.append(f'cpu0 gpr8/9={(g0[8], g0[9])}, want (6, 10)')
            for v in range(1, n):
                gv = [smp.num(x) for x in out['cpus'][v]['gpr']]
                if (gv[8], gv[9]) != (12, 20):
                    probs.append(f'cpu{v} gpr8/9={(gv[8], gv[9])}, want (12, 20)')
        rows.append({'name': f'owner-only-n{n}', 'ok': not probs, 'problems': probs})
        failures += [f'owner-only-n{n}: {p}' for p in probs]
        print(f"owner-only/n{n}: {'ok' if not probs else probs}", flush=True)

    # Sub-case B: owner execution + peer skip on a `BLOCK_READY | BLOCK_UNSHAREABLE` record (CPL 3, shared CR3).
    pml4, pdpt, pd, pt0, pt1, pdpth, pdh, pth = (0x500000 + 0x1000 * k for k in range(8))
    nonleaf = P.P | P.RW | P.US | P.A
    ix = lambda va, k: (va >> (12 + 9 * k)) & 511
    frame = 0x240000
    va_t, va_alias, va_col1, va_col2 = 0x80_0000_0000, 0x80_0001_0000, 0x80_0000_8000, 0x80_0001_8000
    # Relocatable block containing an out-of-page RIP-relative LEA (refusal::MOVE / RANGE) so `pic::share` marks `BLOCK_UNSHAREABLE`.
    t_code = ref.assemble('lea rax, [rip + 0x2000]\nadd r8, 1\njmp r13')
    col_code = ref.assemble('inc r9\njmp r13')
    sig_u, ack_u = SYNC_BASE, SYNC_BASE + 8
    c0_u, l0 = ref.assemble(
        f'mov eax, {pml4:#x}\nmov cr3, rax\n'
        f'sw0: nop\n'
        f'xor r8d, r8d\nxor r9d, r9d\n'
        f'lea r13, [rip + r0]\nmov rax, {va_t:#x}\njmp rax\nr0:\n'
        f'lea r13, [rip + r1]\nmov rax, {va_alias:#x}\njmp rax\nr1:\n'
        f'lea r13, [rip + r2]\nmov rax, {va_col1:#x}\njmp rax\nr2:\n'
        f'lea r13, [rip + r3]\nmov rax, {va_col2:#x}\njmp rax\nr3:\n'
        f'lea r13, [rip + r4]\nmov rax, {va_t:#x}\njmp rax\nr4:\n'
        f'mov qword ptr [{sig_u:#x}], 1\n'
        f'1: pause\ncmp qword ptr [{ack_u:#x}], 1\njne 1b\n',
        labels=True,
    )
    c1_u, l1 = ref.assemble(
        f'mov eax, {pml4:#x}\nmov cr3, rax\n'
        f'sw1: nop\n'
        f'1: pause\ncmp qword ptr [{sig_u:#x}], 1\njne 1b\n'
        f'xor r8d, r8d\n'
        f'lea r13, [rip + p0]\nmov rax, {va_t:#x}\njmp rax\np0:\n'
        f'mov qword ptr [{ack_u:#x}], 1\n',
        labels=True,
    )
    tables = {
        pml4: {0: pdpt | nonleaf, ix(va_t, 3): pdpth | nonleaf},
        pdpt: {0: pd | nonleaf},
        pd: {0: pt0 | nonleaf, 1: pt1 | nonleaf},
        pt0: {ix(a0, 0): a0 | P.LEAF for a0 in (CODE, CODE + 0x2000)},
        pt1: {ix(a0, 0): a0 | P.LEAF for a0 in range(SYNC_BASE, SYNC_BASE + 0x4000, 0x1000)},
        pdpth: {ix(va_t, 2): pdh | nonleaf},
        pdh: {ix(va_t, 1): pth | nonleaf},
        pth: {
            ix(va_t, 0): frame | P.LEAF,
            ix(va_alias, 0): frame | P.LEAF,
            ix(va_col1, 0): (frame + 0x1000) | P.LEAF,
            ix(va_col2, 0): (frame + 0x2000) | P.LEAF,
        },
    }
    mem_items = [
        f'memory {tbl:#x} {b"".join(entries.get(i, 0).to_bytes(8, "little") for i in range(512)).hex()}'
        for tbl, entries in tables.items()
    ]
    text_u = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'body {CODE:#x} {c0_u.hex()}\nbody {CODE + 0x2000:#x} {c1_u.hex()}\n'
        f'body {frame:#x} {t_code.hex()}\nbody {frame + 0x1000:#x} {col_code.hex()}\nbody {frame + 0x2000:#x} {col_code.hex()}\n'
        + '\n'.join(mem_items) + '\n'
        + f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 2\nif 0\nswitch {CODE + l0["sw0"]:#x} 3\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        + f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 2\nif 0\nswitch {CODE + 0x2000 + l1["sw1"]:#x} 3\n{_regs(rsp=SYNC_BASE + 0x3000)}\n'
    )
    out, _err, probs = _run_checked(host, runtime, a.fexc, text_u, out_dir / 'unshareable',
                                    [CODE + len(c0_u), CODE + 0x2000 + len(c1_u)], env=_clean_env())
    if not probs and out:
        k0 = out['cpus'][0]['stats']['k1']
        k1 = out['cpus'][1]['stats']['k1']
        g0 = [smp.num(x) for x in out['cpus'][0]['gpr']]
        g1 = [smp.num(x) for x in out['cpus'][1]['gpr']]
        if k0.get('unshareable_blocks', 0) < 1:
            probs.append(f'cpu0 unshareable_blocks={k0.get("unshareable_blocks", 0)}, want >= 1')
        if out['cpus'][0]['stats'].get('l2_hits', 0) < 1 or out['cpus'][0]['stats']['host_requests'] != out['cpus'][0]['stats']['distinct']:
            probs.append(
                f"cpu0 recompile check: l2_hits={out['cpus'][0]['stats'].get('l2_hits')} "
                f"host_requests={out['cpus'][0]['stats']['host_requests']} distinct={out['cpus'][0]['stats']['distinct']}"
            )
        if sum(k0['pic'][4:8]) + k0['pic'][19] < 1:  # refusal::ONE_WORD..PLACE or UNPROVED -> mark_unshareable
            probs.append(f'cpu0 expected pic refusal/UNPROVED >= 1, got {k0["pic"][4:8]} / {k0["pic"][19]}')
        for v in (0, 1):
            placed = {smp.num(x) for x in out['cpus'][v].get('block_rips', [])}
            if va_t not in placed:
                probs.append(f'cpu{v} placed {sorted(hex(r) for r in placed)}, want its own {va_t:#x}')
        if k0.get('foreign_entries', 0) != 0 or k1.get('foreign_entries', 0) != 0:
            probs.append(f'foreign_entries={(k0.get("foreign_entries"), k1.get("foreign_entries"))}')
        if (g0[8], g0[9], g1[8]) != (3, 2, 1):
            probs.append(f'counters={(g0[8], g0[9], g1[8])}, want (3, 2, 1)')
    rows.append({'name': 'owner-only-unshareable', 'ok': not probs, 'problems': probs})
    failures += [f'owner-only-unshareable: {p}' for p in probs]
    print(f"owner-only/unshareable: {'ok' if not probs else probs}", flush=True)
    return rows, failures


def _active_peer_program(n, sig_done=SYNC_BASE):
    c0 = ref.assemble(
        f'xor r15d, r15d\n'
        f'mov eax, {CHAIN_A:#x}\ncall rax\n'
        f'mov eax, {CHAIN_B:#x}\ncall rax\n'
        f'mov qword ptr [{sig_done:#x}], 1\n'
    )
    peer = ref.assemble(
        f'xor r8d, r8d\n'
        f'1: inc r8\npause\ncmp qword ptr [{sig_done:#x}], 1\njne 1b\n'
    )
    lines = [
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n',
        f'body {CODE:#x} {c0.hex()}\n',
        f'body {CODE + 0x2000:#x} {peer.hex()}\n',
        f'body {CHAIN_A:#x} {JUMPS.hex()}\n',
        f'body {CHAIN_B:#x} {JUMPS.hex()}\n',
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n',
    ]
    ends = [CODE + len(c0)]
    for v in range(1, n):
        lines.append(f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800 - 0x400 * v)}\n')
        ends.append(CODE + 0x2000 + len(peer))
    return ''.join(lines), ends


def case_flush_store(a, host, runtime):
    """Comprehensive D14 reclamation, parked/held peers, rollover, STOP_TEST_FLUSH, store_test, DMA near-wrap, races, and forward-progress."""
    failures, rows = [], []
    out_dir = a.out / 'flush-store'
    hooks_host, hooks_runtime = _hooks(a)

    def record(name, probs):
        rows.append({'name': name, 'ok': not probs, 'problems': probs})
        failures.extend(f'{name}: {p}' for p in probs)
        print(f"flush-store/{name}: {'ok' if not probs else probs}", flush=True)

    # 1a. Code-limit exhaustion with running peers (2 & 4 vCPUs).
    for n in (2, 4):
        text, ends = _active_peer_program(n)
        out, _err, probs = _run_checked(
            host, runtime, a.fexc, text, out_dir / f'code-exhaust-n{n}', ends,
            extra=['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000'],
            env=_clean_env(NATEMU_STORE_CODE_LIMIT='262144'), timeout=240,
        )
        if not probs and out:
            k0 = out['cpus'][0]['stats']['k1']
            total_barriers = sum(c['stats']['k1']['barrier_requests'] for c in out['cpus'])
            if total_barriers < 2:
                probs.append(f"total barrier_requests={total_barriers}, want >= 2")
            for v in range(n):
                kv = out['cpus'][v]['stats']['k1']
                if kv.get('foreign_entries', 0) != 0:
                    probs.append(f'cpu{v} foreign_entries={kv["foreign_entries"]}')
                if v >= 1 and kv['barrier_joins'] < 2:
                    probs.append(f'cpu{v} barrier_joins={kv["barrier_joins"]}, want >= 2')
            if smp.num(out['cpus'][0]['gpr'][15]) != 2:
                probs.append(f"cpu0 r15={out['cpus'][0]['gpr'][15]}, want 2")
        record(f'code-exhaust-n{n}', probs)

    # 1b. Record-limit exhaustion (`NATEMU_STORE_RECORD_LIMIT=262144`) with running peer.
    # 1,600 distinct tiny blocks (8 bytes each, spaced 16 bytes) -> ~300 KiB records while code < 262 KiB.
    rec_base, rec_count, sig_rec = 0x200000, 1600, SYNC_BASE
    rec_chain = bytearray()
    for i in range(rec_count - 1):
        # `inc r15` (3B) + `jmp rel32` (+11 to next 16-byte block) -> 8B; pad 8B NOPs.
        rec_chain += b'\x49\xff\xc7\xe9\x08\x00\x00\x00' + b'\x90' * 8
    rec_chain += b'\x49\xff\xc7\xc3' + b'\x90' * 12
    c0_rec = ref.assemble(
        f'xor r15d, r15d\nmov eax, {rec_base:#x}\ncall rax\n'
        f'mov eax, {rec_base + 16 * 1200:#x}\ncall rax\n'
        f'mov qword ptr [{sig_rec:#x}], 1\n'
    )
    c1_rec = ref.assemble(f'xor r8d, r8d\n1: inc r8\npause\ncmp qword ptr [{sig_rec:#x}], 1\njne 1b\n')
    rec_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'body {CODE:#x} {c0_rec.hex()}\nbody {CODE + 0x2000:#x} {c1_rec.hex()}\nbody {rec_base:#x} {rec_chain.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000)}\n'
    )
    out, _err, probs = _run_checked(
        host, runtime, a.fexc, rec_text, out_dir / 'record-exhaust-n2',
        [CODE + len(c0_rec), CODE + 0x2000 + len(c1_rec)],
        extra=['--compile-deadline-ms', '30000'],
        env=_clean_env(NATEMU_STORE_RECORD_LIMIT='262144'), timeout=240,
    )
    if not probs and out:
        k0, k1 = out['cpus'][0]['stats']['k1'], out['cpus'][1]['stats']['k1']
        if k0['barrier_requests'] < 1 or k1['barrier_joins'] < 1:
            probs.append(f"barrier req={k0['barrier_requests']} join={k1['barrier_joins']}")
        if smp.num(out['cpus'][0]['gpr'][15]) != rec_count + 400:
            probs.append(f"r15={out['cpus'][0]['gpr'][15]}, want {rec_count + 400}")
    record('record-exhaust-n2', probs)

    # 1c. `l2_limit` exhaustion (`NATEMU_STORE_L2_LIMIT=32`) with running peer.
    l2_base, l2_count, sig_l2 = 0x160000, 96, SYNC_BASE
    l2_body = (b'\x49\xff\xc7\xc3' + b'\x90' * 12) * l2_count
    c0_l2 = ref.assemble(
        f'xor r15d, r15d\nmov rbx, {l2_base:#x}\nmov ecx, {l2_count}\n'
        f'1: mov rax, rbx\ncall rax\nadd rbx, 16\ndec ecx\njnz 1b\n'
        f'mov qword ptr [{sig_l2:#x}], 1\n'
    )
    c1_l2 = ref.assemble(f'xor r8d, r8d\n1: inc r8\npause\ncmp qword ptr [{sig_l2:#x}], 1\njne 1b\n')
    l2_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'body {CODE:#x} {c0_l2.hex()}\nbody {CODE + 0x2000:#x} {c1_l2.hex()}\nbody {l2_base:#x} {l2_body.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000)}\n'
    )
    out, _err, probs = _run_checked(
        host, runtime, a.fexc, l2_text, out_dir / 'l2-limit-exhaust-n2',
        [CODE + len(c0_l2), CODE + 0x2000 + len(c1_l2)],
        extra=['--compile-deadline-ms', '30000'],
        env=_clean_env(NATEMU_STORE_L2_LIMIT='32'), timeout=240,
    )
    if not probs and out:
        k0, k1 = out['cpus'][0]['stats']['k1'], out['cpus'][1]['stats']['k1']
        if k0['barrier_requests'] < 2 or k1['barrier_joins'] < 2:
            probs.append(f"barrier req={k0['barrier_requests']} join={k1['barrier_joins']}, want >= 2")
        if smp.num(out['cpus'][0]['gpr'][15]) != l2_count:
            probs.append(f"r15={out['cpus'][0]['gpr'][15]}, want {l2_count}")
    record('l2-limit-exhaust-n2', probs)

    # 2a. HLT peers across multiple store epochs (4 vCPUs).
    hlt_ready = SYNC_BASE
    hlt_bsp = f"""    xor r15d, r15d
w1: pause
    cmp qword [{hlt_ready + 8:#x}], 1
    jne w1
w2: pause
    cmp qword [{hlt_ready + 16:#x}], 1
    jne w2
w3: pause
    cmp qword [{hlt_ready + 24:#x}], 1
    jne w3
    mov eax, {CHAIN_A:#x}
    call rax
    mov eax, {CHAIN_B:#x}
    call rax
{apic.send('x2', 0x50, 1)}
{apic.send('x2', 0x50, 2)}
{apic.send('x2', 0x50, 3)}"""
    hlt_aps = [
        f"""    mov qword [{hlt_ready + 8 * v:#x}], 1
    sti
    hlt
    cli
    mov qword [{hlt_ready + 64 + 8 * v:#x}], 1"""
        for v in (1, 2, 3)
    ]
    hlt_prog, _ = apic.build('s4a-hlt-epochs', 'x2', [hlt_bsp, *hlt_aps], [0x50])
    hlt_prog['bodies'] += [{'addr': hex(CHAIN_A), 'code': JUMPS.hex()}, {'addr': hex(CHAIN_B), 'code': JUMPS.hex()}]
    hlt_text = events.description(hlt_prog, [[], [], [], []])
    hlt_ends = [s3.body_end(hlt_prog, apic.CODE(i)) for i in range(4)]
    out, _err, probs = _run_checked(
        host, runtime, a.fexc, hlt_text, out_dir / 'hlt-epochs-n4', hlt_ends,
        extra=['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='262144'), timeout=240,
    )
    if not probs and out:
        if out['cpus'][0]['stats']['k1']['barrier_requests'] < 2:
            probs.append(f"barrier_requests={out['cpus'][0]['stats']['k1']['barrier_requests']}, want >= 2")
        mm = _mem_map(out['cpus'][0])
        for v in (1, 2, 3):
            woke = int.from_bytes(mm.get(SYNC_BASE, b'\0' * 128)[64 + 8 * v:72 + 8 * v], 'little')
            if woke != 1:
                probs.append(f'cpu{v} woke={woke}, want 1')
    record('hlt-epochs-n4', probs)

    # 2b. Cold AP (wait-for-sipi) across store epochs, then woken by SIPI.
    sipi_flag = 0x5000
    cold_bsp = ref.assemble(
        f'mov ecx, 0x1b\nrdmsr\nor eax, 0xc00\nwrmsr\n'
        f'mov ecx, 0x80f\nmov eax, 0x1ff\nxor edx, edx\nwrmsr\n'
        f'xor r15d, r15d\nmov eax, {CHAIN_A:#x}\ncall rax\nmov eax, {CHAIN_B:#x}\ncall rax\n'
        f'mov ecx, 0x830\nmov edx, 1\nmov eax, 0x4640\nwrmsr\n'
        f'1: pause\ncmp byte ptr [{sipi_flag:#x}], 1\njne 1b\n'
    )
    cold_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'memory 0x40000 c606005001faf4\nmemory {sipi_flag:#x} 0000000000000000\n'
        f'body {CODE:#x} {cold_bsp.hex()}\nbody {CHAIN_A:#x} {JUMPS.hex()}\nbody {CHAIN_B:#x} {JUMPS.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nwait-for-sipi\n'
    )
    out, _err, probs = _run_checked(
        host, runtime, a.fexc, cold_text, out_dir / 'cold-ap-epochs',
        [CODE + len(cold_bsp), None],
        extra=['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='262144'), timeout=240,
    )
    if not probs and out:
        if out['cpus'][0]['stats']['k1']['barrier_requests'] < 2:
            probs.append(f"barrier_requests={out['cpus'][0]['stats']['k1']['barrier_requests']}, want >= 2")
        c1 = out['cpus'][1]
        if c1['stop'] != 'resident' or not c1['reason'].startswith('halted'):
            probs.append(f"cpu1 stopped {c1['stop']} {c1['reason']}, want halted after SIPI")
    record('cold-ap-epochs', probs)

    # 2c. INIT re-park across store epochs (`init-repark`).
    ir_boot, ir_sig, ir_go = SYNC_BASE + 0x300, SYNC_BASE + 0x308, SYNC_BASE + 0x310
    ir_bsp = f"""irb1: pause
    cmp qword [{ir_boot:#x}], 1
    jne irb1
{apic.send('x2', 0x4500, 1)}
    mov qword [{ir_sig:#x}], 1
irb2: pause
    cmp qword [{ir_go:#x}], 1
    jne irb2
    mov eax, {CHAIN_A:#x}
    call rax
    mov eax, {CHAIN_B:#x}
    call rax
    mov qword [{ir_go:#x}], 2
irb3: pause
    cmp qword [{ir_go:#x}], 3
    jne irb3
{apic.send('x2', 0x4640, 1)}
irb4: pause
    cmp byte [{sipi_flag:#x}], 1
    jne irb4"""
    ir_ap = f'    mov qword [{ir_boot:#x}], 1\nira1: pause\n    jmp ira1'
    ir_prog, _ = apic.build('s4a-init-repark', 'x2', [ir_bsp, ir_ap], [])
    ir_prog['bodies'] += [{'addr': hex(CHAIN_A), 'code': JUMPS.hex()}, {'addr': hex(CHAIN_B), 'code': JUMPS.hex()}]
    ir_text = (f'memory 0x40000 c606005001faf4\nmemory {sipi_flag:#x} 0000000000000000\n'
               + events.description(ir_prog, [[], []]))
    out, err, probs = _run_checked(
        host, runtime, a.fexc, ir_text, out_dir / 'init-repark',
        [s3.body_end(ir_prog, apic.CODE(0)), None],
        extra=['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
               '--s3b-test', f'init-repark,{ir_sig:x},{ir_go:x}'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='524288'), timeout=240,
    )
    if not probs and out:
        s3b = _parse_kv_json(err, 's3b: ')
        if not s3b or s3b.get('away_while_parked', 0) == 0:
            probs.append(f'bad init-repark s3b: {s3b}')
        if out['cpus'][1]['stop'] != 'resident' or not out['cpus'][1]['reason'].startswith('halted'):
            probs.append(f"cpu1 {out['cpus'][1]['stop']} {out['cpus'][1]['reason']}")
        if out['cpus'][1]['stats']['k1']['barrier_joins'] < 1:
            probs.append(f"cpu1 barrier_joins={out['cpus'][1]['stats']['k1']['barrier_joins']}")
    record('init-repark', probs)

    # 3. Held host reply (`active-peers`, 3 vCPUs, io-test-hooks).
    ap_sig1, ap_sig2, ap_go2, ap_phase, ap_done = (SYNC_BASE + 0x100 + 8 * i for i in range(5))
    t1, t2 = 0x220000, 0x221000
    ap_c0 = f"""    mov eax, {CHAIN_A:#x}
lp1: pause
    cmp qword [{ap_phase:#x}], 1
    jne lp1
    call rax
    mov eax, {CHAIN_B:#x}
lp2: pause
    cmp qword [{ap_phase:#x}], 2
    jne lp2
    call rax
lp3: pause
    cmp qword [{ap_done:#x}], 1
    jne lp3"""
    ap_c1 = f'    mov qword [{ap_sig1:#x}], 1\nla1: pause\n    cmp qword [{ap_done:#x}], 1\n    jne la1'
    ap_c2 = f"""    mov qword [{ap_sig2:#x}], 1
lh1: pause
    cmp qword [{ap_go2:#x}], 1
    jne lh1
    mov eax, {t1:#x}
    call rax
lh2: pause
    cmp qword [{ap_go2:#x}], 2
    jne lh2
    mov eax, {t2:#x}
    call rax"""
    ap_prog, _ = apic.build('s4a-active-peers', 'x2', [ap_c0, ap_c1, ap_c2], [])
    ap_prog['bodies'] += [{'addr': hex(CHAIN_A), 'code': JUMPS.hex()}, {'addr': hex(CHAIN_B), 'code': JUMPS.hex()},
                          {'addr': hex(t1), 'code': 'c3'}, {'addr': hex(t2), 'code': 'c3'}]
    out, err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, events.description(ap_prog, [[], [], []]), out_dir / 'active-peers',
        [s3.body_end(ap_prog, apic.CODE(i)) for i in range(3)],
        extra=['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
               '--s3b-test', f'active-peers,{ap_sig1:x},{ap_sig2:x},{ap_go2:x},{ap_phase:x},{ap_done:x}'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='1048576'), timeout=240,
    )
    if not probs and out:
        s3b = _parse_kv_json(err, 's3b: ')
        if not s3b or len(s3b.get('witnesses', [])) != 2 or not (s3b['witnesses'][0] < s3b['witnesses'][1]):
            probs.append(f'bad active-peers s3b: {s3b}')
        if out['cpus'][1]['stats']['k1']['barrier_joins'] < 2:
            probs.append(f"cpu1 barrier_joins={out['cpus'][1]['stats']['k1']['barrier_joins']}")
    record('active-peers', probs)

    # 4. Non-idempotent TestDevice read + MMIO PENDING eviction (`deferred-device`, reads == 1).
    d_sig, d_go, d_cmd, d_code = SYNC_BASE + 0x400, SYNC_BASE + 0x408, SYNC_BASE + 0x410, 0x120000
    dc0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{d_cmd:#x}], 1\njne 1b\n'
        f'mov eax, {CHAIN_A:#x}\ncall rax\nmov eax, {CHAIN_B:#x}\ncall rax\n'
        f'mov qword ptr [{d_cmd:#x}], 2\n'
        f'2: pause\ncmp qword ptr [{d_cmd:#x}], 3\njne 2b\n'
        f'mov dword ptr [{d_code + 1:#x}], 0x22222222\n'
        f'mov qword ptr [{d_cmd:#x}], 4\n'
    )
    dc1 = ref.assemble(
        f'mov eax, {d_code:#x}\ncall rax\nmov r12d, eax\n'
        f'mov qword ptr [{d_sig:#x}], 1\n'
        f'1: pause\ncmp qword ptr [{d_go:#x}], 1\njne 1b\n'
        f'mov eax, dword ptr [rbx]\nmov r13d, eax\n'
        f'mov eax, {d_code:#x}\ncall rax\nmov r14d, eax\n'
    )
    d_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\nregion {d_code:#x} 0x1000\n'
        f'memory {d_code:#x} b811111111c3\n'
        f'body {CODE:#x} {dc0.hex()}\nbody {CODE + 0x2000:#x} {dc1.hex()}\n'
        f'body {CHAIN_A:#x} {JUMPS.hex()}\nbody {CHAIN_B:#x} {JUMPS.hex()}\n'
        f'mmio {GPA:#x} {GPA:#x} unassigned\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000, rbx=GPA + 0xf00)}\n'
    )
    out, err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, d_text, out_dir / 'deferred-device',
        [CODE + len(dc0), CODE + 0x2000 + len(dc1)],
        extra=['--code-cache', str(2 << 20), '--device-at', hex(GPA),
               '--s3b-test', f'deferred-device,{d_sig:x},{d_go:x},{d_cmd:x},{d_code:x}'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='524288'), timeout=240,
    )
    if not probs and out:
        s3b = _parse_kv_json(err, 's3b: ')
        g1 = [smp.num(x) for x in out['cpus'][1]['gpr']]
        if not s3b or s3b.get('header_accesses_delta') != 0:
            probs.append(f'bad deferred-device s3b: {s3b}')
        elif out['devices'][0]['reads'][1] != 1:
            probs.append(f"cpu1 reads={out['devices'][0]['reads'][1]} != 1")
        elif (g1[12], g1[13], g1[14]) != (0x11111111, 0, 0x22222222):
            probs.append(f'cpu1 gpr={(hex(g1[12]), hex(g1[13]), hex(g1[14]))}')
        elif out['cpus'][1]['stats']['k1']['barrier_joins'] <= s3b['bjoins_before']:
            probs.append(f"barrier_joins={out['cpus'][1]['stats']['k1']['barrier_joins']} <= {s3b['bjoins_before']}")
    record('deferred-device', probs)

    # 5a. Held `ReplyKind::Page` across store barrier (`page-catchup`).
    pc_sig, pc_go = SYNC_BASE + 0x500, SYNC_BASE + 0x508
    pc_c0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{pc_go:#x}], 1\njne 1b\n'
        f'mov eax, {CHAIN_A:#x}\ncall rax\nmov eax, {CHAIN_B:#x}\ncall rax\n'
        f'mov qword ptr [{pc_go:#x}], 2\n'
    )
    pc_pre = ref.assemble(f'mov r14d, 0xdeadbeef\nmov qword ptr [{pc_sig:#x}], 1\n')
    pc_target = CODE + 0x2000 + len(pc_pre)
    pc_c1 = pc_pre + bytes.fromhex('448b33909090') + ref.assemble('mov r15d, r14d\n')
    pc_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'body {CODE:#x} {pc_c0.hex()}\nbody {CODE + 0x2000:#x} {pc_c1.hex()}\n'
        f'body {CHAIN_A:#x} {JUMPS.hex()}\nbody {CHAIN_B:#x} {JUMPS.hex()}\n'
        f'mmio {GPA:#x} {GPA:#x} unassigned\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000, rbx=GPA + 0xf00)}\n'
    )
    out, err, probs = _run_checked(
        host, runtime, a.fexc, pc_text, out_dir / 'page-catchup',
        [CODE + len(pc_c0), CODE + 0x2000 + len(pc_c1)],
        extra=['--code-cache', str(2 << 20), '--s3b-test', f'page-catchup,{pc_sig:x},{pc_go:x},{pc_target:x}'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='524288'), timeout=240,
    )
    report = _parse_kv_json(_err, 's3b: ')
    print(f'away-link-check report: {report}', flush=True)
    if not probs and out:
        g1 = [smp.num(x) for x in out['cpus'][1]['gpr']]
        if (g1[14], g1[15]) != (0x13572468, 0x13572468):
            probs.append(f'cpu1 executed stale load: {(hex(g1[14]), hex(g1[15]))}')
    record('page-catchup', probs)

    # 5b. Held `mmio::page` reply with `PAGES`-only write (`mmio-ones-page-race`).
    mo_c0 = ref.assemble('nop\n')
    mo_pre = ref.assemble('mov eax, dword ptr [rbx]\n')
    mo_mov = ref.assemble('mov r14d, 0x11111111\n')  # 41 be 11 11 11 11 -> immediate at +2
    mo_target = CODE + 0x2000 + len(mo_pre) + 2
    mo_c1 = mo_pre + mo_mov
    mo_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'body {CODE:#x} {mo_c0.hex()}\nbody {CODE + 0x2000:#x} {mo_c1.hex()}\n'
        f'mmio {GPA:#x} {GPA:#x} unassigned\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000, rbx=GPA + 0xf00)}\n'
    )
    out, _err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, mo_text, out_dir / 'mmio-ones-page-race',
        [CODE + len(mo_c0), CODE + 0x2000 + len(mo_c1)],
        extra=['--compile-deadline-ms', '30000', '--s3b-test', f'mmio-ones-page-race,{mo_target:x},22222222'],
        env=_clean_env(), timeout=120,
    )
    report = _parse_kv_json(_err, 's3b: ')
    print(f'away-link-check report: {report}', flush=True)
    if not probs and out:
        g1 = [smp.num(x) for x in out['cpus'][1]['gpr']]
        if (g1[0], g1[14]) != (0xffffffff, 0x22222222):
            probs.append(f'cpu1 (rax, r14)={(hex(g1[0]), hex(g1[14]))}, want (0xffffffff, 0x22222222)')
    record('mmio-ones-page-race', probs)

    # 6. `u64::MAX -> 1` epoch rollover (`store-epoch-rollover`).
    er_sig0, er_go0 = SYNC_BASE + 0x600, SYNC_BASE + 0x608
    er_ret_base = 0x120000
    er_rets = ref.assemble('ret') * 6
    er_c0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{er_go0:#x}], 1\njne 1b\n'
        f'cmp qword ptr [{er_sig0:#x}], 1\nje 2f\n'
        f'mov qword ptr [{er_go0:#x}], 0\n'
        f'mov qword ptr [{SYNC_BASE + 0x37f8:#x}], 0\n'
        + ''.join(f'mov eax, {er_ret_base + i:#x}\ncall rax\n' for i in range(6))
        + f'mov qword ptr [{er_sig0:#x}], 1\n'
        f'jmp 1b\n'
        f'2: xor r15d, r15d\nmov eax, {CHAIN_A:#x}\ncall rax\n'
        f'mov qword ptr [{er_sig0:#x}], 2\n'
    )
    er_c1 = ref.assemble(f'1: pause\ncmp qword ptr [{er_sig0:#x}], 2\njne 1b\n')
    er_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'memory {er_go0:#x} 0100000000000000\n'
        f'body {er_ret_base:#x} {er_rets.hex()}\n'
        f'body {CODE:#x} {er_c0.hex()}\nbody {CODE + 0x2000:#x} {er_c1.hex()}\nbody {CHAIN_A:#x} {JUMPS.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000)}\n'
    )
    out, err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, er_text, out_dir / 'store-epoch-rollover',
        [CODE + len(er_c0), CODE + 0x2000 + len(er_c1)],
        extra=['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
               '--s3b-test', f'store-epoch-rollover,{er_sig0:x},{er_go0:x}'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='524288'), timeout=240,
    )
    if not probs and out:
        s3b = _parse_kv_json(err, 's3b: ')
        if not s3b or s3b.get('epoch_after', 0) < 1 or s3b.get('chunk0_epoch_after') == (1 << 64) - 1:
            probs.append(f'bad rollover report: {s3b}')
    record('store-epoch-rollover', probs)

    # 7. `STOP_TEST_FLUSH` handoff in store mode (`run_stop.py --modes flush`).
    stf_out = out_dir / 'stop-test-flush'
    stf_out.mkdir(parents=True, exist_ok=True)
    stf_log = stf_out / 'run.log'
    rc = _run_subtool(
        [sys.executable, str(ROOT / 'tests/system/run_stop.py'), '--fexc', a.fexc, '--out', str(stf_out),
         '--cpus', '2', '--programs', 'pic-pfault,pic-xm', '--modes', 'flush'],
        _clean_env(), stf_log,
    )
    probs = []
    if rc != 0:
        probs.append(f'run_stop flush exited {rc}: {stf_log.read_text()[-400:]}')
    record('stop-test-flush', probs)

    # 8. `store_test` across last-region reclamation (`store_foreign == 0`).
    st_sig, st_sig_c1 = SYNC_BASE + 0x700, SYNC_BASE + 0x708
    st_fn = 0x120000
    st_fn_bytes = ref.assemble('inc r14\nret')
    # Start both vCPUs on unsplit boot blocks (> 32 KiB AArch64 `SEG_BYTES` so `zone()` == None) so whichever
    # claims `last_chunk` places `code` at `start + 0` (testing the `+64` `last_chunk` trampoline guard).
    st_pad = b'\x48\xd3\xd0' * 600  # 600x `rcl rax, cl` (1800 B -> ~36 KiB AArch64 > SEG_BYTES)
    st_c0_body_addr = CODE + 0x2000
    st_c1_addr = CODE + 0x4000
    st_c1_body_addr = CODE + 0x6000
    st_c0 = st_pad + ref.assemble(f'mov eax, {st_c0_body_addr:#x}\njmp rax\n')
    st_c0_end = CODE + len(st_c0)
    st_c0_body = ref.assemble(
        f'1: pause\ncmp qword ptr [{st_sig_c1:#x}], 1\njne 1b\n'
        f'xor r14d, r14d\nxor r15d, r15d\n'
        f'mov eax, {st_fn:#x}\ncall rax\nmov eax, {st_fn:#x}\ncall rax\n'
        f'mov eax, {CHAIN_A:#x}\ncall rax\nmov eax, {CHAIN_B:#x}\ncall rax\n'
        f'mov eax, {st_fn:#x}\ncall rax\nmov eax, {st_fn:#x}\ncall rax\n'
        f'mov qword ptr [{st_sig:#x}], 1\n'
        f'mov eax, {st_c0_end:#x}\njmp rax\n'
    )
    st_c1 = st_pad + ref.assemble(f'mov qword ptr [{st_sig_c1:#x}], 1\nmov eax, {st_c1_body_addr:#x}\njmp rax\n')
    st_c1_end = st_c1_addr + len(st_c1)
    st_c1_body = ref.assemble(
        f'xor r14d, r14d\n'
        f'1: mov eax, {st_fn:#x}\ncall rax\ncmp qword ptr [{st_sig:#x}], 1\njne 1b\n'
        f'mov eax, {st_fn:#x}\ncall rax\nmov eax, {st_fn:#x}\ncall rax\n'
        f'mov eax, {st_c1_end:#x}\njmp rax\n'
    )
    st_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\n'
        f'body {CODE:#x} {st_c0.hex()}\nbody {st_c0_body_addr:#x} {st_c0_body.hex()}\n'
        f'body {st_c1_addr:#x} {st_c1.hex()}\nbody {st_c1_body_addr:#x} {st_c1_body.hex()}\n'
        f'body {st_fn:#x} {st_fn_bytes.hex()}\nbody {CHAIN_A:#x} {JUMPS.hex()}\nbody {CHAIN_B:#x} {JUMPS.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {st_c1_addr:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000)}\n'
    )
    out, err, probs = _run_checked(
        host, runtime, a.fexc, st_text, out_dir / 'store-test-reclaim',
        [st_c0_end, st_c1_end],
        extra=['--shared-code', '252', '--compile-deadline-ms', '30000', '--s3b-test', 'store-test-reclaim'],
        env=_clean_env(NATEMU_STORE_TEST='1', NATEMU_STORE_REGION_CAP='1'), timeout=240,
    )
    if not probs and out:
        s3b = _parse_kv_json(err, 's3b: ')
        if not s3b or s3b.get('trampoline_ok') is not True or s3b.get('last_chunk_claimed') is not True:
            probs.append(f'bad store-test-reclaim s3b: {s3b}')
        stores = [c['stats']['k1']['store'] for c in out['cpus']]
        if any(s[0] < 2 or s[3] != 0 for s in stores):
            probs.append(f'bad store stats (want regions>=2, store_foreign==0): {stores}')
        if sum(s[1] for s in stores) != 1 or any(s[2] < 1 for s in stores):
            probs.append(f'bad store_test writer/entries: {stores}')
        if sum(c['stats']['k1']['barrier_requests'] for c in out['cpus']) < 1:
            probs.append(f"barrier_requests={[c['stats']['k1']['barrier_requests'] for c in out['cpus']]}")
    record('store-test-reclaim', probs)

    # 9. Windowless DMA near-wrap (`GEN_ROLLED`, `store-gen-rolled-dma`).
    gr_sig0, gr_go0, gr_fn = SYNC_BASE + 0x800, SYNC_BASE + 0x808, 0x120000
    gr_col_a, gr_col_b = 0x128000, 0x130000
    gr_fn_bytes = ref.assemble('mov r14d, 0x11111111\nret')
    gr_col_bytes = ref.assemble('ret')
    gr_target = gr_fn + 2
    gr_c0 = ref.assemble(
        f'mov eax, {gr_fn:#x}\ncall rax\nmov r12d, r14d\n'
        f'mov qword ptr [{gr_sig0:#x}], 1\n'
        f'1: pause\ncmp qword ptr [{gr_go0:#x}], 1\njne 1b\n'
        f'mov dword ptr [{gr_fn + 0x800:#x}], 1\n'  # same page as gr_fn -> GEN_ROLLED-1 -> GEN_ROLLED
        f'mov eax, {gr_fn:#x}\ncall rax\nmov r13d, r14d\n'
        f'mov eax, {gr_col_a:#x}\ncall rax\n'     # evict gr_fn from 2-way L1 set so next call hits miss_fast/drain
        f'mov eax, {gr_col_b:#x}\ncall rax\n'
        f'mov qword ptr [{gr_sig0:#x}], 2\n'
        f'2: pause\ncmp qword ptr [{gr_go0:#x}], 2\njne 2b\n'
        f'mov eax, {gr_fn:#x}\ncall rax\n'
        f'mov qword ptr [{gr_sig0:#x}], 3\n'
    )
    gr_c1 = ref.assemble(f'1: pause\ncmp qword ptr [{gr_sig0:#x}], 3\njne 1b\n')
    gr_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\nregion {gr_fn:#x} 0x1000\n'
        f'memory {gr_fn:#x} {gr_fn_bytes.hex()}\n'
        f'body {gr_col_a:#x} {gr_col_bytes.hex()}\nbody {gr_col_b:#x} {gr_col_bytes.hex()}\n'
        f'body {CODE:#x} {gr_c0.hex()}\nbody {CODE + 0x2000:#x} {gr_c1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000)}\n'
    )
    out, _err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, gr_text, out_dir / 'store-gen-rolled-dma',
        [CODE + len(gr_c0), CODE + 0x2000 + len(gr_c1)],
        extra=['--compile-deadline-ms', '30000', '--s3b-test', f'store-gen-rolled-dma,{gr_sig0:x},{gr_go0:x},{gr_target:x},22222222'],
        env=_clean_env(), timeout=120,
    )
    if not probs and out:
        g0 = [smp.num(x) for x in out['cpus'][0]['gpr']]
        if (g0[12], g0[13], g0[14]) != (0x11111111, 0x11111111, 0x22222222):
            probs.append(f'r12/r13/r14={(hex(g0[12]), hex(g0[13]), hex(g0[14]))}')
        if out['cpus'][0]['stats']['k1']['barrier_requests'] < 1:
            probs.append(f"barrier_requests={out['cpus'][0]['stats']['k1']['barrier_requests']}, want >= 1")
    record('store-gen-rolled-dma', probs)

    # 10. Linker `PAGES`-only race (`linker-pages-race`).
    lp_sig0, lp_go0, lp_src, lp_succ = SYNC_BASE + 0x900, SYNC_BASE + 0x908, 0x140000, 0x141000
    lp_src_bytes = P.asm(
        f'org {lp_src:#x}\n'
        f'nop\nnop\nmov qword [{lp_sig0:#x}], 1\n'
        f'.w1: sti\ncmp qword [{lp_go0:#x}], 1\njne .w1\n'
        f'jmp {lp_succ:#x}'
    )
    lp_succ_bytes = ref.assemble('mov r14d, 0x55667788\nret\n')
    lp_entry = ref.assemble(f'mov eax, {lp_src:#x}\ncall rax\nmov qword ptr [{lp_sig0:#x}], 2\n')
    lp_c1 = ref.assemble(f'1: pause\ncmp qword ptr [{lp_sig0:#x}], 2\njne 1b\n')
    lp_text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\nregion {lp_src:#x} 0x1000\n'
        f'memory {lp_src:#x} {lp_src_bytes.hex()}\n'
        f'body {CODE:#x} {lp_entry.hex()}\n'
        f'body {lp_succ:#x} {lp_succ_bytes.hex()}\n'
        f'body {CODE + 0x2000:#x} {lp_c1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3000)}\n'
    )
    out, _err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, lp_text, out_dir / 'linker-pages-race',
        [CODE + len(lp_entry), CODE + 0x2000 + len(lp_c1)],
        extra=['3', '--compile-deadline-ms', '30000', '--s3b-test', f'linker-pages-race,{lp_sig0:x},{lp_go0:x},{lp_src:x}'],
        env=_clean_env(), timeout=120,
    )
    if not probs and out:
        if smp.num(out['cpus'][0]['gpr'][14]) != 0x55667788:
            probs.append(f"r14={out['cpus'][0]['gpr'][14]}, want 0x55667788")
        if out['cpus'][0]['stats'].get('invalidations', 0) < 1:
            probs.append(f"invalidations={out['cpus'][0]['stats'].get('invalidations')}, want >= 1")
        if out['cpus'][0]['stats'].get('stale_links', 0) < 1:
            probs.append(f"stale_links={out['cpus'][0]['stats'].get('stale_links')}, want >= 1")
    record('linker-pages-race', probs)

    # 11a. Requester's one reclamation, the peer refilling the store meanwhile -> it completes (`store-contended-retry`: `store_full_retries >= 1`).
    sc_sig0, sc_go0, sc_sig1, sc_done1 = (SYNC_BASE + 0xa00 + 8 * i for i in range(4))
    sc_fn = 0x120000
    sc_c0 = f"""    sti
    hlt
    cli
    mov eax, {sc_fn:#x}
    call rax
    mov qword [{sc_sig0:#x}], 2"""
    sc_c1 = f"""    mov qword [{sc_sig1:#x}], 1
sw1: pause
    cmp qword [{sc_go0:#x}], 1
    jne sw1
{apic.send('x2', 0x50, 0)}
sw2: pause
    cmp qword [{sc_done1:#x}], 1
    jne sw2"""
    sc_prog, _ = apic.build('s4a-contended-retry', 'x2', [sc_c0, sc_c1], [0x50])
    sc_prog['bodies'].append({'addr': hex(sc_fn), 'code': ref.assemble('ret').hex()})
    sc_text = events.description(sc_prog, [[], []])
    out, _err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, sc_text, out_dir / 'store-contended-retry',
        [s3.body_end(sc_prog, apic.CODE(i)) for i in range(2)],
        extra=['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
               '--s3b-test', f'store-contended-retry,{sc_sig0:x},{sc_go0:x},{sc_sig1:x},{sc_done1:x}'],
        env=_clean_env(NATEMU_STORE_CODE_LIMIT='262144'), timeout=240,
    )
    if not probs and out:
        k0 = out['cpus'][0]['stats']['k1']
        # One reclamation per instruction: the held requester completes whether its retry wins (a chunk preclaimed when
        # it led the barrier) or, having joined a peer's, takes the step slot on its next `Full`.
        if k0.get('store_full_retries', 0) < 1:
            probs.append(f"full_retries={k0.get('store_full_retries')} fallbacks={k0.get('store_full_fallbacks')}")
    record('store-contended-retry', probs)

    # 11b. Requester loses the freed space after its one reclamation -> `store_full_fallbacks >= 1` + `step_here` + pending IRQ (`store-fallback-step`).
    fb_sig0, fb_go0, fb_sig1, fb_done1, fb_ipi_req, fb_ipi_ack, fb_ipi_sent = (
        SYNC_BASE + 0xb00 + 8 * i for i in range(7)
    )
    fb_ipi_count, fb_scratch = apic.SHARED, apic.SHARED + 8
    fb_fn = 0x120000
    fb_fn_bytes = ref.assemble('mov r14d, 0x11111111\nret')
    fb_target = fb_fn + 2
    fb_c0 = f"""    sti
    hlt
    mov eax, {fb_fn:#x}
    call rax
    mov qword [{fb_sig0:#x}], 2"""
    # Single branchless EL0 block `fw2` using xAPIC MMIO: writes 0 to RAM scratch until `fb_ipi_req == 1`,
    # then sends vector `0x51` ONCE (`fb_ipi_sent`) via xAPIC ICR (`APIC + 0x300`).
    fb_c1 = f"""    mov qword [{fb_sig1:#x}], 1
fw1: pause
    cmp qword [{fb_go0:#x}], 1
    jne fw1
{apic.send('x', 0x50, 0)}
fw2: mov rax, [{fb_ipi_sent:#x}]
    mov rsi, [{fb_ipi_req:#x}]
    xor rax, 1
    and rsi, rax
    or [{fb_ipi_sent:#x}], rsi
    or [{fb_ipi_ack:#x}], rsi
    mov rdi, {fb_scratch:#x}
    mov r8, {apic.APIC + 0x300:#x}
    xor eax, eax
    mov r9d, 0x51
    test rsi, rsi
    cmovnz rdi, r8
    cmovnz eax, r9d
    mov dword [rdi], eax
    pause
    cmp qword [{fb_done1:#x}], 1
    jne fw2"""
    fb_prog, _ = apic.build(
        's4a-fallback-step', 'x', [fb_c0, fb_c1], [0x50, 0x51],
        bodies={0x51: f'    inc qword [{fb_ipi_count:#x}]'},
    )
    fb_prog['bodies'].append({'addr': hex(fb_fn), 'code': fb_fn_bytes.hex()})
    fb_text = f'region {fb_fn:#x} 0x1000\n' + events.description(fb_prog, [[], []])
    out, _err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, fb_text, out_dir / 'store-fallback-step',
        [s3.body_end(fb_prog, apic.CODE(i)) for i in range(2)],
        extra=['--compile-deadline-ms', '30000',
               '--s3b-test', f'store-fallback-step,{fb_sig0:x},{fb_go0:x},{fb_sig1:x},{fb_done1:x},{fb_ipi_req:x},{fb_ipi_ack:x},{fb_target:x},22222222'],
        env=_clean_env(NATEMU_STORE_L2_LIMIT='1'), timeout=240,
    )
    if not probs and out:
        k0 = out['cpus'][0]['stats']['k1']
        mem = _mem_map(out['cpus'][0])
        fb_cnt = int.from_bytes(mem.get(fb_ipi_count, b'\x00' * 8)[:8], 'little')
        vec_cnt = int.from_bytes(mem.get(apic.COUNTS(0), b'\x00' * 0x800)[0x51 * 8:0x51 * 8 + 8], 'little')
        if fb_cnt < 1 or vec_cnt < 1:
            probs.append(f'fb_ipi_count={fb_cnt} vec51_count={vec_cnt}, want >= 1')
        if k0.get('store_full_fallbacks', 0) < 1 or out['cpus'][0]['stats'].get('steps', 0) < 1:
            probs.append(f"fallbacks={k0.get('store_full_fallbacks')} steps={out['cpus'][0]['stats'].get('steps')}")
        if smp.num(out['cpus'][0]['gpr'][14]) != 0x22222222:
            probs.append(f"cpu0 r14={out['cpus'][0]['gpr'][14]}, want 0x22222222")
    record('store-fallback-step', probs)

    # 11c. Repeated epoch loss during pooled-answer validation (`store-lost-epoch`): vCPU 1 keeps the L2 full (8 blocks in
    # a loop, `l2_limit` 4) so vCPU 0's loop keeps revalidating pooled answers; the driver holds vCPU 0 between each byte
    # compare and drain until vCPU 1's reclamation is in progress. vCPU 0 must keep advancing (`store_lost_fallbacks >= 1`).
    le_sig0, le_stop0, le_sig1, le_done1, le_ctr = (SYNC_BASE + 0xc00 + 8 * i for i in range(5))
    le_fn = 0x120000
    le_c0 = f"""    mov qword [{le_sig0:#x}], 1
le_l0: inc qword [{le_ctr:#x}]
    mov eax, {le_fn:#x}
    call rax
    cmp qword [{le_stop0:#x}], 1
    jne le_l0
    mov qword [{le_sig0:#x}], 2"""
    le_c1 = f"""    mov qword [{le_sig1:#x}], 1
le_h0: cmp qword [{le_done1:#x}], 1
    je le_hx
    jmp le_h1
""" + ''.join(f"le_h{k}: jmp le_h{(k + 1) % 8}\n" for k in range(1, 8)) + "le_hx: nop"
    le_prog, _ = apic.build('s4a-lost-epoch', 'x2', [le_c0, le_c1], [])
    le_prog['bodies'].append({'addr': hex(le_fn), 'code': ref.assemble('add r14, 1\nret').hex()})
    le_text = events.description(le_prog, [[], []])
    out, _err, probs = _run_checked(
        hooks_host, hooks_runtime, a.fexc, le_text, out_dir / 'store-lost-epoch',
        [s3.body_end(le_prog, apic.CODE(i)) for i in range(2)],
        extra=['--compile-deadline-ms', '30000', '--pool',
               '--s3b-test', f'store-lost-epoch,{le_sig0:x},{le_stop0:x},{le_sig1:x},{le_done1:x},{le_ctr:x}'],
        env=_clean_env(NATEMU_STORE_L2_LIMIT='4'), timeout=240,
    )
    if not probs and out:
        k0 = out['cpus'][0]['stats']['k1']
        if k0.get('store_lost_fallbacks', 0) < 1:
            probs.append(f"lost_retries={k0.get('store_lost_retries')} lost_fallbacks={k0.get('store_lost_fallbacks')}, want fallbacks >= 1")
    record('store-lost-epoch', probs)

    # 12. Oversized `fits_empty_store == false -> BAD_REPLY`.
    tb_text = f'identity\nbody {CODE:#x} {ref.assemble("nop").hex()}\ncpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n'
    rc, out, err = _run_raw(host, runtime, a.fexc, tb_text, out_dir / 'too-big-bad-reply',
                            env=_clean_env(NATEMU_STORE_CODE_LIMIT='1024'), timeout=60)
    probs = []
    if rc != 0 or not out:
        probs.append(f'driver exit {rc}: {err[-300:]}')
    else:
        c0 = (out.get('cpus') or [out])[0]
        if c0['stop'] != 'resident' or not c0['reason'].startswith('bad_reply'):
            probs.append(f"got {c0['stop']} {c0['reason']}, want resident bad_reply")
    record('too-big-bad-reply', probs)

    return rows, failures


def case_zero_store_dma(a, _host, _runtime):
    """`(NATEMU_STORE_OFF=1, link_form_plain=0/2)` guest write + DMA invalidation/unlink (`LOCAL` + `CHECKED`, absent from L1)."""
    failures, rows = [], []
    out_dir = a.out / 'zero-store-dma'
    hooks_host, hooks_runtime = _hooks(a)

    sig0, go0 = SYNC_BASE, SYNC_BASE + 8
    # Page 0 (0x120000): `local_caller` at 0x120000 -> `LOCAL` link to `fn1` at 0x120200; plus `gw_target` at 0x120400.
    # Colliding L1 set RIPs with `fn1` (0x120200 & 0x7fff == 0x200): 0x128200 & 0x130200 evict `fn1` from 2-way L1!
    # Page 1 (0x140000): `checked_caller` at 0x140000 -> `CHECKED` link to `fn2` at 0x150000; colliding 0x158000 & 0x160000 evict `fn2` from L1!
    fn1, fn2, gw_fn = 0x120200, 0x150000, 0x120400
    col1_a, col1_b = 0x128200, 0x130200
    col2_a, col2_b = 0x158000, 0x160000
    fn_old = ref.assemble('mov eax, 0x11111111\nret')
    gw_old = ref.assemble('mov eax, 0xaaaaaaaa\nret')
    col_ret = ref.assemble('ret')

    # Assemble `main_c0_org` with exact `org 0x120000` so relative `call` targets `fn1` / `gw_fn` are exact (`LOCAL`).
    p120 = bytearray(b'\x90' * 0x500)
    p120[0x200:0x200 + len(fn_old)] = fn_old
    p120[0x400:0x400 + len(gw_old)] = gw_old
    main_c0_org = P.asm(
        f'org 0x120000\n'
        f'call call_fn1\n'
        f'mov r11d, eax\n'
        f'mov eax, {col1_a:#x}\ncall rax\n'
        f'mov eax, {col1_b:#x}\ncall rax\n'
        f'mov qword [{sig0:#x}], 1\n'
        f'.w1: pause\ncmp qword [{go0:#x}], 1\njne .w1\n'
        f'call call_fn1\n'
        f'mov r12d, eax\n'
        f'call call_gw\n'
        f'mov eax, {col1_a + 0x200:#x}\ncall rax\n'
        f'mov eax, {col1_b + 0x200:#x}\ncall rax\n'
        f'mov dword [{gw_fn + 1:#x}], 0x33333333\n'
        f'call call_gw\n'
        f'mov r13d, eax\n'
        f'mov eax, {0x140000:#x}\ncall rax\n'
        f'mov qword [{sig0:#x}], 2\n'
        f'.w2: pause\ncmp qword [{go0:#x}], 2\njne .w2\n'
        f'mov eax, {0x140000:#x}\ncall rax\n'
        f'mov r14d, eax\n'
        f'ret\n'
        f'call_fn1:\n'
        f'call {fn1:#x}\n'
        f'ret\n'
        f'call_gw:\n'
        f'call {gw_fn:#x}\n'
        f'ret\n'
    )
    assert len(main_c0_org) <= 0x200
    p120[0:len(main_c0_org)] = main_c0_org
    z_entry = ref.assemble(f'mov eax, 0x120000\ncall rax\nmov qword ptr [{sig0:#x}], 3\n')

    checked_caller = P.asm(
        f'org 0x140000\n'
        f'call {fn2:#x}\n'
        f'push rax\n'
        f'mov eax, {col2_a:#x}\ncall rax\n'
        f'mov eax, {col2_b:#x}\ncall rax\n'
        f'pop rax\n'
        f'ret\n'
    )
    text = (
        f'identity\nregion {SYNC_BASE:#x} 0x4000\nregion 0x120000 0x1000\nregion 0x150000 0x1000\n'
        f'memory 0x120000 {bytes(p120).hex()}\n'
        f'memory {fn2:#x} {fn_old.hex()}\n'
        f'body {CODE:#x} {z_entry.hex()}\n'
        f'body 0x140000 {checked_caller.hex()}\n'
        f'body {col1_a:#x} {col_ret.hex()}\nbody {col1_b:#x} {col_ret.hex()}\n'
        f'body {col1_a + 0x200:#x} {col_ret.hex()}\nbody {col1_b + 0x200:#x} {col_ret.hex()}\n'
        f'body {col2_a:#x} {col_ret.hex()}\nbody {col2_b:#x} {col_ret.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{_regs(rsp=SYNC_BASE + 0x3800)}\n'
    )
    for label, lf_env in (('default', {}), ('checked', {'NATEMU_LINK_FORM': 'checked'})):
        out, _err, probs = _run_checked(
            hooks_host, hooks_runtime, a.fexc, text, out_dir / label,
            [CODE + len(z_entry)],
            extra=['--compile-deadline-ms', '30000',
                   '--s3b-test', f'zero-store-dma,{sig0:x},{go0:x},{fn1 + 1:x},22222222,{fn2 + 1:x},44444444'],
            env=_clean_env(NATEMU_STORE_OFF='1', **lf_env), timeout=120,
        )
        if not probs and out:
            c0 = (out.get('cpus') or [out])[0]
            k1 = c0['stats']['k1']
            g0 = [smp.num(x) for x in c0['gpr']]
            if k1['store'][0] != 0:
                probs.append(f"store_regions={k1['store'][0]}, want 0")
            if (g0[11], g0[12], g0[13], g0[14]) != (0x11111111, 0x22222222, 0x33333333, 0x44444444):
                probs.append(f'r11..r14={(hex(g0[11]), hex(g0[12]), hex(g0[13]), hex(g0[14]))}')
            if c0['stats'].get('invalidations', 0) < 3:
                probs.append(f"invalidations={c0['stats'].get('invalidations')}, want >= 3")
        rows.append({'name': f'zero-store-dma-{label}', 'ok': not probs, 'problems': probs})
        failures += [f'zero-store-dma/{label}: {p}' for p in probs]
        print(f"zero-store-dma/{label}: {'ok' if not probs else probs}", flush=True)

    return rows, failures


def _hooks_link_check(a):
    """The io-test-hooks host (as `_hooks`) and a resident with `io-test-hooks,link-check`, in target/hooks-lc."""
    if hasattr(a, 'hooks_lc_runtime'):
        return a.hooks_lc_runtime
    import fcntl
    from run_k1 import sources_key
    target = ROOT / 'target' / 'hooks-lc'
    cargo = ['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime',
             '--target', 'aarch64-unknown-none', '--features', 'io-test-hooks,link-check']
    out = target / 'aarch64-unknown-none/release/natemu-runtime'
    stamp = target / 'natemu-hooks-lc.key'
    target.mkdir(parents=True, exist_ok=True)
    with open(target / 'natemu-hooks-lc.lock', 'a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        key = sources_key([cargo])
        made = stamp.read_text() if stamp.exists() else None
        if not (os.environ.get('NATEMU_PREBUILT') == '1' and out.exists() and made == key):
            stamp.unlink(missing_ok=True)
            subprocess.run(cargo, cwd=ROOT, env=dict(os.environ, CARGO_TARGET_DIR=str(target)), check=True)
            if sources_key([cargo]) == key:
                stamp.write_text(key)
    a.hooks_lc_runtime = out
    return out


def case_away_link_check(a, _host, _runtime):
    """Codex P1-3: vCPU 1 parked (away) with a populated L1 across a host flush window that reclaims the store and writes
    one of its page-table entries; vCPU 0 then reuses the reclaimed records; vCPU 1 wakes, and its `io_checkpoint`'s
    `tlb(true)` runs before its barrier catch-up. Under the `link-check` resident its audit must not follow the stale IDs
    (a `LINK_CHECK` halt), and vCPU 1 must see the new mapping."""
    hooks_host, _ = _hooks(a)
    runtime = _hooks_link_check(a)
    out_dir = a.out / 'away-link-check'
    sig, go0, placed = SYNC_BASE + 0xd00, SYNC_BASE + 0xd08, SYNC_BASE + 0xd10
    pml4, pdpt, pd, pt = 0x500000, 0x501000, 0x502000, 0x503000
    v_data, page_a, page_b = 0x250000, 0x260000, 0x261000
    pte_gpa = pt + 8 * ((v_data >> 12) & 511)
    pt_entries = '\n'.join(
        f'    mov qword [{pt + 8 * k:#x}], {((page_a if 0x200000 + k * 4096 == v_data else 0x200000 + k * 4096) | 0x27):#x}'
        for k in range(512))
    # vCPU 1: its own tables, several blocks in L1 (a loop over 16 calls), park; after the wake read through the
    # rewritten entry. vCPU 0: wait, then 64 distinct blocks (new records in the reclaimed chunks).
    calls = ''.join(f'    call al_f{k}\n' for k in range(16))
    funcs = ''.join(f'al_f{k}:\n    add r9, {k + 1}\n    ret\n' for k in range(16))
    c1 = f"""    mov qword [{pml4:#x}], {pdpt | 0x27:#x}
    mov qword [{pdpt:#x}], {pd | 0x27:#x}
    mov qword [{pd:#x}], 0xe7
    mov qword [{pd + 8:#x}], {pt | 0x27:#x}
    mov qword [{pd + 16:#x}], 0x4000e7
    mov qword [{pd + 24:#x}], 0x6000e7
{pt_entries}
    mov rax, {pml4:#x}
    mov cr3, rax
    mov r12, [{v_data:#x}]
    mov ecx, 4
al_l1:
{calls}    dec ecx
    jnz al_l1
    mov qword [{sig:#x}], 1
    sti
    hlt
    cli
    mov r14, [{v_data:#x}]
    jmp al_end
{funcs}al_end:"""
    jumps = ''.join(f'al_j{k}: jmp al_j{k + 1}\n' for k in range(64))
    # (Another code context for vCPU 0's new blocks: CR0.TS set, so a stale ID names a foreign context.)
    c0 = f"""al_w0: pause
    cmp qword [{go0:#x}], 1
    jne al_w0
    mov rax, cr0
    or rax, 8
    mov cr0, rax
{jumps}al_j64:
    mov qword [{placed:#x}], 1"""
    prog, _ = apic.build('s4a-away-link-check', 'x2', [c0, c1], [0x50])
    mem = (f'region {pml4:#x} 0x4000\nregion 0x260000 0x2000\n'
           f'memory {page_a:#x} {0x1111222233334444.to_bytes(8, "little").hex()}\n'
           f'memory {page_b:#x} {0xaaaabbbbccccdddd.to_bytes(8, "little").hex()}\n')
    text = mem + events.description(prog, [[], []])
    out, _err, probs = _run_checked(
        hooks_host, runtime, a.fexc, text, out_dir,
        [s3.body_end(prog, apic.CODE(i)) for i in range(2)],
        extra=['--compile-deadline-ms', '30000',
               '--s3b-test', f'away-link-check,{sig:x},{go0:x},{placed:x},{pte_gpa:x},{page_b | 0x27:x}'],
        env=_clean_env(), timeout=240,
    )
    report = _parse_kv_json(_err, 's3b: ')
    print(f'away-link-check report: {report}', flush=True)
    if not probs and out:
        g1 = [smp.num(x) for x in out['cpus'][1]['gpr']]
        if (g1[12], g1[14], g1[9]) != (0x1111222233334444, 0xaaaabbbbccccdddd, 4 * sum(range(1, 17))):
            probs.append(f'cpu1 r12/r14/r9 = {(hex(g1[12]), hex(g1[14]), g1[9])}')
    print(f"away-link-check: {'ok' if not probs else probs}", flush=True)
    return [{'name': 'away-link-check', 'ok': not probs, 'problems': probs}], [f'away-link-check: {p}' for p in probs]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--fexc', required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--only', default='block-at-oracle,owner-only,flush-store,zero-store-dma')
    ap.add_argument('--host', type=pathlib.Path)
    ap.add_argument('--runtime', type=pathlib.Path)
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    host, runtime = (a.host, a.runtime) if a.host and a.runtime else vm.build()
    cases = {
        'block-at-oracle': case_block_at_oracle,
        'owner-only': case_owner_only,
        'flush-store': case_flush_store,
        'zero-store-dma': case_zero_store_dma,
        'away-link-check': case_away_link_check,
    }
    results, failed = [], []
    for name in [c.strip() for c in a.only.split(',') if c.strip()]:
        if name not in cases:
            raise SystemExit(f'unknown --only case: {name}')
        rows, probs = cases[name](a, host, runtime)
        results.append({'name': name, 'outcome': 'fail' if probs else 'match', 'rows': rows, 'diffs': probs})
        if probs:
            failed.append(name)
    (a.out / 's4a.json').write_text(json.dumps({'results': results}, indent=2) + '\n')
    return int(bool(failed))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
