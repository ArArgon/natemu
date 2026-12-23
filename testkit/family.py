"""Test families (spec R3): `tests/<family>/family.toml` declares inputs, suites, variants, claims and the paths it
covers; a family's `rules.py` decides which cases apply to a variant (R2.13); the family's `tests.lock` holds hashes.

    [family]
    name = "fp"
    covers = ["crates/runtime/src/**/fp*"]
    [input.i8]
    generator = "tools/reference/gen_i8.py"
    args = ["--seed", "20261030", "--random", "60"]
    sources = ["tools/reference/gen_slice1.py"]        # repo files the generator imports (fingerprinted)
    [[suite]]
    name = "i8"
    kind = "deterministic"                             # deterministic | judged | bench | units
    harness = "programs"                               # a testkit.harness module, or "file.py:Class" in this folder
    input = "i8"
    reference = "qemu"                                 # qemu | x86 (seeding only)
    matrix = { "engine.fp" = ["fast", "accurate"], "host.afp" = [true, false] }
    needs = { cores = 1 }                              # cores, exclusive + why, perf, mixed
    uses = ["nasm"]                                    # tools, builds, inputs, downloads (testkit.uses); a case adds its own
    smoke = ["i8-forms-000"]                           # or true: every case
    batch = 64

A test written as a driver (testkit/driver.py) names its class instead of a harness and a kind; its checks are in checks.lock:

    [[suite]]
    name = "slice1"
    driver = "slice1_faults:Slice1Faults"              # MODULE:CLASS, a module of this folder
    matrix = { "param.max_block" = [0, 1] }            # `param.x` sets a parameter
    params = { ... }                                   # the driver's Params; a case's own are merged over them
    timeout = 3600                                     # seconds one group may take
    batch = 500                                        # groups per worker process
    [suite.launch]                                     # natemu's launch table (testkit.launchfile)
    machine = { vcpus = 1 }
    [suite.cases.<name>.launch]                        # merged over the suite's
    [suite.cases.<name>]                               # DRIVER_CASE says which keys
    smoke = 32                                         # that many checks spread over the list, or true
    why_long = "..."                                   # what the time buys, once recorded at over 100 s
"""
import dataclasses
import functools
import importlib
import importlib.util
import itertools
import pathlib
import re
import tomllib
from typing import Callable

from testkit import paths


class FamilyError(Exception):
    pass


@dataclasses.dataclass(frozen=True)
class Needs:
    cores: int = 1
    exclusive: bool = False
    why: str = ''
    perf: bool = False
    # with `perf` and more cores than the Mac has performance cores: take the whole machine instead (vCPU threads then run on
    # efficiency cores too). Never on an M1, whose efficiency cores have no TSO: there the claim stays unsatisfiable.
    mixed: bool = False


@dataclasses.dataclass
class InputDecl:
    name: str
    generator: str | None = None
    args: list = dataclasses.field(default_factory=list)
    sources: list = dataclasses.field(default_factory=list)


@dataclasses.dataclass
class Suite:
    name: str
    kind: str
    harness: str
    input: str | None = None
    reference: str | None = None
    matrix: dict = dataclasses.field(default_factory=dict)
    needs: Needs = Needs()
    uses: list = dataclasses.field(default_factory=list)       # tools, builds, inputs, downloads (testkit.uses); a case adds its own
    smoke: object = False
    batch: int = 1
    judge: str | None = None
    params: dict = dataclasses.field(default_factory=dict)
    driver: str = ''            # MODULE:CLASS (testkit/driver.py); then `harness` is 'driver'
    timeout: float = 3600       # driver suites: seconds one group may take
    rerun: str = ''             # why a failed case runs once more, and the work that tracks it (testkit/flaky.py)
    launch: dict = dataclasses.field(default_factory=dict)     # [suite.launch]: natemu's launch table (testkit.launchfile)
    extra: dict = dataclasses.field(default_factory=dict)


@dataclasses.dataclass
class Family:
    name: str
    dir: pathlib.Path
    covers: list
    rules: Callable | None
    suites: list
    inputs: dict
    raw: dict

    def suite(self, name: str) -> Suite:
        return next(s for s in self.suites if s.name == name)


@dataclasses.dataclass(frozen=True)
class Variant:
    params: tuple           # ((key, value), ...) sorted by key

    @property
    def id(self) -> str:
        return ','.join(sorted(f'{k.rsplit(".", 1)[-1]}={v}' for k, v in self.params))

    def get(self, key, default=None):
        return dict(self.params).get(key, default)


SUITE_KEYS = {f.name for f in dataclasses.fields(Suite)} - {'extra', 'needs'}
KINDS = {'deterministic', 'judged', 'bench', 'units'}
# What a driver's case may say, and what its suite may beside the fields of Suite: a misspelled key must not pass unread.
DRIVER_CASE = {'uses', 'params', 'smoke', 'needs', 'launch', 'timeout', 'rerun', 'why_long', 'control', 'seed_only', 'driver'}
DRIVER_SUITE = SUITE_KEYS - {'harness', 'input', 'reference', 'judge'} | {'needs', 'tier', 'cases'}


def _load_module(path: pathlib.Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod)
    return mod


