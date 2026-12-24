"""The settings of every natemu a test starts (docs/dev/testing.md, "Settings"). Later wins: the framework's defaults, the
suite's `launch`, the case's, what the driver sets for one VM, `run --set KEY=VALUE`.

`for_case` merges the first three. The harness renders the result, puts the run's `--set` on it (`apply`) and writes the
launch file the driver reads and changes. Where a natemu starts (testkit.launch), `apply` runs once more, so `--set` also
wins over what the driver changed; a natemu-host (testkit.program_harness) gets it as words (`over`), which it refuses
where it does not read the key.

The variant (the matrix) and the placement (a hidden host feature) are fixed: `error` refuses a `--set` that changes them.
"""
import json
import os
import re
import tomllib
from dataclasses import dataclass

from testkit import launchfile
from testkit.launchfile import LaunchError, LaunchFile

SEEDING = ('TESTKIT_SEED_ANSWERS', 'TESTKIT_SEED_FAILURES')      # runs that record answers
MOVED = {'TESTKIT_PART_ARGS': 'param.part_args', 'TESTKIT_SAMPLE_US': 'param.sample_us',
         'TESTKIT_BENCH_VCPUS': 'machine.vcpus'}            # variables that were options
PASSED_ON = 'TESTKIT_SET'       # the run's `--set` for the processes it starts (workers, tools/bench/run.py): use() writes it


class SettingsError(LaunchError):
    """A setting that cannot be applied as asked."""


# --- what a run asks for ---

@dataclass(frozen=True)
class Set:
    key: str
    value: object
    text: str                   # VALUE as written on the command line

    def __str__(self):
        return f'{self.key}={self.text}'

    @property
    def param(self) -> str | None:
        """The test's parameter it names; None for a setting of natemu."""
        return self.key.removeprefix('param.') if self.key.startswith('param.') else None


def parse_set(arg: str) -> Set:
    """`KEY=VALUE`. VALUE is written as in a launch file (`true`, `4`, `["a", "b"]`); anything
    that is no TOML boolean, number, string or list is text (`2G`, `accurate`)."""
    key, eq, text = arg.partition('=')
    if not eq or not re.fullmatch(r'[\w-]+(\.[\w-]+)+', key): raise SettingsError(f'--set {arg}: expected KEY=VALUE')
    try: value = tomllib.loads(f'v = {text}')['v']
    except tomllib.TOMLDecodeError: value = text
    if not isinstance(value, (bool, int, float, str, list)): value = text
    return Set(key, value, text)


# This run's `--set`. A run with any is an experiment, not one as shipped: its results stand for no other run's.
RUN: tuple[Set, ...] = tuple(map(parse_set, json.loads(os.environ.get(PASSED_ON, '[]'))))


def use(sets: tuple) -> None:
    """Makes `sets` this process's and those it starts from here on."""
    global RUN
    RUN = sets
    os.environ[PASSED_ON] = json.dumps([str(s) for s in sets])


def options() -> list[str]:
    """The run's `--set` as command-line options again."""
    return [f'--set={s}' for s in RUN]


def refuse(gate: bool, recording: bool = False) -> None:
    """The gate and runs that record answers take no `--set`: they run what ships."""
    if gate: raise SettingsError('the gate runs every test as shipped: no --set')
    if recording or any(os.environ.get(v) for v in SEEDING):
        raise SettingsError('answers are recorded with the shipped settings: no --set')


def asks(args) -> bool:
    return any(a.split('=')[0] == '--set' for a in args)


def configure(sets, gate: bool = False) -> None:
    """Takes the run's `--set` options."""
    for old, new in MOVED.items():
        if old in os.environ: raise SettingsError(f'{old} is gone: run --set {new}=... (docs/dev/testing.md, "Settings")')
    if sets: refuse(gate)
    parsed = tuple(parse_set(s) for s in sets or ())
    keys = [s.key for s in parsed]
    if twice := sorted({k for k in keys if keys.count(k) > 1}): raise SettingsError(f'--set gives {twice[0]} twice')
    use(parsed)


