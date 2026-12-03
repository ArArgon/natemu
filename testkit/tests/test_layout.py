"""The test scripts' layout (tests/README.md): every script under tests/ finds its imports through tests/lib/testenv.py,
refuses to run outside the framework, and each family's `covers` names every tests/ folder its runners reach."""
import ast
import os
import pathlib
import re
import subprocess
import sys
import tomllib

from testkit import paths

ROOT = paths.repo_root()
SCRIPTS = sorted(p for p in (ROOT / 'tests').glob('*/*.py') if p.name != 'testenv.py')
BOOT = "import testenv"


def _mains(p):
    return re.search(r"^if __name__ ?== ?['\"]__main__['\"]:", p.read_text(), re.M)


def test_no_test_script_is_left_in_tools():
    left = [p.name for p in (ROOT / 'tools').glob('run_*.py')]
    assert not left, f'test runners belong in tests/<family>/ (tests/README.md): {left}'


def test_every_script_bootstraps_and_every_program_is_guarded():
    loaded_by_testkit = ('rules.py', 'judges.py', 'verdicts.py')       # loaded by path from testkit, not run
    no_boot = [p.relative_to(ROOT).as_posix() for p in SCRIPTS if p.name not in loaded_by_testkit and BOOT not in p.read_text()]
    assert not no_boot, no_boot
    unguarded = [p.relative_to(ROOT).as_posix() for p in SCRIPTS
                 if not p.name.startswith('test_') and _mains(p) and 'testenv.require_framework(__file__)' not in p.read_text()]
    assert not unguarded, unguarded


def test_a_runner_started_by_hand_says_how_to_run_it():
    env = {k: v for k, v in os.environ.items() if k not in ('NATEMU_TESTKIT', 'NATEMU_VMLOCK_HELD')}
    r = subprocess.run([sys.executable, 'tests/faults/run_i5c.py', '--help'], cwd=ROOT, env=env, capture_output=True, text=True)
    assert r.returncode != 0 and 'tools/natemu-test run tests/faults -k i5c' in r.stderr, r.stderr
    r = subprocess.run([sys.executable, 'tests/system/run_l4b.py', '--list'], cwd=ROOT, env=env, capture_output=True, text=True)
    assert r.returncode != 0 and 'tools/natemu-test run tests/system -k l4b' in r.stderr, r.stderr


# Scripts a family's harness or rules import into the testkit process itself, not started through argv.
IN_PROCESS = {'programs': ['tests/lib/run_slice1_vm.py', 'tests/lib/testenv.py'],
              'fp': ['tests/lib/run_slice1_vm.py', 'tests/lib/fp_deviations.py', 'tests/lib/testenv.py']}


def _closure(start, roots):
    def find(mod, base):
        for d in (base, *roots):
            p = d / (mod.split('.')[0] + '.py')
            if p.is_file(): return p.resolve()
    seen, todo = set(), [start.resolve()]
    while todo:
        f = todo.pop()
        if f in seen: continue
        seen.add(f)
        text = f.read_text()
        for n in ast.walk(ast.parse(text)):
            mods = [a.name for a in n.names] if isinstance(n, ast.Import) else \
                [n.module] if isinstance(n, ast.ImportFrom) and n.module and not n.level else []
            todo += [p for m in mods if (p := find(m, f.parent))]
        todo += [p for m in re.findall(r"['\"/]([a-z0-9_]+)\.py['\"]", text) if (p := find(m, f.parent))]   # started by path
    return seen


def test_covers_name_every_tests_folder_a_family_reaches():
    from testkit import select
    sys.path.insert(0, str(ROOT / 'tests' / 'lib'))
    import testenv
    roots = testenv.import_roots()
    for fam in sorted((ROOT / 'tests').glob('*/family.toml')):
        d = tomllib.loads(fam.read_text())
        covers = d['family'].get('covers', [])
        reached = set()
        for script in IN_PROCESS.get(fam.parent.name, []): reached |= _closure(ROOT / script, roots)
        for suite in d.get('suite', []):
            for spec in suite.get('cases', {}).values():
                for a in spec.get('argv', []):
                    if re.fullmatch(r'tests/\w+/\w+\.py', a): reached |= _closure(ROOT / a, roots)
        missing = sorted({p.relative_to(ROOT).as_posix() for p in reached if p.is_relative_to(ROOT / 'tests')
                          and not select.matches(p.relative_to(ROOT).as_posix(), covers)})
        assert not missing, f'{fam.parent.name}: covers miss {missing}'


