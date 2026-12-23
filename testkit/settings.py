"""The settings of every natemu a test starts: one resolver for all harnesses (docs/dev/testing.md, "Settings").

Later wins:

    1 framework   the framework's defaults (its compile cache; the benchmarks' platform devices off)
    2 suite, 3 case   `launch` in family.toml
    4 vm          test code: `LaunchFile.set`, the `sets` words of one natemu or natemu-host
    5 --set       `run --set KEY=VALUE` (`param.NAME` is a test's parameter)

The variant (the matrix) and the placement (a hidden host feature) are fixed: no `--set` changes them.

A case's settings are a `Case`. The harness writes it as the case's launch file; what a script needs to resolve again
for each VM (layer 4 is known only then) goes into `<launch>.settings.json` beside it. `LaunchFile`, `Natemu` and
`program_harness` read that file, so a script needs to know nothing. Each VM adds a line to `<run>/settings.jsonl`:
what the test and `--set` gave it, and what natemu said is in effect (its `natemu-settings:` line).
"""
import copy
import dataclasses
import itertools
import json
import os
import pathlib
import re
import tomllib

from testkit import launchfile
from testkit.launchfile import LaunchError, LaunchFile

FRAMEWORK, SUITE, CASE, VM, SET = 'framework', 'suite', 'case', 'vm', '--set'
FIXED = ('variant', 'placement')
SEEDING = ('TESTKIT_SEED_ANSWERS', 'TESTKIT_SEED_FAILURES')      # runs that record answers


MOVED = {'TESTKIT_PART_ARGS': 'param.part_args', 'TESTKIT_SAMPLE_US': 'param.sample_us',
         'TESTKIT_BENCH_VCPUS': 'machine.vcpus'}            # variables that were options


class SettingsError(LaunchError):
    """A setting that cannot be applied as asked."""


# --- what a run asks for ---

@dataclasses.dataclass(frozen=True)
class Set:
    key: str
    value: object
    text: str = ''              # VALUE as written on the command line

    def __str__(self):
        return f'{self.key}={self.text or word(self.value)}'


@dataclasses.dataclass(frozen=True)
class Run:
    """What `--set` asks of every case of this run."""
    sets: tuple = ()

    def words(self) -> list[str]:
        """The options again. A run with any of them is not one as shipped: its results stand for no other run's."""
        return [f'--set={s}' for s in self.sets]

    def given(self) -> list:
        """What configure() takes to ask the same in another process."""
        return [str(s) for s in self.sets]


RUN = Run()                     # this process's run (configure())


def word(v) -> str:
    """A value as natemu's `--set KEY=VALUE` takes it."""
    if isinstance(v, bool): return 'true' if v else 'false'
    if isinstance(v, (list, tuple)): return ','.join(word(x) for x in v)
    return str(v)


def parse_set(arg: str) -> Set:
    """`KEY=VALUE`. VALUE is written as in a launch file (`true`, `4`, `["a", "b"]`); anything
    that is no TOML boolean, number, string or list is text (`2G`, `accurate`)."""
    key, eq, text = arg.partition('=')
    if not eq or not re.fullmatch(r'[\w-]+(\.[\w-]+)+', key): raise SettingsError(f'--set {arg}: expected KEY=VALUE')
    try: value = tomllib.loads(f'v = {text}')['v']
    except tomllib.TOMLDecodeError: value = text
    if not isinstance(value, (bool, int, float, str, list)): value = text
    return Set(key, value, text)


def refuse(gate: bool, recording: bool = False) -> None:
    """The gate and runs that record answers take no `--set`: they run what ships."""
    if gate: raise SettingsError('the gate runs every test as shipped: no --set')
    if recording or any(os.environ.get(v) for v in SEEDING):
        raise SettingsError('answers are recorded with the shipped settings: no --set')


def asks(args) -> bool:
    return any(a.split('=')[0] == '--set' for a in args)


def configure(sets, gate: bool = False) -> Run:
    """This process's run from its options."""
    global RUN
    for old, new in MOVED.items():
        if old in os.environ: raise SettingsError(f'{old} is gone: run --set {new}=... (docs/dev/testing.md, "Settings")')
    if sets: refuse(gate)
    parsed = tuple(parse_set(s) for s in sets or ())
    keys = [s.key for s in parsed]
    if twice := sorted({k for k in keys if keys.count(k) > 1}): raise SettingsError(f'--set gives {twice[0]} twice')
    RUN = Run(parsed)
    return RUN


