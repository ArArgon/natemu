"""The Web Tooling Benchmark's runs, by Node.js or on its page: its tools, and the runs as text."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)


# The 18 tools of v0.5.3, in the order the benchmark runs them.
TOOLS = ['acorn', 'babel', 'babel-minify', 'babylon', 'buble', 'chai', 'coffeescript', 'espree', 'esprima', 'jshint',
         'lebab', 'postcss', 'prepack', 'prettier', 'source-map', 'terser', 'typescript', 'uglify-js']


def runs_lines(runs: list) -> list:
    out = []
    for r in runs:
        out.append(f'run {r["run"]}: geometric mean {r.get("geomean")} runs/s, {len(r["tools"])} tools, wall {r.get("wall_s")} s'
                   f'{"" if r.get("complete", True) else " (not finished)"}, busy {r.get("busy_s")} s')
        for k, v in (r.get('buckets_s') or {}).items():
            if v >= 0.005 * (r.get('busy_s') or 1) or k == 'halted':
                out.append(f'    {k:12} {v:9.2f} s  {r.get("entries", {}).get(k, 0):>13,} entries')
        if r.get('counters'): out.append('    ' + ', '.join(f'{k} {v:,}' for k, v in r['counters'].items()))
    if len(runs) > 1:
        out.append('  tool           ' + '  '.join(f'run {r["run"]:>2}' for r in runs) + '   last/first')
        for t in TOOLS:
            v = [r['tools'].get(t) for r in runs]
            ratio = f'{v[-1] / v[0]:.2f}' if v[0] and v[-1] else '-'
            out.append(f'  {t:13} ' + '  '.join(f'{x if x is not None else "-":>6}' for x in v) + f'   {ratio}')
        # each tool's window per run: wall, then the buckets of at least 3% of its busy time, with their entries
        for t in TOOLS:
            for r in runs:
                w = (r.get('windows') or {}).get(t)
                if not w: continue
                busy = w.get('busy_s') or 1
                it = f', iterations {w["iterations"]} at {w["iter_s_median"]} s (median)' if w.get('iterations') else ''
                out.append(f'  {t} run {r["run"]}{"" if w.get("complete", True) else " (not finished)"}: wall {w["wall_s"]} s{it}, busy {w.get("busy_s")} s: ' + ', '.join(
                    f'{k} {v:.1f} s/{w.get("entries", {}).get(k, 0):,}' for k, v in (w.get('buckets_s') or {}).items() if k != 'halted' and v >= 0.03 * busy) +
                    '; ' + ', '.join(f'{k} {v:,}' for k, v in (w.get('counters') or {}).items()))
    return out