def driver_suite(path, s: dict) -> dict:
    """The suite, checked: every key known, `smoke` and `why_long` of the right kind."""
    where = f'{path}: suite {s.get("name")}'
    if not re.fullmatch(r'\w+:\w+', s['driver']): raise FamilyError(f'{where}: driver = "MODULE:CLASS"')
    if s.get('kind', 'judged') not in ('judged', 'bench'): raise FamilyError(f'{where}: a driver\'s kind is judged or bench')
    if bad := set(s) - DRIVER_SUITE: raise FamilyError(f'{where}: unknown {sorted(bad)}')
    if not s.get('cases'): raise FamilyError(f'{where}: no cases')
    for c, t in s['cases'].items():
        if bad := set(t) - DRIVER_CASE: raise FamilyError(f'{where}: case {c}: unknown {sorted(bad)}')
        if 'driver' in t and not re.fullmatch(r'\w+:\w+', t['driver']): raise FamilyError(f'{where}: case {c}: driver = "MODULE:CLASS"')
        k = t.get('smoke', s.get('smoke', False))
        if not (isinstance(k, bool) or isinstance(k, int) and k > 0):
            raise FamilyError(f'{where}: case {c}: smoke is a count or true')
        if 'why_long' in t and not str(t['why_long']).strip(): raise FamilyError(f'{where}: case {c}: why_long = "what the time buys"')
    return s


@functools.cache
def load(path: pathlib.Path) -> Family:
    path = pathlib.Path(path)
    d = tomllib.loads(path.read_text())
    fam = d.get('family', {})
    name = fam.get('name') or path.parent.name
    suites = []
    for s in d.get('suite', []):
        if 'driver' in s: s = {'kind': 'judged', 'harness': 'driver', **driver_suite(path, s)}
        needs = dict(s.get('needs', {}))
        if needs.get('exclusive') and not needs.get('why'):
            raise FamilyError(f'{path}: suite {s.get("name")}: exclusive needs a why')
        if s.get('kind') not in KINDS: raise FamilyError(f'{path}: suite {s.get("name")}: kind must be one of {sorted(KINDS)}')
        for where, t in ((s.get('name'), s), *((f'{s.get("name")}/{c}', t) for c, t in s.get('cases', {}).items())):
            if 'rerun' in t and not (isinstance(t['rerun'], str) and t['rerun'].strip()):
                raise FamilyError(f'{path}: {where}: rerun = "<the reason, and the work that tracks it>"')
        known = {k: v for k, v in s.items() if k in SUITE_KEYS}
        suites.append(Suite(**known, needs=Needs(**needs), extra={k: v for k, v in s.items() if k not in SUITE_KEYS | {'needs'}}))
    rules = None
    rf = path.parent / fam.get('rules', 'rules.py')
    if rf.exists(): rules = getattr(_load_module(rf, f'testkit_rules_{name}'), 'applies', None)
    inputs = {k: InputDecl(name=k, **v) for k, v in d.get('input', {}).items()}
    return Family(name, path.parent, fam.get('covers', []), rules, suites, inputs, d)


def families(root: pathlib.Path | None = None) -> list[Family]:
    root = root or paths.repo_root() / 'tests'
    return [load(p) for p in sorted(root.glob('*/family.toml'))]


def expand(suite: Suite) -> list[Variant]:
    keys = sorted(suite.matrix)
    vs = [Variant(tuple(zip(keys, combo))) for combo in itertools.product(*(suite.matrix[k] for k in keys))]
    return sorted(vs, key=lambda v: v.id) or [Variant(())]


@functools.cache
def features() -> dict:
    f = paths.repo_root() / 'tests' / 'features.toml'
    return tomllib.loads(f.read_text()).get('feature', {}) if f.exists() else {}


@dataclasses.dataclass(frozen=True)
class Placement:
    runnable: bool
    settings: tuple = ()        # ((natemu key, value), ...) that hide features: every natemu the variant starts gets them
    met: tuple = ()             # ((feature, 'real' | 'hidden'), ...)
    reason: str = ''

    def natemu_settings(self) -> dict:
        """The settings as a dict of natemu keys (lists as lists), for a launch table or `--set`."""
        return {k: list(v) if isinstance(v, tuple) else v for k, v in self.settings}


def placement(variant: Variant, host, require_real: frozenset = frozenset()) -> Placement:
    """Can this machine run the variant (R5.3, R5.4a)? A machine that has a feature runs the variants that need it
    absent by hiding it, if the feature can be hidden and the requester did not ask for real absence."""
    settings, met = {}, {}
    for key, need in variant.params:
        if not key.startswith('host.'): continue
        feat = key[5:]
        decl = features().get(feat, {})
        have = host.features.get(decl.get('detect', feat), False)
        if need and not have:
            return Placement(False, reason=f'needs {feat}')
        if need or not have:
            met[feat] = 'real'; continue
        if feat in require_real or not decl.get('hide'):
            return Placement(False, reason=f'needs {feat} absent (real)')
        for k, v in decl['hide'].items():         # several hidden features add to one list key
            settings[k] = tuple(sorted({*settings.get(k, ()), *v})) if isinstance(v, list) else v
        met[feat] = 'hidden'
    return Placement(True, tuple(sorted(settings.items())), tuple(sorted(met.items())))


def harness_for(fam: Family, suite: Suite):
    """The suite's harness object: `testkit.harness.<name>`'s HARNESS, or `file.py:Name` in the family folder."""
    if ':' in suite.harness:
        f, cls = suite.harness.split(':')
        return getattr(_load_module(fam.dir / f, f'testkit_h_{fam.name}_{f[:-3]}'), cls)()
    return importlib.import_module(f'testkit.harness.{suite.harness}').HARNESS