def test_every_unittest_class_a_case_names_is_one_of_the_file_and_every_class_has_a_case():
    """A unittest file split into one case per class (tests/static's fexc-slice1-*): a class added to the file runs too."""
    pat = re.compile(r'^tools\.fexc\.(test_\w+)\.(\w+)$')
    named = {}
    for f in (ROOT / 'tests').glob('*/family.toml'):
        for s in tomllib.loads(f.read_text()).get('suite', []):
            for c in s.get('cases', {}).values():
                for a in c.get('argv', []):
                    if m := pat.match(a): named.setdefault(m[1], set()).add(m[2])
    assert named, 'no case runs a single unittest class'
    for mod, classes in named.items():
        src = (ROOT / 'tools' / 'fexc' / f'{mod}.py').read_text()
        have = set(re.findall(r'^class (\w+)\(unittest\.TestCase\)', src, re.M))
        assert classes == have, (mod, sorted(have - classes), sorted(classes - have))


# --- natemu is started from a launch file (docs/dev/testing.md, "A case's launch") ---

# Every natemu long flag but --config, --set and --help-debug, and natemu-host's machine flags: settings that belong in the
# launch file. A script passing one starts natemu with flags.
MACHINE_FLAGS = frozenset({
    '--runtime', '--fexc', '--kernel', '--firmware', '--uefi', '--initrd', '--cmdline', '--ram', '--vcpus', '--serial',
    '--serial-stdin', '--speculation-barriers', '--fp', '--page-currency', '--writable-on-read', '--fault-around', '--rng',
    '--disk', '--net', '--net-forward', '--net-host-loopback', '--pool', '--check-reuse', '--virtio-transport',
    '--compile-cache', '--compile-cache-mb', '--perf-log', '--profile', '--profile-us', '--profile-start', '--profile-objects',
    # natemu-host's
    '--shadow-pool-pages', '--shared-code', '--pvpanic', '--smbios', '--ps2', '--transport', '--pci-testdev', '--no-mailbox',
    '--firmware-start'})
STARTS = re.compile(r'''release/natemu(-host)?\b|\bn\.(stub|host)\b|natemu_(stub|host|entry)|\b(a|args)\.natemu\b|['"](run-program|boot-linux)['"]''')
# What a list starts when it is not natemu: a Python script (its own options), the compiler.
OTHER = re.compile(r'sys\.executable|python|\.py\b|\bpy\b|fexc|\bscript', re.I)


def starts_natemu(path) -> bool:
    return bool(STARTS.search(pathlib.Path(path).read_text(errors='replace')))


def flag_launches(path) -> list[int]:
    """Lines of list or tuple literals holding a MACHINE_FLAGS word that start natemu: not inside add_argument (nor a
    loop adding arguments), and not starting a Python script or the compiler (by the list's first element, or what it
    is added to: `py + ['run', '--fexc', f]`)."""
    text = pathlib.Path(path).read_text(errors='replace')
    tree = ast.parse(text)
    parent = {c: n for n in ast.walk(tree) for c in ast.iter_child_nodes(n)}
    adds = lambda n: isinstance(n, ast.Call) and getattr(n.func, 'attr', getattr(n.func, 'id', None)) == 'add_argument'
    skip = set()
    for n in ast.walk(tree):
        if adds(n): skip |= set(ast.walk(n))
        if isinstance(n, ast.For) and any(adds(c) for c in ast.walk(n)): skip |= set(ast.walk(n.iter))

    def program(n) -> str:
        q = n
        while isinstance(parent.get(q), ast.BinOp) and isinstance(parent[q].op, ast.Add) and parent[q].right is q:
            q = parent[q].left
        q = q if q is not n else (n.elts[0] if n.elts else n)
        return ast.get_source_segment(text, q) or ''
    out = set()
    for n in ast.walk(tree):
        if isinstance(n, (ast.List, ast.Tuple)) and n not in skip and \
                any(isinstance(e, ast.Constant) and e.value in MACHINE_FLAGS for e in n.elts):
            src = program(n)
            if STARTS.search(src) or not OTHER.search(src): out.add(n.lineno)
    return sorted(out)


# Files that still start natemu or natemu-host with flags, each until its family's migration (plan
# docs/superpowers/plans/2026-12-02-test-framework-cleanup.md, the task named): transient, it only shrinks and is empty at
# C1. A false positive is fixed in the detector above, never listed here.
ALLOWANCE: dict[str, str] = {}
LAYOUT_FIXTURES = pathlib.Path(__file__).parent / 'fixtures' / 'layout'