def params(known: dict) -> dict:
    """`known` (a case's parameters and their values) with the run's `--set param.NAME=VALUE`."""
    out = dict(known)
    for s in RUN.sets:
        if not s.key.startswith('param.'): continue
        name = s.key.removeprefix('param.')
        if name not in out: raise SettingsError(f'--set {s}: this test has no parameter {name} (it has {", ".join(sorted(out)) or "none"})')
        out[name] = _typed(s, out[name])
    return out


# --- values ---

def _typed(s: Set, old):
    """The value of `s`, in the type of the value it replaces where the command line left that open."""
    if s.text and isinstance(old, str): return s.value if isinstance(s.value, str) else s.text
    if s.text and isinstance(old, list) and not isinstance(s.value, list): return [x for x in s.text.split(',') if x]
    if s.text in ('on', 'off') and isinstance(old, bool): return s.text == 'on'
    return s.value


def same(a, b) -> bool:
    if isinstance(a, bool) or isinstance(b, bool) or not isinstance(a, (int, float)) or not isinstance(b, (int, float)):
        return word(a) == word(b)
    return a == b


def flat(table: dict, prefix: str = '') -> dict[str, object]:
    """The table's values by dotted key; an array (`[[disk]]`) is one value."""
    out = {}
    for k, v in table.items():
        if isinstance(v, dict) and v: out.update(flat(v, f'{prefix}{k}.'))
        else: out[prefix + k] = v
    return out


def _related(a: str, b: str) -> bool:
    return a == b or a.startswith(b + '.') or b.startswith(a + '.')


def _pop(table: dict, key: str) -> None:
    *path, last = key.split('.')
    for p in path:
        table = table.get(p)
        if not isinstance(table, dict): return
    table.pop(last, None)


# --- a case's settings ---

@dataclasses.dataclass
class Resolved:
    """One natemu's settings: the launch table, the `--set` words of the test still to pass, each key's layer."""
    table: dict
    words: list
    owner: dict
    asked: dict                 # key -> value --set gave
    beaten: dict                # key -> [value, layer] that --set replaced


