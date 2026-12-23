#!/usr/bin/env python3
"""The io family's campaign cases that run in two steps, prepare then run (tests/io/family.toml, suite io-campaign):
serial-unpaced and serial-paced (tests/io/run_serial_stress.py, factor 1), serial-loaded (factor 3, with the CPU load, unpaced)
and soak (tests/io/run_io_soak.py). Inputs come from the framework's input root (`input-root`): the matrix inputs and
the pinned stress-ng. Prepare goes to OUT/inputs, the run to OUT/run, and the check is judged from the run's own result
files. io_campaign.py is the driver."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import io_common  # noqa: E402
from types import SimpleNamespace  # noqa: E402

MATRIX = 'io-matrix-inputs-20261118-01'
STRESS = 'io-safety-stress-20261108-01'
CASES = ('serial-unpaced', 'serial-paced', 'serial-loaded', 'soak')


def plan(case, root, launch, natemu, out):
    """(prepare's arguments, run's, the matrix folder to clone first, the clone's folder): the last two None for serial cases."""
    root, out = Path(root), Path(out)
    stress = root / STRESS
    load = dict(stress=stress / 'bin/stress-ng', stress_source=stress / 'source.tar.xz', stress_provenance=stress / 'provenance.json')
    if case == 'soak':
        clone = out / 'matrix-clone'
        return (SimpleNamespace(matrix_inputs=clone, out=out / 'inputs', **load),
                SimpleNamespace(backend='natemu', executable=natemu, inputs=out / 'inputs', out=out / 'run', lock=io_common.VM_LOCK, launch=launch,
                                build_manifest=out / 'build-manifest.json'), root / MATRIX, clone)
    loaded = case == 'serial-loaded'
    return (SimpleNamespace(matrix_inputs=root / MATRIX, out=out / 'inputs', factor=3 if loaded else 1, cpu_load=loaded,
                            **(load if loaded else dict.fromkeys(load))),
            SimpleNamespace(mode='paced' if case == 'serial-paced' else 'unpaced', inputs=out / 'inputs', natemu=natemu, launch=launch, out=out / 'run',
                            lock=io_common.VM_LOCK), None, None)


def problems(case, out, status):
    """What the run's own results.json says (`testkit.results`): soak has one entry per phase (write, verify), the serial runs one."""
    out = Path(out)
    try:
        if case == 'soak':
            rs = json.loads((out / 'run/results.json').read_text())['results']
            found = [f'{r["name"]}: {d}' for r in rs for d in r['diffs']]
            if sorted(r['name'] for r in rs) != ['verify', 'write']:
                found.append('phases run: ' + ', '.join(r['name'] for r in rs))
        else:
            rs = json.loads((out / 'run/results.json').read_text())['results']
            found = [d for r in rs for d in r['diffs']] + ([] if all(r['outcome'] == 'match' for r in rs) else ['a result failed'])
    except (OSError, ValueError) as e:
        found = [f'no result file: {e}']
    if status and not found: found.append(f'exit status {status}')
    return found
