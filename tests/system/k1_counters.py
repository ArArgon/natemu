"""Reads a run's K1 counters by name and checks them against a case's bounds."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401


def field(obj, name):
    """A dotted name inside nested objects (`resets.breakpoint`), or a sum of such (`resets.code+resets.l2`); a list
    ([supervisor, user]) counts as its sum. None when any part is absent."""
    if '+' in name:
        parts = [field(obj, x) for x in name.split('+')]
        return None if None in parts else sum(parts)
    for part in name.split('.'):
        obj = obj.get(part) if isinstance(obj, dict) else None
    return sum(obj) if isinstance(obj, list) else obj if isinstance(obj, int) else None


# The groups of `stats.k1` that the host omits while every counter in them is zero (crates/host execution.rs, K1Page,
# K1FastMiss, K1Pcid: `skip_serializing_if`).
ZERO_GROUPS = ('page', 'fast_miss', 'pcid')


def k1_value(k1, name):
    """One vCPU's `stats.k1` counter; 0 for a group of ZERO_GROUPS left out, None when absent."""
    if '+' not in name and name.split('.')[0] in ZERO_GROUPS and name.split('.')[0] not in k1:
        return 0
    return field(k1, name)


def counter_value(out, cpus, where, name):
    """Summed over vCPUs; None when absent. `unified`: the run's object, or each vCPU's (`stats.k1.unified` on u23)."""
    if where == 'unified':
        if isinstance(out.get('unified'), dict):
            return field(out['unified'], name)
        found = [c['stats'].get('unified') or c['stats'].get('k1', {}).get('unified') for c in cpus]
        found = [f for f in found if isinstance(f, dict)]
        if not found or any(field(f, name) is None for f in found):
            return None
        return sum(field(f, name) for f in found)
    vals = [field(c['stats'], name) if where == 'stats' else k1_value(c['stats']['k1'], name) if 'k1' in c['stats'] else None for c in cpus]
    return None if None in vals else sum(vals)


def counter_checks(out, checks, block):
    """Each check (where, name, op, bound[, 'default-block' | 'block-1']); the last forms only at the default block
    size, or only at block size 1."""
    cpus = out.get('cpus') or [out]
    res = {}
    for where, name, op, bound, *only in checks:
        if only and (block if only[0] == 'default-block' else not block):
            continue
        got = counter_value(out, cpus, where, name)
        if isinstance(bound, tuple):   # (another counter times a factor)
            bw, bn, factor = bound
            other = counter_value(out, cpus, bw, bn)
            key = f'{where}.{name} {op} {factor} * {bw}.{bn}'
            bound = None if other is None else factor * other
        else:
            key = f'{where}.{name} {op} {bound}'
        if got is None or bound is None:
            res[key] = 'fail: counter absent'
        else:
            ok = got >= bound if op == '>=' else got <= bound
            res[key] = 'pass' if ok else f'fail: {got}'
    return res