@dataclasses.dataclass
class Case:
    base: dict                  # layers 1 to 3, the variant and the placement (and 4, once a script changed something)
    owner: dict                 # dotted key -> layer
    sets: tuple = ()
    case: str = ''              # the test's node id
    log: str | None = None      # <run>/settings.jsonl

    @classmethod
    def of(cls, base: dict, owner: dict, case: str = '', log=None) -> 'Case':
        """`base` with this run's `--set`. Keys `owner` does not name are the framework's."""
        return cls(base, {k: owner.get(k, FRAMEWORK) for k in flat(base)},
                   tuple(s for s in RUN.sets if not s.key.startswith('param.')), case, str(log) if log else None)

    @property
    def changed(self) -> bool:
        """A `--set` applies: otherwise the table is exactly what the test and the framework wrote."""
        return bool(self.sets)

    def render(self, values: dict, matrix: dict) -> 'Case':
        return dataclasses.replace(self, base=launchfile.render(self.base, values, matrix))

    def resolve(self, vm: str | None = None, words=()) -> Resolved:
        """The settings of the VM named `vm` with the test's `--set` words, or (None) of the case's launch file: there a
        `--set` for a device the script adds later waits for the VM."""
        table, owner = LaunchFile(copy.deepcopy(self.base)), dict(self.owner)
        r = Resolved(table.table, list(words), owner, {}, {})
        if not self.changed: return r
        texts = dict(w.split('=', 1) for w in words[1::2])

        def device_missing(key):
            kind, ident, *field = key.split('.')
            return kind in LaunchFile.ARRAYS and bool(field) and not any(e.get('id') == ident for e in table.table.get(kind, []))

        def given(key):
            """(key, value, layer) of everything set at, under or above `key`."""
            for k, layer in owner.items():
                if k in LaunchFile.ARRAYS and k != key:
                    if key.startswith(k + '.') and (v := table.get(key)) is not None: yield key, v, layer
                elif _related(k, key): yield k, table.get(k), layer
            for k, v in texts.items():
                if _related(k, key): yield k, v, VM

        def put(s):
            for k in [k for k in texts if _related(k, s.key)]:
                if k != s.key: raise SettingsError(f'{s}: the test gives {k} as a whole')
                del texts[k]
            value = _typed(s, table.get(s.key))
            try: table.set(s.key, value)
            except (AttributeError, TypeError): raise SettingsError(f'{s}: a part of {s.key} is already a single value') from None
            for k in [k for k in owner if k not in LaunchFile.ARRAYS and _related(k, s.key)]: del owner[k]
            owner[s.key] = SET
            r.asked[s.key] = value

        for s in self.sets:
            if device_missing(s.key):
                if vm is None: continue
                raise SettingsError(f'--set {s}: the launch has no such device')
            for k, v, layer in list(given(s.key)):
                if k == s.key and same(v, _typed(s, v)): continue
                if layer in FIXED: raise SettingsError(f'--set {s}: {k} = {word(v)} is fixed by the {layer}')
                if layer in (SUITE, CASE, VM): r.beaten[k] = [word(v), layer]
            put(s)
        r.words = [w for k, v in texts.items() for w in ('--set', f'{k}={v}')]
        return r

    def with_test(self, loaded: dict, table: dict, asked: set) -> 'Case':
        """This case after a script turned the launch it `loaded` into `table`, setting the keys `asked` (layer 4)."""
        before, after = flat(loaded), flat(table)
        gone = [k for k in before if k not in after]
        keys = [k for k in after if k not in before or after[k] != before[k] or
                any(_related(k, a) and k not in LaunchFile.ARRAYS for a in asked)]
        if not self.changed: base = copy.deepcopy(table)
        else:
            base = copy.deepcopy(self.base)
            for k in gone: _pop(base, k)
            for k in keys: LaunchFile(base).set(k, copy.deepcopy(after[k]))
        owner = {k: v for k, v in self.owner.items() if k not in gone}
        return dataclasses.replace(self, base=base, owner={**owner, **{k: VM for k in keys}})

    # --- files ---

    def save(self, path, table: dict | None = None) -> pathlib.Path:
        """The case's launch file at `path` (`table`: exactly this one), with what a VM needs to resolve again beside it."""
        out = launchfile.write(self.resolve().table if table is None else table, path)
        d = dict(dataclasses.asdict(self), base=launchfile._plain(self.base))
        _beside(out).write_text(json.dumps(d))
        return out

    @classmethod
    def beside(cls, path) -> 'Case | None':
        """The case whose launch file is `path`; None for a file the framework did not write."""
        try: d = json.loads(_beside(path).read_text())
        except FileNotFoundError: return None
        return cls(**dict(d, sets=tuple(Set(**s) for s in d['sets'])))

    # --- one VM ---

    def start(self, vm: str, words=()) -> tuple[Resolved, dict]:
        """The settings of the VM about to start, and its record (confirm() completes it)."""
        r = self.resolve(vm, words)
        texts = dict(w.split('=', 1) for w in r.words[1::2])
        table = LaunchFile(r.table)
        layers = {k: [word(launchfile._plain(table.get(k))), layer] for k, layer in r.owner.items() if layer in (VM, SET)}
        layers.update({k: [v, SET if k in r.asked else VM] for k, v in texts.items()})
        rec = {'id': f'{os.getpid()}-{next(_COUNT)}', 'case': self.case, 'vm': vm, 'settings': layers}
        if self.changed:
            rec |= {'asked': {k: launchfile._plain(v) for k, v in r.asked.items()}, 'beaten': r.beaten}
        self._write(rec)
        return r, rec

    def confirm(self, rec: dict, text: str) -> None:
        """Complete the VM's record from what it printed (`text`: its standard error and, for run-program, its report)."""
        if 'effective' in rec: return
        rec['effective'] = effective(text)
        if rec.get('asked'):
            rec['not_in_effect'], rec['unconfirmed'] = compare(rec['asked'], rec['effective'], unused(text))
        self._write(rec)

    def _write(self, rec: dict) -> None:
        if not self.log: return
        with open(self.log, 'a') as f: f.write(json.dumps(rec) + '\n')


_COUNT = itertools.count()


def _beside(path) -> pathlib.Path:
    return pathlib.Path(path).with_suffix('.settings.json')


