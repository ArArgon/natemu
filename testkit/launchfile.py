"""natemu launch files for test cases (docs/dev/testing.md, "A case's launch").

A family declares a launch table per suite and per case, in natemu's own format:

    [suite.launch]                  # every case of the suite
    machine = { vcpus = 1 }
    [suite.cases.boot.launch]       # this case: merged over the suite's, key by key; arrays (`[[disk]]`) replaced whole
    engine = { fp = "{fp}" }        # placeholders as in argv; exactly one matrix placeholder takes the parameter's type
    boot.kernel = { image = "{raw}/vmlinuz" }

The framework adds `engine.compile_cache = "{compile_cache}"` under them (a table may say "off"), then the placement's
settings (a hidden host feature), renders the placeholders and writes `{out}/launch.toml` before the case starts; the
case's argv gets its path as `{launch}`. A script edits run-time settings on that file (`LaunchFile`, below) and starts
natemu through `testkit.launch.Natemu`.
"""
import pathlib
import re

import tomllib

import tomli_w


class LaunchError(ValueError):
    """A launch table the framework cannot render for a case: reported on the case, before anything starts."""


DEFAULT = {'engine': {'compile_cache': '{compile_cache}'}}
_ONE = re.compile(r'\{(\w+)\}')


def merge(base: dict, over: dict) -> dict:
    """`over` merged into a copy of `base`: tables merge key by key, anything else (arrays included) is replaced."""
    out = dict(base)
    for k, v in over.items():
        out[k] = merge(out[k], v) if isinstance(v, dict) and isinstance(out.get(k), dict) else v
    return out


def placeholders(table) -> set[str]:
    """Every `{name}` the table's strings use."""
    if isinstance(table, dict): return set().union(*(placeholders(v) for v in table.values())) if table else set()
    if isinstance(table, list): return set().union(*(placeholders(v) for v in table)) if table else set()
    return set(_ONE.findall(table)) if isinstance(table, str) else set()


def render(table: dict, values: dict[str, object], matrix: dict[str, object]) -> dict:
    """The table with its placeholders filled: a string that is exactly one matrix placeholder takes the parameter's
    value and type; any other placeholder becomes text. An unknown placeholder raises LaunchError."""
    def one(s: str):
        m = _ONE.fullmatch(s)
        if m and m[1] in matrix: return matrix[m[1]]

        def sub(m):
            k = m[1]
            if k in values: return str(values[k])
            if k in matrix: return str(matrix[k])
            raise LaunchError(f'unknown placeholder {{{k}}} in the launch table')
        return _ONE.sub(sub, s)

    def walk(v):
        if isinstance(v, dict): return {k: walk(x) for k, x in v.items()}
        if isinstance(v, list): return [walk(x) for x in v]
        return one(v) if isinstance(v, str) else v
    return walk(table)


def matrix_values(variant) -> dict[str, object]:
    """The variant's parameters by the last segment of their key (`engine.fp` -> `fp`), as its id names them."""
    out, keys = {}, {}
    for key, value in variant.params:
        short = key.rsplit('.', 1)[-1]
        if short in out: raise LaunchError(f'matrix keys {keys[short]} and {key} both give the placeholder {{{short}}}')
        out[short], keys[short] = value, key
    return out


def _nest(dotted: dict) -> dict:
    out: dict = {}
    for key, value in dotted.items():
        *path, last = key.split('.')
        d = out
        for p in path: d = d.setdefault(p, {})
        d[last] = value
    return out


def _has(table: dict, key: str) -> bool:
    d = table
    for p in key.split('.'):
        if not isinstance(d, dict) or p not in d: return False
        d = d[p]
    return True


def case_launch(suite, spec: dict, placement_settings: dict) -> dict | None:
    """The case's launch table before rendering: the framework's default, the suite's table, the case's, then the
    placement's settings (dotted keys). None when neither the suite nor the case has a table. Placement settings with no
    table, or on a key the case sets itself, raise LaunchError: the variant would otherwise run without them."""
    own = spec.get('launch') or {}
    if not suite.launch and not own:
        if placement_settings:
            raise LaunchError(f'the variant needs {", ".join(sorted(placement_settings))} but the case has no launch table')
        return None
    table = merge(merge(DEFAULT, suite.launch), own)
    if clash := sorted(k for k in placement_settings if _has(table, k)):
        raise LaunchError(f'the variant sets {", ".join(clash)}, which the launch table sets too')
    return merge(table, _nest(placement_settings))


def collection_error(suite, spec: dict, variant, settings: dict, names: set[str], argv_uses_launch: bool) -> str | None:
    """Why the case's launch cannot be rendered (`names`: the placeholders its harness fills), or None."""
    try:
        table = case_launch(suite, spec, settings)
        if table is None:
            return 'the argv uses {launch} but the case has no launch table' if argv_uses_launch else None
        matrix = matrix_values(variant)
        if unknown := sorted(placeholders(table) - set(names) - {'compile_cache'} - set(matrix)):
            return f'unknown placeholder {{{unknown[0]}}} in the launch table'
    except LaunchError as e:
        return str(e)
    return None


def _plain(v):
    if isinstance(v, dict): return {k: _plain(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)): return [_plain(x) for x in v]
    return str(v) if isinstance(v, pathlib.PurePath) else v


def write(table: dict, out: pathlib.Path) -> pathlib.Path:
    """The table as TOML at `out` (paths written as text)."""
    out = pathlib.Path(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(tomli_w.dumps(_plain(table)))
    return out


class LaunchFile:
    """A launch file a script edits before starting natemu: `set` run-time settings (dotted keys; `disk.<id>.<field>`
    addresses the `[[disk]]` (or `[[nic]]`, `[[rng]]`, `[[console]]`) entry with that id), then `save` next to the
    framework's file. A script never builds a launch from nothing."""
    ARRAYS = ('disk', 'nic', 'rng', 'console')

    def __init__(self, table: dict | None = None):
        self.table = table if table is not None else {}

    @classmethod
    def load(cls, path) -> 'LaunchFile':
        return cls(tomllib.loads(pathlib.Path(path).read_text()))

    def _entry(self, kind: str, ident: str) -> dict:
        for e in self.table.get(kind, []):
            if e.get('id') == ident: return e
        raise KeyError(f'the launch file has no [[{kind}]] with id = "{ident}"')

    def get(self, key: str, default=None):
        parts = key.split('.')
        if parts[0] in self.ARRAYS and len(parts) > 2:
            try: d = self._entry(parts[0], parts[1])
            except KeyError: return default
            parts = parts[2:]
        else:
            d = self.table
        for p in parts:
            if not isinstance(d, dict) or p not in d: return default
            d = d[p]
        return d

    def set(self, key: str, value) -> 'LaunchFile':
        parts = key.split('.')
        if parts[0] in self.ARRAYS and len(parts) > 2:
            d, parts = self._entry(parts[0], parts[1]), parts[2:]
        else:
            d = self.table
        for p in parts[:-1]: d = d.setdefault(p, {})
        d[parts[-1]] = value
        return self

    def save(self, path) -> pathlib.Path:
        return write(self.table, path)
