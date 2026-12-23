"""natemu's side of a natemu-smp-v1 program (README.md; smp.py is QEMU's): the description `natemu-host run-program` reads, where
each CPU ends, and the run's report in smp.parse_dump's shape, so smp.compare judges both."""
import smp


def smp_description(prog):
    """natemu-smp-v1 -> driver description: the bodies and memory form the shared space, one `cpu` section per CPU. A
    `system` program's space is identity-mapped (its bodies build page tables from physical addresses)."""
    lines = ['identity'] if prog.get('system') else []
    if prog.get('firmware'):
        lines.append('firmware ' + prog['firmware'])
    lines += [f"body {smp.num(b['addr']):#x} {b['code']}" for b in prog['bodies']]
    lines += [f"memory {smp.num(r['addr']):#x} {smp.region_bytes(r).hex()}" for r in prog['memory']]
    for c in prog['cpus']:
        lines += ['cpu', f"rip {smp.num(c['rip']):#x}", f"rflags {smp.num(c['rflags']):#x}", f"cpl {c.get('cpl', 3)}",
                  'gpr ' + ' '.join(f'{smp.num(v):#x}' for v in c['gpr'])] + (['sse 1'] if prog.get('sse') else [])
        # (natemu only: the one-byte `nop` at ADDR runs as a CPL change to CPL, `ProgramHook`'s `switches`)
        lines += [f'switch {smp.num(at):#x} {cpl}' for at, cpl in c.get('switches', [])]
        lines += [f"{'qpost' if c.get('quiet') else 'post'} {smp.num(at):#x} {vec}" for at, vec in c.get('posts', [])]
    return '\n'.join(lines) + '\n'


def body_end(prog, rip):
    return next(smp.num(b['addr']) + len(b['code']) // 2 for b in prog['bodies']
                if smp.num(b['addr']) <= rip < smp.num(b['addr']) + len(b['code']) // 2)


def vm_fault(cpu):
    """natemu's guest exception as smp.parse_dump reports QEMU's: (vector, error, RIP, CR2), or None."""
    if cpu['stop'] != 'guest_fault': return None
    vector, cr2, error, rip = (smp.num(x) for x in cpu['fault'])
    return vector, error, rip, cr2 if vector == 14 else 0


def vm_state(prog, out):
    """natemu's run in smp.parse_dump's shape."""
    memory = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']}
    return {'cpus': [{'gpr': [smp.num(x) for x in c['gpr']], 'rflags': smp.num(c['rflags']), 'fault': vm_fault(c)} for c in out['cpus']],
            'memory': [{'addr': smp.num(r['addr']), 'data': memory[smp.num(r['addr'])]} for r in prog['memory'] if r.get('capture', True)]}
