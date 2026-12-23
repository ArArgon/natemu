"""What the copy-window programs share: where their code, data and stacks are, and the check that a host write did not cost
the guest its cached code."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401

BASE, CODE, FUNCTION, STACK = 0x200000, 0x100000, 0x110000, 0x300000


def cache_preservation_errors(cpus, *, ordinary_writes=False):
    # This tiny fixture has room for all its code. Its host writes include both
    # ordinary data and a code patch; neither requires discarding unrelated code.
    errors = [f'CPU {v} discarded unrelated cached code ({cpu["stats"]["k1"]["flushes"]} full flushes)'
              for v, cpu in enumerate(cpus) if cpu['stats']['k1']['flushes'] > 1]
    errors += [f'CPU {v} invalidated mappings for a data/code write'
               for v, cpu in enumerate(cpus) if ordinary_writes and cpu['stats']['k1']['global_flushes'] != 0]
    return errors