def params(known: dict) -> dict:
    """`known` (a case's parameters and their values) with the run's `--set param.NAME=VALUE`."""
    out = dict(known)
    for s in RUN:
        if s.param is None: continue
        if s.param not in out:
            raise SettingsError(f'--set {s}: this test has no parameter {s.param} (it has {", ".join(sorted(out)) or "none"})')
        out[s.param] = _typed(s, out[s.param])
    return out


# --- values ---

def word(v) -> str:
    """A value as natemu's `--set KEY=VALUE` takes it."""
    if isinstance(v, bool): return 'true' if v else 'false'
    if isinstance(v, (list, tuple)): return ','.join(word(x) for x in v)
    return str(v)


def _typed(s: Set, old):
    """The value of `s`, in the type of the value it replaces where the command line left that open."""
    if isinstance(old, str) and not isinstance(s.value, str): return s.text
    if isinstance(old, list) and not isinstance(s.value, list): return [x for x in s.text.split(',') if x]
    if isinstance(old, bool) and s.text in ('on', 'off'): return s.text == 'on'
    return s.value


def flat(table: dict, prefix: str = '') -> dict[str, object]:
    """The table's values by dotted key; an array (`[[disk]]`) is one value."""
    out = {}
    for k, v in table.items():
        if isinstance(v, dict) and v: out.update(flat(v, f'{prefix}{k}.'))
        else: out[prefix + k] = v
    return out


# --- a natemu's settings ---

def for_case(suite, spec: dict, variant, placement: dict, defaults: dict | None = None) -> tuple[dict, dict] | None:
    """A case's launch table before rendering (the framework's `defaults`, the suite's, the case's, the placement's dotted
    keys) and its fixed keys, each with what fixes it. None when neither the suite nor the case has a table: it starts
    no natemu from one. Placement settings with no table, or on a key the case sets itself, are refused: the variant
    would run without them."""
    own = spec.get('launch') or {}
    if not suite.launch and not own:
        if placement: raise LaunchError(f'the variant needs {", ".join(sorted(placement))} but the case has no launch table')
        return None
    merge = launchfile.merge
    table = merge(merge(merge(launchfile.DEFAULT, defaults or {}), suite.launch), own)
    if clash := sorted(k for k in placement if launchfile._has(table, k)):
        raise LaunchError(f'the variant sets {", ".join(clash)}, which the launch table sets too')
    matrix = set(launchfile.matrix_values(variant)) if variant else set()
    fixed = {k: 'variant' for k, v in flat(table).items() if launchfile.placeholders(v) & matrix}
    return merge(table, launchfile._nest(placement)), fixed | dict.fromkeys(placement, 'placement')


def apply(table: dict, words=(), final: bool = True) -> list[str]:
    """Puts the run's `--set` on `table`; returns `words` (the test's own `--set KEY=VALUE` for this natemu, over the table)
    without those the run's replace. A `--set` for a device the table lacks is refused; with `final` false it is left for
    the VM's start, because the driver may add the device."""
    lf = LaunchFile(table)
    mine = [s for s in RUN if s.param is None]
    if not mine: return list(words)
    for s in mine:
        try: lf.set(s.key, _typed(s, lf.get(s.key)))
        except KeyError:
            if final: raise SettingsError(f'--set {s}: the launch has no such device') from None
        except (AttributeError, TypeError): raise SettingsError(f'--set {s}: a part of {s.key} is already a single value') from None
    keys = {s.key for s in mine}
    return [w for kv in words[1::2] if kv.split('=', 1)[0] not in keys for w in ('--set', kv)]


def over(words=()) -> list[str]:
    """A test's own `--set KEY=VALUE` words with the run's `--set` over them."""
    return [*apply({}, words, final=False), *(w for s in RUN if s.param is None for w in ('--set', f'{s.key}={word(s.value)}'))]


def error(table: dict, fixed: dict, final: bool = True) -> str | None:
    """Why the rendered `table` cannot take the run's `--set`, found before anything starts, or None. Changes `table`."""
    lf = LaunchFile(table)
    for s in RUN:
        old = lf.get(s.key)
        if word(old) == word(_typed(s, old)): continue
        for k, by in fixed.items():
            if k == s.key or k.startswith(s.key + '.') or s.key.startswith(k + '.'):
                return f'--set {s}: {k} = {word(lf.get(k))} is fixed by the {by}'
    try: apply(table, final=final)
    except SettingsError as e: return str(e)
    return None