def for_case(suite, spec: dict, variant, placement: dict, defaults: dict | None = None, case: str = '', log=None) -> Case | None:
    """A case's settings before rendering: the framework's `defaults`, the suite's launch table, the case's, then the
    placement's (dotted keys). None when neither the suite nor the case has a table: it starts no natemu from one.
    Placement settings with no table, or on a key the case sets itself, are refused: the variant would run without them."""
    own = spec.get('launch') or {}
    if not suite.launch and not own:
        if placement: raise LaunchError(f'the variant needs {", ".join(sorted(placement))} but the case has no launch table')
        return None
    merge = launchfile.merge
    table = merge(merge(merge(launchfile.DEFAULT, defaults or {}), suite.launch), own)
    if clash := sorted(k for k in placement if launchfile._has(table, k)):
        raise LaunchError(f'the variant sets {", ".join(clash)}, which the launch table sets too')
    matrix = set(launchfile.matrix_values(variant)) if variant else set()
    layer = lambda k, v: 'variant' if launchfile.placeholders(v) & matrix else \
        CASE if launchfile._has(own, k) else SUITE if launchfile._has(suite.launch, k) else FRAMEWORK
    owner = {k: layer(k, v) for k, v in flat(table).items()} | {k: 'placement' for k in placement}
    return Case.of(merge(table, launchfile._nest(placement)), owner, case, log)


def error(case: Case | None, variant=None, names=()) -> str | None:
    """Why this case cannot run with the run's settings, found before anything starts, or None."""
    if case is None: return None
    try:
        matrix = launchfile.matrix_values(variant) if variant else {}
        case.render({n: '{' + n + '}' for n in (*names, 'compile_cache')}, matrix).resolve()
    except LaunchError as e: return str(e)
    return None


# --- what natemu says ---

def effective(text: str) -> dict | None:
    """The debug settings natemu runs with, from its `natemu-settings: {...}` line (those given or not the default)."""
    m = re.findall(r'^natemu-settings: (\{.*\})$', text, re.M)
    return json.loads(m[-1]) if m else None


def unused(text: str) -> list[str]:
    m = re.search(r'^natemu-host \S+: not used here: (.*)$', text, re.M)
    return m[1].split(', ') if m else []


def compare(asked: dict, now: dict | None, not_used: list) -> tuple[dict, list]:
    """({key: what natemu runs with instead}, [keys it said nothing about]). natemu changes only debug settings by itself
    and names each one it was given; any other key is in effect unless the program does not use it."""
    wrong, silent = {}, []
    for k, v in asked.items():
        if any(_related(k, u) for u in not_used): wrong[k] = 'no use of it'
        elif not k.startswith('debug.'): continue
        elif now is None or k not in now: silent.append(k)
        elif not same(now[k] if now[k] is not None else '', v): wrong[k] = word(now[k])
    return wrong, silent


# --- what a run reports ---

_READ: dict = {}                # log -> [offset, {case: {id: record}}]


def records(log, case: str) -> list[dict]:
    """The case's VMs so far, each with its last record."""
    offset, cases = _READ.setdefault(str(log), [0, {}])
    if pathlib.Path(log).exists():
        with open(log) as f:
            f.seek(offset)
            while (line := f.readline()).endswith('\n'):
                rec = json.loads(line); cases.setdefault(rec['case'], {})[rec['id']] = rec
                _READ[str(log)][0] = f.tell()
    return list(cases.get(case, {}).values())


def verdict(log, case: str, given=()) -> tuple[list[str], list[str]]:
    """(why the case fails, what to say about it) for a case that ran with `--set`. A `--set` that nothing shows to
    be in effect fails the case: it would pass for an experiment that never ran. `given`: the keys the harness itself passed
    to the test's command."""
    if not RUN.sets: return [], []
    vms, fails, notes = records(log, case), [], []
    if not vms:
        sets = [s for s in RUN.sets if not s.key.startswith('param.') and s.key not in given]
        why = "no natemu was seen to start from the case's launch: settings not confirmed"
        return [f'--set {s}: {why}' for s in sets], []
    for v in vms:
        by_set = lambda k: v['settings'].get(k, ['', ''])[1] == SET
        fails += [f'--set {k}={word(v["asked"][k])} is not in effect in {v["vm"]}: natemu has {now}' for k, now in v.get('not_in_effect', {}).items() if by_set(k)]
        notes += [f'--set {k} replaced the {layer}\'s {old}' for k, (old, layer) in v.get('beaten', {}).items()]
        fails += [f'--set {k} is not confirmed in {v["vm"]}: natemu did not say what it runs with'
                  for k in (v['unconfirmed'] if 'unconfirmed' in v else v.get('asked', {})) if by_set(k)]
    return list(dict.fromkeys(fails)), list(dict.fromkeys(notes))