def _launchers():
    for p in sorted([*(ROOT / 'tests').rglob('*.py'), *(ROOT / 'tools').rglob('*.py'), *(ROOT / 'testkit').rglob('*.py')]):
        rel = p.relative_to(ROOT)
        if p.name.startswith('test_') or p.name == 'conftest.py' or 'fixtures' in rel.parts or 'third_party' in rel.parts: continue
        if starts_natemu(p) and flag_launches(p): yield rel.as_posix()


def test_natemu_is_started_from_a_launch_file():
    """natemu and natemu-host start from a launch file (--config, --set) through testkit.launch, never with flags."""
    offenders = sorted(set(_launchers()) - set(ALLOWANCE))
    assert not offenders, f'start natemu from a launch file (docs/dev/testing.md#a-cases-launch): {offenders}'


def test_tests_lib_starts_no_process():
    """tests/lib keeps only test logic several families share: nothing there starts natemu or natemu-host (testkit's
    launch, program_harness and boot_timing do)."""
    starters = sorted(p.relative_to(ROOT).as_posix() for p in (ROOT / 'tests' / 'lib').glob('*.py')
                      if not p.name.startswith('test_') and starts_natemu(p))
    assert not starters, f'move the launch into testkit: {starters}'


def test_the_allowance_only_lists_offenders():
    """An entry whose file no longer starts natemu with flags (migrated, moved, deleted) leaves the allowance."""
    found = set(_launchers())
    assert not sorted(set(ALLOWANCE) - found), f'remove from ALLOWANCE: {sorted(set(ALLOWANCE) - found)}'


def test_the_detector_on_its_fixtures():
    flags, config, args = (LAYOUT_FIXTURES / f for f in ('flags.py', 'config.py', 'argparse.py'))
    assert starts_natemu(flags) and flag_launches(flags) == [6, 10]
    assert starts_natemu(config) and flag_launches(config) == []
    assert starts_natemu(args) and flag_launches(args) == []


# --- nothing outside docs/ names the retired results folder ---

RETIRED_FOLDER = 'natemu-' + 'raw'          # (spelled in two parts so this file does not name it)
# Keyed inputs: a comment in these changes the key of an input or an image and rebuilds it, so they keep their provenance
# comments (the folder is gone; the mentions are history).
KEYED_EXCEPTIONS = ('tools/bench/image/', 'tools/correctness/recipes/', 'tools/reference/',
                    'tools/io/fio-prep/', 'tools/fexc/shim/fexc_slice1.inc')


def retired_folder_mentions(root: pathlib.Path, files) -> list[str]:
    """The tracked files (relative to `root`) outside docs/ and the keyed exceptions that name the retired folder."""
    out = []
    for f in files:
        if f.startswith('docs/') or f.startswith(KEYED_EXCEPTIONS) or f.startswith('third_party/'): continue
        try: text = (root / f).read_text()
        except (OSError, UnicodeDecodeError): continue
        if RETIRED_FOLDER in text: out.append(f)
    return out


def _tracked() -> list[str]:
    return subprocess.run(['git', 'ls-files', '-z'], cwd=ROOT, capture_output=True, text=True, check=True).stdout.split('\0')[:-1]


def test_no_file_outside_docs_names_the_retired_folder():
    """Nothing reads or writes the old results folder (AGENTS.md: inputs come from the framework's cache); provenance
    comments say what the evidence showed without its path."""
    assert not (found := retired_folder_mentions(ROOT, _tracked())), f'rewrite without the folder name: {found}'


def test_the_retired_folder_check_finds_a_planted_mention(tmp_path):
    names = ['a.py', 'reference/b.py', 'notes/c.md', 'd.py']
    for f in names:
        (tmp_path / f).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / f).write_text('# clean\n' if f == 'd.py' else f'# probe in {RETIRED_FOLDER}/gather\n')
    files = ['tools/' + n for n in names]
    for f in files:
        (tmp_path / f).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / f).write_text((tmp_path / f.removeprefix('tools/')).read_text())
    doc = 'do' + 'cs/e.md'                      # (spelled in parts: not a docs path to check)
    (tmp_path / 'docs').mkdir(); (tmp_path / doc).write_text(RETIRED_FOLDER)
    assert retired_folder_mentions(tmp_path, [*files, doc]) == ['tools/a.py', 'tools/notes/c.md']
