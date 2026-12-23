"""What `run`, `submit` and `prepare` settle before a run starts: their help, and a selection that matches nothing.

A mistyped test id, path or -k is refused at once, with the closest names that exist: before, `submit` printed an id and
the mistake showed only in the run's log. The check is pytest's own collection (about 2 s for everything), so it agrees
with what the run would select; it queues and builds nothing."""
import argparse
import difflib
import os
import re
import subprocess
import sys
import types

from testkit import paths

PYTEST_OPTIONS = """pytest's options pass through; the ones used here:
  PATH or NODE_ID   a family folder, or one test (tests/fp/family.toml::i8/NAME[VARIANT])
  -k EXPRESSION     tests whose name matches
  -x, -v            stop at the first failure; one line per test
all of them: tools/natemu-test -m pytest --help"""


def options_help() -> str:
    """natemu's own options (read from the plugin that declares them), then pytest's."""
    from testkit import plugin
    ap = argparse.ArgumentParser(prog='natemu-test run|submit|prepare', add_help=False, usage=argparse.SUPPRESS)
    g = ap.add_argument_group("natemu's options (run, submit, prepare)")
    plugin.pytest_addoption(types.SimpleNamespace(getgroup=lambda name: types.SimpleNamespace(addoption=g.add_argument)))
    return ap.format_help().strip() + '\n\n' + PYTEST_OPTIONS


def wants_help(args) -> bool:
    if '-h' not in args and '--help' not in args: return False
    print(options_help())
    return True


def collect(args) -> subprocess.CompletedProcess:
    root = paths.repo_root()
    env = {k: v for k, v in os.environ.items() if k != 'TESTKIT_RUN_DIR'}
    return subprocess.run([sys.executable, '-m', 'pytest', '-c', str(root / 'pytest.ini'), '--rootdir', str(root),
                           '--collect-only', *args, '-q'], cwd=root, env=env, capture_output=True, text=True)


def ids(args) -> list[str]:
    return [l for l in collect(args).stdout.splitlines() if '::' in l and not l.startswith(('ERROR', ' '))]


def without_tier(args) -> list[str]:
    out, skip = [], False
    for a in args:
        if skip: skip = False
        elif a == '--tier': skip = True
        elif not a.startswith('--tier=') and a != '--gate': out.append(a)
    return out


def keyword(args) -> str | None:
    for i, a in enumerate(args):
        if a == '-k' and i + 1 < len(args): return args[i + 1]
        if a.startswith('-k') and len(a) > 2: return a[2:]


def close_words(expr: str, known: list[str]) -> list[str]:
    """For each word of a -k expression that is in no test's name: the closest family, suite and case names."""
    names = {part for n in known for part in re.split(r'::|/', n.split('::', 1)[1].split('[')[0])}
    names |= {n.split('/')[1] for n in known if n.startswith('tests/')}
    out = []
    for w in re.findall(r'[^\s()]+', expr):
        if w in ('and', 'or', 'not') or any(w.lower() in n.lower() for n in known): continue
        near = difflib.get_close_matches(w, sorted(names), n=5, cutoff=0.5)
        out.append(f'  no test name holds {w!r}' + (f'; closest: {", ".join(near)}' if near else ''))
    return out


def close_ids(missing: str) -> list[str]:
    """The names closest to a path or node id that does not exist. `missing` is relative to the repository."""
    path, sep, case = missing.partition('::')
    root = paths.repo_root()
    if (root / path).exists() and sep:                  # the file is right: compare the names inside it
        here = {n.split('::', 1)[1]: n for n in ids([path])}
        near = difflib.get_close_matches(case, list(here), n=5, cutoff=0.3)
        return [here[n] for n in near]
    known = {n.split('::')[0] for n in ids([])}
    known |= {p.rsplit('/', k)[0] for p in set(known) for k in (1, 2) if p.count('/') >= k}
    if (parent := (root / path).parent).is_dir():
        known |= {str((parent / e).relative_to(root)) for e in os.listdir(parent) if not e.startswith(('.', '__'))}
    return difflib.get_close_matches(path, sorted(known), n=5, cutoff=0.5)


def refused(args) -> bool:
    """True, with the reason on stderr, when the selection in `args` matches no test. Other collection errors are left
    to the run, which reports them."""
    if not any(a.startswith('-k') or not a.startswith('-') for a in args): return False       # nothing is named
    r = collect(args)
    if r.returncode not in (4, 5): return False
    say = lambda *lines: print(*lines, sep='\n', file=sys.stderr)
    root = str(paths.repo_root()) + '/'
    missing = [m.removeprefix(root) for m in re.findall(r'^ERROR: (?:file or directory )?not found: (\S+)', r.stderr, re.M)]
    if r.returncode == 4 and not missing:               # an unknown option, no `main` to compare with, ...
        say(r.stderr.strip() or r.stdout.strip())
        return True
    say('natemu-test: the selection matches no test; nothing was queued or built')
    for m in missing:
        near = close_ids(m)
        say(f'  not found: {m}', *(['  closest:', *(f'    {n}' for n in near)] if near else []))
    if not missing:
        if (expr := keyword(args)) and (words := close_words(expr, ids([]))): say(*words)
        elif any(a.startswith('--tier') or a == '--gate' for a in args) and (other := ids(without_tier(args))):
            say(f'  {len(other)} test(s) match outside this tier (name it with --tier, or --gate), for example:',
                *(f'    {n}' for n in other[:5]))
    return True
