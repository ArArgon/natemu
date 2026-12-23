"""What a case needs from outside its test (docs/dev/testing.md, "What a case uses"): `uses = [...]` of its suite and of the
case itself in family.toml. A name is one of

    a tool       [tool.NAME] in tests/resources.toml: a program or library this Mac must have; checked, never installed
    a build      testkit.artifacts.RESOLVERS: natemu, fexc, hooks, perf-runtime, ...
    an input     testkit.inputs.RESOLVERS
    a download   [resource.NAME] in tests/resources.toml

Builds, inputs and downloads are prepared before any test starts (testkit.prepare). Tools are checked before that, on
every run, also when everything they would make is cached: `missing_tools` covers what the cases name and what makes the
things they need (`used_by` of the tool)."""
import functools
import glob
import shutil
import tomllib

from testkit import artifacts, inputs, paths, resources
from testkit.family import FamilyError
from testkit.harness import Requirement


@functools.cache
def tools() -> dict:
    """[tool.NAME]: brew = "FORMULA" or install = "how to"; programs = names on PATH, files = paths (globs), each entry
    one name or a list of which one must exist; used_by = the builds and inputs it makes."""
    f = paths.repo_root() / 'tests' / 'resources.toml'
    return tomllib.loads(f.read_text()).get('tool', {}) if f.exists() else {}


def declared(suite, case: str) -> list[str]:
    """The names in the `uses` of `case` and of its suite."""
    return list(dict.fromkeys([*suite.uses, *suite.extra.get('cases', {}).get(case, {}).get('uses', [])]))


def requirement(name: str) -> Requirement | None:
    """What preparation makes for `name`; None for a tool. A name nothing declares is an error in family.toml."""
    if name in tools(): return None
    if name in artifacts.RESOLVERS: return Requirement('artifact', name)
    if name in inputs.RESOLVERS: return Requirement('input', name)
    if name in resources.declarations(): return Requirement('resource', name)
    raise FamilyError(f'uses {name!r}: no such tool ([tool] in tests/resources.toml), build (testkit/artifacts.py), '
                      f'input (testkit/inputs.py) or download ([resource] in tests/resources.toml)')


def check_names(fam) -> None:
    """Every name in the family's `uses` is declared somewhere (FamilyError, at collection)."""
    for s in fam.suites:
        for owner, names in [(s.name, s.uses), *((f'{s.name}/{c}', spec.get('uses', [])) for c, spec in s.extra.get('cases', {}).items())]:
            if not isinstance(names, list): raise FamilyError(f'{fam.name}: {owner}: uses is a list of names')
            for n in names:
                try: requirement(n)
                except FamilyError as e: raise FamilyError(f'{fam.name}: {owner}: {e}') from None


class _Resolver:
    @staticmethod
    def resolve(req) -> list:
        if req.kind == 'resource': return [resources.fetch(req.name)]
        if req.kind == 'input': return [inputs.RESOLVERS[req.name]()]
        return artifacts.resolve(req.name)


def requirements(item) -> list[tuple[Requirement, object]]:
    """Everything preparation makes for `item`, each with what resolves it: its harness's own requirements and its `uses`."""
    h = item.harness
    own = [(r, h) for r in h.requirements(item.fam, item.suite, item.variant)] if hasattr(h, 'requirements') else []
    return own + [(r, _Resolver) for n in declared(item.suite, item.case) if (r := requirement(n)) and r not in dict(own)]


def absent(decl: dict) -> str | None:
    """What of a tool this Mac lacks, or None."""
    for key, there in (('programs', shutil.which), ('files', glob.glob)):
        for places in decl.get(key, []):
            places = [places] if isinstance(places, str) else places
            if not any(there(p) for p in places): return f'no {" or ".join(places)}' + (' on PATH' if key == 'programs' else '')
    return None


def needed_by(items) -> dict:
    """tool -> the ids of the items that need it."""
    makes = {}                                      # a build or an input -> the tools that make it
    for t, d in tools().items():
        for n in d.get('used_by', []): makes.setdefault(n, []).append(t)
    for n, ts in makes.items():                     # amd64 builds sent to an x86 machine need no container here
        if 'container' in ts and (artifacts.bench_builder() if n == 'bench-image' else artifacts.container_builder()) != 'local':
            ts.remove('container')
    out, reqs = {}, {}
    for it in items:
        key = (it.fam.name, it.suite.name, it.variant.id, tuple(declared(it.suite, it.case)))
        if key not in reqs:
            names = {n for n in key[3] if n in tools()}
            for r, _ in requirements(it): names |= {*makes.get(r.name, []), *makes.get(r.kind, [])}
            reqs[key] = names
        for t in reqs[key]: out.setdefault(t, []).append(it.nodeid)
    return out


def missing_tools(items) -> str | None:
    """One message naming every tool the items need that this Mac lacks, how to install it and which cases need it; None
    when nothing is missing."""
    gone = [(t, why, ids) for t, ids in sorted(needed_by(items).items()) if (why := absent(tools()[t]))]
    if not gone: return None
    lines = [f'{len(gone)} tool(s) missing on this Mac: nothing was started.']
    for t, why, ids in gone:
        short = sorted({i.split('::', 1)[-1] for i in ids})
        lines.append(f'  {t}: {why}\n      install: {install(tools()[t])}\n      needed by {len(ids)} case(s): '
                     + ', '.join(short[:8]) + (f', ... and {len(short) - 8} more' if len(short) > 8 else ''))
    brew = [tools()[t]['brew'] for t, _, _ in gone if 'brew' in tools()[t]]
    if brew: lines.append('All from Homebrew at once: brew install ' + ' '.join(sorted(set(brew))))
    if brew and not shutil.which('brew'):
        lines.append('Homebrew is not on PATH (a non-interactive ssh?): eval "$(/opt/homebrew/bin/brew shellenv)"')
    return '\n'.join(lines)


def install(decl: dict) -> str:
    return f'brew install {decl["brew"]}' if 'brew' in decl else decl['install']
